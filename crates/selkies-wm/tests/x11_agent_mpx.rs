/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Live X11 two-seat MPX isolation, `XISetClientPointer` handover, untrusted root-property
//! clamping, and taskbar-race tests on an isolated disposable `Xvfb`.

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pixelflux::wm::{Rect, Request};
use selkies_wm::config::Policy;
use selkies_wm::session::{SessionControl, SessionEnv, SessionPolicy};
use x11rb::connection::Connection;
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, InputFocus, PropMode,
    Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_TAKE_FOCUS,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_CURRENT_DESKTOP,
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_SPLASH,
        _SELKIES_AGENT_SCREEN,
        _SELKIES_AGENT_WINDOWS,
        _SELKIES_AGENT_SEAT_STATE,
        _SELKIES_AGENT_PINNED_WINDOW,
        _SELKIES_MOVE_TO_AGENT,
    }
}

struct Xvfb(Child);

impl Drop for Xvfb {
    fn drop(&mut self) {
        if let Ok(pid) = i32::try_from(self.0.id()) {
            // SAFETY: kill sends SIGTERM to our own child Xvfb so it removes /tmp/.X*-lock.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lock_holder(number: u32) -> Option<i32> {
    std::fs::read_to_string(format!("/tmp/.X{number}-lock"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn start_xvfb() -> Option<(Xvfb, String)> {
    let held = |number| lock_holder(number).is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
    for number in (190..210).filter(|n| !held(*n)) {
        let display = format!(":{number}");
        let Ok(child) = Command::new("Xvfb")
            .args([
                display.as_str(),
                "-screen",
                "0",
                "4096x2400x24",
                "-noreset",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return None;
        };
        let mut server = Xvfb(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(server.0.try_wait(), Ok(None)) {
            if x11rb::connect(Some(&display)).is_ok() {
                if lock_holder(number) == i32::try_from(server.0.id()).ok() {
                    return Some((server, display));
                }
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }
    panic!("could not start disposable Xvfb");
}

#[derive(Debug, Default)]
struct MpxDevices {
    agent_ptr: Option<u16>,
    agent_kbd: Option<u16>,
    agent_xtest_ptr: Option<u8>,
    agent_xtest_kbd: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FocusTrace {
    FocusIn {
        win: Window,
        dev: u16,
        client_ptr: Option<(bool, u16)>,
    },
    FocusOut {
        win: Window,
        dev: u16,
    },
}

struct TestClient {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    focus_trace: Mutex<Vec<FocusTrace>>,
}

impl TestClient {
    fn connect(display: &str) -> Self {
        let (conn, screen) = x11rb::connect(Some(display)).expect("connect");
        let root = conn.setup().roots[screen].root;
        let _ = conn
            .xinput_xi_query_version(2, 0)
            .expect("xi2")
            .reply()
            .expect("xi2");
        let atoms = Atoms::new(&conn).expect("atoms").reply().expect("atoms");
        Self {
            conn,
            root,
            atoms,
            focus_trace: Mutex::new(Vec::new()),
        }
    }

    fn select_xi_focus(&self, win: Window) {
        self.conn
            .xinput_xi_select_events(
                win,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![xinput::XIEventMask::FOCUS_IN | xinput::XIEventMask::FOCUS_OUT],
                }],
            )
            .expect("xi_select_events");
        self.conn.flush().expect("flush");
    }

    fn take_focus_trace(&self) -> Vec<FocusTrace> {
        std::mem::take(&mut *self.focus_trace.lock().unwrap())
    }

    fn create_window(
        &self,
        name: &str,
        at: Option<(i16, i16)>,
        w: u16,
        h: u16,
        pid: Option<u32>,
        transient_for: Option<Window>,
    ) -> Window {
        let win = self.conn.generate_id().expect("id");
        let (x, y) = at.unwrap_or((0, 0));
        self.conn
            .create_window(
                0,
                win,
                self.root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().background_pixel(0x00ff_ffff).event_mask(
                    EventMask::STRUCTURE_NOTIFY
                        | EventMask::FOCUS_CHANGE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::KEY_PRESS
                        | EventMask::KEY_RELEASE,
                ),
            )
            .expect("create");
        self.conn
            .change_property8(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                name.as_bytes(),
            )
            .expect("name");
        self.conn
            .change_property32(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 1, 0, 0, 0, 0, 0, 0, 0],
            )
            .expect("wm_hints");
        self.conn
            .change_property32(
                PropMode::REPLACE,
                win,
                self.atoms.WM_PROTOCOLS,
                AtomEnum::ATOM,
                &[self.atoms.WM_TAKE_FOCUS],
            )
            .expect("protocols");
        if let Some((px, py)) = at {
            let mut hints = WmSizeHints::new();
            hints.position = Some((
                WmSizeHintsSpecification::UserSpecified,
                i32::from(px),
                i32::from(py),
            ));
            hints.set_normal_hints(&self.conn, win).expect("normal_hints");
        }
        if let Some(pid) = pid {
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    win,
                    self.atoms._NET_WM_PID,
                    AtomEnum::CARDINAL,
                    &[pid],
                )
                .expect("pid");
        }
        if let Some(parent) = transient_for {
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    win,
                    AtomEnum::WM_TRANSIENT_FOR,
                    AtomEnum::WINDOW,
                    &[parent],
                )
                .expect("transient_for");
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    win,
                    self.atoms._NET_WM_WINDOW_TYPE,
                    AtomEnum::ATOM,
                    &[self.atoms._NET_WM_WINDOW_TYPE_DIALOG],
                )
                .expect("dialog_type");
        }
        win
    }

    fn map_window(&self, win: Window) {
        self.conn.map_window(win).expect("map");
        self.conn.flush().expect("flush");
        let _ = self.conn.get_input_focus().ok().and_then(|c| c.reply().ok());
    }

    /// Answer GTK-style `WM_TAKE_FOCUS` offers AND return `(button_presses_on_win, keycodes_on_win)`.
    fn pump(&self) -> Vec<(Window, Event)> {
        let mut seen = Vec::new();
        while let Some(ev) = self.conn.poll_for_event().expect("poll") {
            match &ev {
                Event::ClientMessage(msg) => {
                    let data = msg.data.as_data32();
                    if msg.type_ == self.atoms.WM_PROTOCOLS && data[0] == self.atoms.WM_TAKE_FOCUS {
                        let _ = self.conn.set_input_focus(InputFocus::PARENT, msg.window, data[1]);
                        let _ = self.conn.flush();
                    }
                }
                Event::ButtonPress(b) => seen.push((b.event, ev)),
                Event::KeyPress(k) => seen.push((k.event, ev)),
                Event::XinputFocusIn(e) => {
                    let client_ptr = self.client_pointer(e.event);
                    self.focus_trace.lock().unwrap().push(FocusTrace::FocusIn {
                        win: e.event,
                        dev: e.deviceid,
                        client_ptr,
                    });
                }
                Event::XinputFocusOut(e) => {
                    self.focus_trace.lock().unwrap().push(FocusTrace::FocusOut {
                        win: e.event,
                        dev: e.deviceid,
                    });
                }
                _ => {}
            }
        }
        seen
    }

    fn until(&self, timeout: Duration, mut pred: impl FnMut(&Self) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let _ = self.pump();
            if pred(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn core_focus(&self) -> Window {
        self.conn
            .get_input_focus()
            .expect("focus")
            .reply()
            .expect("focus")
            .focus
    }

    fn active_window(&self) -> Option<Window> {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms._NET_ACTIVE_WINDOW,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn client_list(&self) -> Vec<Window> {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms._NET_CLIENT_LIST,
                AtomEnum::WINDOW,
                0,
                64,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn agent_windows(&self) -> Vec<Window> {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms._SELKIES_AGENT_WINDOWS,
                AtomEnum::WINDOW,
                0,
                64,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn seat_state(&self) -> Vec<u32> {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms._SELKIES_AGENT_SEAT_STATE,
                AtomEnum::CARDINAL,
                0,
                8,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn net_wm_states(&self, win: Window) -> Vec<u32> {
        self.conn
            .get_property(false, win, self.atoms._NET_WM_STATE, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn client_pointer(&self, win: Window) -> Option<(bool, u16)> {
        let reply = self.conn.xinput_xi_get_client_pointer(win).ok()?.reply().ok()?;
        Some((reply.set, reply.deviceid))
    }

    fn try_root_origin(&self, win: Window) -> Option<(i32, i32, i32, i32)> {
        let g = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let t = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((
            i32::from(t.dst_x),
            i32::from(t.dst_y),
            i32::from(g.width),
            i32::from(g.height),
        ))
    }

    fn root_origin(&self, win: Window) -> (i32, i32, i32, i32) {
        self.try_root_origin(win).expect("root_origin")
    }

    fn mpx_devices(&self) -> MpxDevices {
        let reply = self
            .conn
            .xinput_xi_query_device(xinput::Device::ALL)
            .expect("query_device")
            .reply()
            .expect("query_device");
        let mut out = MpxDevices::default();
        for info in &reply.infos {
            let name = std::str::from_utf8(&info.name)
                .unwrap_or("")
                .trim_end_matches('\0');
            match (info.type_, name) {
                (xinput::DeviceType::MASTER_POINTER, "Agent pointer") => {
                    out.agent_ptr = Some(info.deviceid);
                }
                (xinput::DeviceType::MASTER_KEYBOARD, "Agent keyboard") => {
                    out.agent_kbd = Some(info.deviceid);
                }
                (xinput::DeviceType::SLAVE_POINTER, "Agent XTEST pointer") => {
                    out.agent_xtest_ptr = u8::try_from(info.deviceid).ok();
                }
                (xinput::DeviceType::SLAVE_KEYBOARD, "Agent XTEST keyboard") => {
                    out.agent_xtest_kbd = u8::try_from(info.deviceid).ok();
                }
                _ => {}
            }
        }
        out
    }

    fn agent_focus(&self, agent_kbd: u16) -> Window {
        self.conn
            .xinput_xi_get_focus(agent_kbd)
            .expect("xi_get_focus")
            .reply()
            .expect("xi_get_focus")
            .focus
    }

    fn send_move_to_agent(&self, win: Window, to_agent: bool) {
        let ev = ClientMessageEvent::new(
            32,
            win,
            self.atoms._SELKIES_MOVE_TO_AGENT,
            [u32::from(to_agent), 0, 0, 0, 0],
        );
        self.conn
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .expect("send _SELKIES_MOVE_TO_AGENT");
        self.conn.flush().expect("flush");
    }

    fn send_net_active(&self, win: Window) {
        let ev = ClientMessageEvent::new(
            32,
            win,
            self.atoms._NET_ACTIVE_WINDOW,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        self.conn
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .expect("activate");
        self.conn.flush().expect("flush");
    }

    fn keycode_for_keysym(&self, target_sym: u32) -> u8 {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .expect("kmap")
            .reply()
            .expect("kmap");
        let per = map.keysyms_per_keycode as usize;
        for (i, chunk) in map.keysyms.chunks(per.max(1)).enumerate() {
            if chunk.contains(&target_sym) {
                return min + i as u8;
            }
        }
        panic!("no keycode for keysym {target_sym:#x}");
    }
}

#[test]
fn two_seat_mpx_isolation_and_handover_work_on_xvfb() {
    let Some((_server, display)) = start_xvfb() else {
        panic!("Xvfb is needed for this test");
    };
    let client = TestClient::connect(&display);

    let env = Arc::new(Mutex::new(SessionEnv::new(None, Some(&display))));
    let control = SessionControl::new(SessionPolicy {
        desktop: false,
        locked: true,
        switch: false,
        maximize: false,
        keep_maximized: false,
        restart_app: false,
        shell: String::new(),
        wm: Policy::default(),
    });
    let manager = selkies_wm::x11::spawn(&display, env, control).expect("spawn wm");
    let remote = manager.remote();
    assert!(
        client.until(Duration::from_secs(5), |c| {
            c.conn
                .get_property(
                    false,
                    c.root,
                    c.atoms._NET_SUPPORTING_WM_CHECK,
                    AtomEnum::WINDOW,
                    0,
                    1,
                )
                .ok()
                .and_then(|ck| ck.reply().ok())
                .is_some_and(|r| r.value_len > 0)
        }),
        "manager started"
    );

    // 1. Open UserWin on Seat 0.
    let user_win = client.create_window("UserWin", Some((80, 90)), 400, 300, Some(1001), None);
    client.map_window(user_win);
    assert!(client.until(Duration::from_secs(3), |c| {
        c.active_window() == Some(user_win) && c.core_focus() == user_win
    }));

    // 2. Stamp `_SELKIES_AGENT_SCREEN` on root -> verify default ephemeral mode does NOT
    //    eagerly create `"Agent"` at startup, and when `"Agent"` is created dynamically,
    //    `selkies-wm` picks it up via `XI_HierarchyChanged`.
    let agent_box = [1928u32, 1088, 1920, 1080];
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            client.root,
            client.atoms._SELKIES_AGENT_SCREEN,
            AtomEnum::CARDINAL,
            &agent_box,
        )
        .expect("set _SELKIES_AGENT_SCREEN");
    client.conn.flush().expect("flush");
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let d = c.mpx_devices();
            d.agent_ptr.is_some()
                && d.agent_kbd.is_some()
                && d.agent_xtest_ptr.is_some()
                && d.agent_xtest_kbd.is_some()
        }),
        "MPX Agent master seat was created when _SELKIES_AGENT_SCREEN was set: {:?}",
        client.mpx_devices()
    );
    let mpx = client.mpx_devices();
    let agent_ptr = mpx.agent_ptr.unwrap();
    let agent_kbd = mpx.agent_kbd.unwrap();
    let agent_xtest_ptr = mpx.agent_xtest_ptr.unwrap();
    let agent_xtest_kbd = mpx.agent_xtest_kbd.unwrap();

    // Dedicated MPX injector connection bound via `XISetClientPointer` to `"Agent pointer"`.
    let (agent_conn, _) = x11rb::connect(Some(&display)).expect("connect agent_conn");
    agent_conn
        .xinput_xi_query_version(2, 0)
        .expect("xi2")
        .reply()
        .expect("xi2");
    agent_conn
        .xinput_xi_set_client_pointer(x11rb::NONE, agent_ptr)
        .expect("set_client_pointer")
        .check()
        .expect("set_client_pointer");

    // 2b. Map a window directly inside `agent_box` on a separate connection and verify
    //     `SKIP_TASKBAR` / `SKIP_PAGER` and `XISetClientPointer` are present as soon as it joins
    //     `_NET_CLIENT_LIST` (no taskbar race).
    let (direct_conn, direct_scr) = x11rb::connect(Some(&display)).expect("connect direct_conn");
    let direct_root = direct_conn.setup().roots[direct_scr].root;
    let direct_win = direct_conn.generate_id().expect("direct id");
    direct_conn
        .create_window(
            0,
            direct_win,
            direct_root,
            2000,
            1150,
            360,
            240,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .expect("create direct_win");
    let mut direct_hints = WmSizeHints::new();
    direct_hints.position = Some((WmSizeHintsSpecification::UserSpecified, 2000, 1150));
    direct_hints
        .set_normal_hints(&direct_conn, direct_win)
        .expect("direct hints");
    direct_conn.map_window(direct_win).expect("map direct_win");
    direct_conn.flush().expect("flush direct_win");
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.client_list().contains(&direct_win)
        }),
        "direct_win joined _NET_CLIENT_LIST"
    );
    let direct_states = client.net_wm_states(direct_win);
    assert!(
        direct_states.contains(&client.atoms._NET_WM_STATE_SKIP_TASKBAR)
            && direct_states.contains(&client.atoms._NET_WM_STATE_SKIP_PAGER),
        "SKIP_TASKBAR/SKIP_PAGER must be written before _NET_CLIENT_LIST"
    );
    assert_eq!(
        client.client_pointer(direct_win),
        Some((true, agent_ptr)),
        "direct agent-screen window bound to Agent pointer"
    );
    let _ = direct_conn.destroy_window(direct_win);
    let _ = direct_conn.flush();
    assert!(client.until(Duration::from_secs(2), |c| !c.client_list().contains(&direct_win)));

    // 3. Map AgentWin on Seat 0 (separate connection so ClientPointer tests remain per-client),
    //    then hand it over via `_SELKIES_MOVE_TO_AGENT`!
    let agent_client = TestClient::connect(&display);
    let agent_win = agent_client.create_window("AgentWin", None, 500, 360, Some(2002), None);
    agent_client.map_window(agent_win);
    assert!(client.until(Duration::from_secs(3), |c| c.active_window() == Some(agent_win)));

    client.send_move_to_agent(agent_win, true);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let (ax, ay, aw, ah) = c.root_origin(agent_win);
            let center_in_agent = ax + aw / 2 >= 1928
                && ax + aw / 2 < 1928 + 1920
                && ay + ah / 2 >= 1088
                && ay + ah / 2 < 1088 + 1080;
            let states = c.net_wm_states(agent_win);
            center_in_agent
                && c.agent_windows() == vec![agent_win]
                && states.contains(&c.atoms._NET_WM_STATE_SKIP_TASKBAR)
                && states.contains(&c.atoms._NET_WM_STATE_SKIP_PAGER)
                && c.active_window() == Some(user_win)
                && c.core_focus() == user_win
                && c.agent_focus(agent_kbd) == agent_win
                && c.client_pointer(agent_win) == Some((true, agent_ptr))
        }),
        "handover to Seat 1 isolated focus, ClientPointer, and properties: active={:?}, core={:#x}, agent={:#x}, ptr={:?}, wins={:?}",
        client.active_window(),
        client.core_focus(),
        client.agent_focus(agent_kbd),
        client.client_pointer(agent_win),
        client.agent_windows()
    );

    // 3b. Untrusted root `_SELKIES_AGENT_SEAT_STATE` writes are clamped to `agent_box` and
    //     foreign `focus_win` XIDs are rejected.
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            client.root,
            client.atoms._SELKIES_AGENT_SEAT_STATE,
            AtomEnum::CARDINAL,
            &[user_win, 99_999, 99_999],
        )
        .expect("write untrusted seat state");
    client.conn.flush().expect("flush");
    assert!(
        client.until(Duration::from_secs(2), |c| {
            c.seat_state() == vec![agent_win, 1928 + 1920 - 1, 1088 + 1080 - 1]
        }),
        "untrusted _SELKIES_AGENT_SEAT_STATE was sanitized: {:?}",
        client.seat_state()
    );

    // 4. Simultaneous Seat 0 + Seat 1 input & activation isolation.
    let _ = client.pump();
    let _ = agent_client.pump();
    let seat0_ptr_before = client
        .conn
        .query_pointer(client.root)
        .expect("query_pointer")
        .reply()
        .expect("query_pointer");
    let (aw_x, aw_y, _, _) = client.root_origin(agent_win);
    let click_x = (aw_x + 80) as i16;
    let click_y = (aw_y + 80) as i16;
    for (kind, detail) in [
        (xproto::MOTION_NOTIFY_EVENT, 0),
        (xproto::BUTTON_PRESS_EVENT, 1),
        (xproto::BUTTON_RELEASE_EVENT, 1),
    ] {
        agent_conn
            .xtest_fake_input(
                kind,
                detail,
                x11rb::CURRENT_TIME,
                client.root,
                click_x,
                click_y,
                agent_xtest_ptr,
            )
            .expect("agent click");
    }
    agent_conn.flush().expect("flush agent click");
    client.send_net_active(agent_win);
    client.conn.flush().expect("flush");
    if let Some(view) = remote.view()
        && let Some(w) = view.windows.iter().find(|w| w.info.title == "AgentWin")
    {
        assert!(w.on_agent_screen);
        assert!(remote.request(w.info.id, Request::Activate));
    }

    let kc_a = client.keycode_for_keysym(0x61);
    let kc_b = client.keycode_for_keysym(0x62);
    for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
        client
            .conn
            .xtest_fake_input(kind, kc_a, x11rb::CURRENT_TIME, client.root, 0, 0, 0)
            .expect("seat0 key");
    }
    client.conn.flush().expect("flush seat0 key");
    for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
        agent_conn
            .xtest_fake_input(
                kind,
                kc_b,
                x11rb::CURRENT_TIME,
                client.root,
                0,
                0,
                agent_xtest_kbd,
            )
            .expect("seat1 key");
    }
    agent_conn.flush().expect("flush seat1 key");
    thread::sleep(Duration::from_millis(120));
    let events = client.pump();
    let agent_events = agent_client.pump();
    let seat0_ptr_after = client
        .conn
        .query_pointer(client.root)
        .expect("query_pointer")
        .reply()
        .expect("query_pointer");
    assert_eq!(
        (seat0_ptr_after.root_x, seat0_ptr_after.root_y),
        (seat0_ptr_before.root_x, seat0_ptr_before.root_y),
        "Seat 0 Virtual core pointer never moved during Seat 1 click"
    );

    assert_eq!(client.active_window(), Some(user_win));
    assert_eq!(client.core_focus(), user_win);
    assert_eq!(client.agent_focus(agent_kbd), agent_win);

    assert!(
        agent_events
            .iter()
            .any(|(w, ev)| *w == agent_win && matches!(ev, Event::ButtonPress(_))),
        "AgentWin received replayed MPX button press"
    );
    let user_keys: Vec<u8> = events
        .iter()
        .filter_map(|(w, ev)| match ev {
            Event::KeyPress(k) if *w == user_win => Some(k.detail),
            _ => None,
        })
        .collect();
    let agent_keys: Vec<u8> = agent_events
        .iter()
        .filter_map(|(w, ev)| match ev {
            Event::KeyPress(k) if *w == agent_win => Some(k.detail),
            _ => None,
        })
        .collect();
    assert_eq!(user_keys, vec![kc_a], "UserWin received ONLY Seat 0 keys");
    assert_eq!(agent_keys, vec![kc_b], "AgentWin received ONLY Seat 1 keys");

    // 5. Child transient dialog and same-PID window open on Seat 1 without stealing Seat 0 focus.
    let child_dialog = agent_client.create_window("AgentDialog", None, 260, 160, Some(2002), Some(agent_win));
    agent_client.map_window(child_dialog);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let Some((dx, dy, dw, dh)) = c.try_root_origin(child_dialog) else {
                return false;
            };
            dx + dw / 2 >= 1928
                && dy + dh / 2 >= 1088
                && c.agent_windows().contains(&child_dialog)
                && c.agent_focus(agent_kbd) == child_dialog
                && c.active_window() == Some(user_win)
                && c.core_focus() == user_win
        }),
        "transient child dialog stayed on Seat 1 without stealing Seat 0 focus"
    );

    let same_pid_win = agent_client.create_window("AgentSibling", None, 300, 220, Some(2002), None);
    agent_client.map_window(same_pid_win);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let Some((sx, sy, sw, sh)) = c.try_root_origin(same_pid_win) else {
                return false;
            };
            sx + sw / 2 >= 1928
                && sy + sh / 2 >= 1088
                && c.agent_windows().contains(&same_pid_win)
                && c.agent_focus(agent_kbd) == same_pid_win
                && c.active_window() == Some(user_win)
                && c.core_focus() == user_win
        }),
        "same-PID window opened on Seat 1 without stealing Seat 0 focus"
    );

    // 5b. Pin `agent_win` via `_SELKIES_AGENT_PINNED_WINDOW` (`[agent_win, 5000]`).
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            client.root,
            client.atoms._SELKIES_AGENT_PINNED_WINDOW,
            AtomEnum::CARDINAL,
            &[agent_win, 5_000],
        )
        .expect("pin agent_win");
    client.conn.flush().expect("flush pin");

    let (foreign_conn, foreign_scr) = x11rb::connect(Some(&display)).expect("foreign_conn");
    let foreign_root = foreign_conn.setup().roots[foreign_scr].root;
    let foreign_managed = foreign_conn.generate_id().expect("id");
    foreign_conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            foreign_managed,
            foreign_root,
            2050,
            1200,
            420,
            280,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .expect("create foreign_managed");
    foreign_conn
        .change_property32(
            PropMode::REPLACE,
            foreign_managed,
            client.atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[9999],
        )
        .expect("foreign pid");
    foreign_conn.map_window(foreign_managed).expect("map foreign");

    let foreign_splash_or = foreign_conn.generate_id().expect("or id");
    foreign_conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            foreign_splash_or,
            foreign_root,
            2100,
            1250,
            500,
            320,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1),
        )
        .expect("create foreign_splash_or");
    foreign_conn
        .map_window(foreign_splash_or)
        .expect("map foreign_splash_or");
    foreign_conn.flush().expect("flush foreign");

    let top_ancestor_on_root = |c: &RustConnection, root: Window, mut w: Window| -> Window {
        for _ in 0..6 {
            let Ok(ck) = c.query_tree(w) else { break };
            let Ok(rep) = ck.reply() else { break };
            if rep.parent == root || rep.parent == 0 {
                return w;
            }
            w = rep.parent;
        }
        w
    };

    assert!(
        client.until(Duration::from_secs(3), |c| {
            if !c.agent_windows().contains(&foreign_managed) {
                return false;
            }
            let focus_kept = [agent_win, child_dialog, same_pid_win].contains(&c.agent_focus(agent_kbd));
            let agent_top = top_ancestor_on_root(&c.conn, c.root, agent_win);
            let foreign_top = top_ancestor_on_root(&c.conn, c.root, foreign_managed);
            let Some(tree) = c.conn.query_tree(c.root).ok().and_then(|ck| ck.reply().ok()) else {
                return false;
            };
            let pos = |w: Window| tree.children.iter().position(|&x| x == w);
            match (pos(agent_top), pos(foreign_top), pos(foreign_splash_or)) {
                (Some(pa), Some(pf), Some(ps)) => focus_kept && pa > pf && pa > ps,
                _ => false,
            }
        }),
        "pinned agent_win stayed focused and stacked above foreign managed window and override_redirect splash"
    );

    client
        .conn
        .delete_property(client.root, client.atoms._SELKIES_AGENT_PINNED_WINDOW)
        .expect("unpin");
    client.conn.flush().expect("flush unpin");
    let _ = foreign_conn.destroy_window(foreign_splash_or);
    let _ = foreign_conn.destroy_window(foreign_managed);
    let _ = foreign_conn.flush();
    assert!(client.until(Duration::from_secs(2), |c| {
        !c.agent_windows().contains(&foreign_managed)
    }));

    // 5c. Post-splash main window retention on `screen_2` + workarea clamping.
    let splash_win = client.create_window("Splash", Some((2020, 1180)), 480, 480, Some(7777), None);
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            splash_win,
            client.atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[client.atoms._NET_WM_WINDOW_TYPE_SPLASH],
        )
        .expect("set _NET_WM_WINDOW_TYPE_SPLASH");
    client.map_window(splash_win);
    assert!(client.until(Duration::from_secs(2), |c| {
        c.agent_windows().contains(&splash_win)
    }));
    client.conn.destroy_window(splash_win).expect("destroy splash");
    client.conn.flush().expect("flush destroy splash");
    assert!(client.until(Duration::from_secs(2), |c| {
        !c.agent_windows().contains(&splash_win)
    }));

    let post_splash_main = client.conn.generate_id().expect("post_splash_main id");
    client
        .conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            post_splash_main,
            client.root,
            0,
            82,
            2496,
            1310,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .expect("create post_splash_main");
    let mut main_hints = WmSizeHints::new();
    main_hints.position = Some((WmSizeHintsSpecification::ProgramSpecified, 0, 82));
    main_hints
        .set_normal_hints(&client.conn, post_splash_main)
        .expect("set hints");
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            post_splash_main,
            client.atoms._NET_WM_PID,
            AtomEnum::CARDINAL,
            &[7777],
        )
        .expect("pid 7777");
    client.map_window(post_splash_main);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let (mx, my, mw, mh) = c.root_origin(post_splash_main);
            c.agent_windows().contains(&post_splash_main)
                && mx >= 1928
                && my >= 1088
                && mw <= 1920
                && mh <= 1080
                && c.active_window() == Some(user_win)
                && c.core_focus() == user_win
        }),
        "post-splash oversized main window stayed and fit inside screen_2: geom={:?}, agent_wins={:?}, post_splash_main={:#x}, active={:?}, core={:#x}, user_win={:#x}",
        client.root_origin(post_splash_main),
        client.agent_windows(),
        post_splash_main,
        client.active_window(),
        client.core_focus(),
        user_win
    );
    let _ = client.conn.destroy_window(post_splash_main);
    let _ = client.conn.flush();
    assert!(client.until(Duration::from_secs(2), |c| {
        !c.agent_windows().contains(&post_splash_main)
    }));

    // 6. Pull `same_pid_win` back to Seat 0 -> lands on primary, SKIP_TASKBAR cleared,
    //    `ClientPointer` reset to `Virtual core pointer` (2), and focused on Seat 0!
    client.send_move_to_agent(same_pid_win, false);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let (px, py, pw, ph) = c.root_origin(same_pid_win);
            let states = c.net_wm_states(same_pid_win);
            px + pw / 2 < 1920
                && py + ph / 2 < 1080
                && !c.agent_windows().contains(&same_pid_win)
                && !states.contains(&c.atoms._NET_WM_STATE_SKIP_TASKBAR)
                && !states.contains(&c.atoms._NET_WM_STATE_SKIP_PAGER)
                && c.active_window() == Some(same_pid_win)
                && c.core_focus() == same_pid_win
                && c.client_pointer(same_pid_win) == Some((true, 2))
                && [agent_win, child_dialog].contains(&c.agent_focus(agent_kbd))
        }),
        "pulled window landed on Seat 0 with normal taskbar state, ClientPointer=2, and Seat 0 focus"
    );

    // 7. Send `same_pid_win` back to agent screen via `Remote::request(Request::AgentScreen(true))`.
    let sibling_id = remote
        .view()
        .and_then(|v| {
            v.windows
                .iter()
                .find(|w| w.info.title == "AgentSibling")
                .map(|w| w.info.id)
        })
        .expect("AgentSibling in view");
    assert!(remote.request(sibling_id, Request::AgentScreen(true)));
    assert!(client.until(Duration::from_secs(3), |c| {
        c.agent_windows().contains(&same_pid_win) && c.client_pointer(same_pid_win) == Some((true, agent_ptr))
    }));

    // 7b. Mixed-connection `XISetClientPointer` tracking: `agent_client` now has all windows on
    //     Seat 1 (`ClientPtr == agent_ptr`). Opening a Seat 0 window on `agent_client` resets
    //     its `ClientPtr` to `Virtual core pointer` (2), and closing that Seat 0 window switches
    //     it right back to `agent_ptr`.
    let mixed_seat0 = agent_client.create_window("MixedSeat0", Some((140, 140)), 280, 200, None, None);
    agent_client.map_window(mixed_seat0);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.client_list().contains(&mixed_seat0)
                && !c.agent_windows().contains(&mixed_seat0)
                && c.client_pointer(agent_win) == Some((true, 2))
                && c.client_pointer(mixed_seat0) == Some((true, 2))
        }),
        "mixed-connection Seat 0 window restored ClientPtr=2: ptr={:?}",
        client.client_pointer(agent_win)
    );
    let _ = agent_client.conn.destroy_window(mixed_seat0);
    let _ = agent_client.conn.flush();
    assert!(
        client.until(Duration::from_secs(3), |c| {
            !c.client_list().contains(&mixed_seat0) && c.client_pointer(agent_win) == Some((true, agent_ptr))
        }),
        "closing mixed Seat 0 window restored ClientPtr=agent_ptr: ptr={:?}",
        client.client_pointer(agent_win)
    );

    // 8. Clear agent screen in-process via `Remote::set_agent_screen(None)` and verify every
    //    parked window returns to Seat 0 with `ClientPointer=2` and untrusted root writes are ignored!

    assert!(remote.set_agent_screen(None));
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.agent_windows().is_empty()
                && c.agent_focus(agent_kbd) == x11rb::NONE
                && c.client_pointer(agent_win) == Some((true, 2))
                && c.client_pointer(same_pid_win) == Some((true, 2))
        }),
        "clearing agent screen in-process returned all windows to Seat 0 with ClientPointer=2"
    );
    // In-process override ignores untrusted root `_SELKIES_AGENT_SCREEN` writes.
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            client.root,
            client.atoms._SELKIES_AGENT_SCREEN,
            AtomEnum::CARDINAL,
            &[100, 100, 640, 480],
        )
        .expect("write untrusted agent screen");
    client.conn.flush().expect("flush");
    thread::sleep(Duration::from_millis(80));
    assert!(
        remote.view().is_some_and(|v| !v.outputs.iter().any(|o| o.agent)),
        "in-process None override must reject untrusted root _SELKIES_AGENT_SCREEN"
    );
    assert!(remote.set_agent_screen(Some(Rect::new(1928, 1088, 1920, 1080))));
    assert!(remote.view().is_some_and(|v| {
        v.outputs
            .iter()
            .any(|o| o.agent && o.rect == Rect::new(1928, 1088, 1920, 1080))
    }));

    manager.stop();
}

/// The manager on `display`, running.
fn spawn_manager(display: &str, client: &TestClient) -> selkies_wm::x11::ManagerHandle {
    started(display, client, |env, control| {
        selkies_wm::x11::spawn(display, env, control)
    })
}

/// The manager `spawn` makes for `display`, once it runs.
fn started(
    display: &str,
    client: &TestClient,
    spawn: impl FnOnce(
        Arc<Mutex<SessionEnv>>,
        Arc<SessionControl>,
    ) -> Result<selkies_wm::x11::ManagerHandle, String>,
) -> selkies_wm::x11::ManagerHandle {
    let env = Arc::new(Mutex::new(SessionEnv::new(None, Some(display))));
    let control = SessionControl::new(SessionPolicy {
        desktop: false,
        locked: true,
        switch: false,
        maximize: false,
        keep_maximized: false,
        restart_app: false,
        shell: String::new(),
        wm: Policy::default(),
    });
    let manager = spawn(env, control).expect("spawn wm");
    assert!(
        client.until(Duration::from_secs(5), |c| {
            c.conn
                .get_property(
                    false,
                    c.root,
                    c.atoms._NET_SUPPORTING_WM_CHECK,
                    AtomEnum::WINDOW,
                    0,
                    1,
                )
                .ok()
                .and_then(|ck| ck.reply().ok())
                .is_some_and(|r| r.value_len > 0)
        }),
        "manager started"
    );
    manager
}

/// Make the `Agent` masters.
fn add_agent_seat(client: &TestClient) {
    let add_master = xinput::HierarchyChange {
        len: 4,
        data: xinput::HierarchyChangeData::AddMaster(xinput::HierarchyChangeDataAddMaster {
            send_core: true,
            enable: true,
            name: b"Agent".to_vec(),
        }),
    };
    client
        .conn
        .xinput_xi_change_hierarchy(&[add_master])
        .expect("add_master")
        .check()
        .expect("add_master");
    assert!(client.until(Duration::from_secs(3), |c| {
        let d = c.mpx_devices();
        d.agent_ptr.is_some() && d.agent_kbd.is_some()
    }));
}

fn spawn_mpx_test_session() -> Option<(Xvfb, String, TestClient, selkies_wm::x11::ManagerHandle, u16, u16)> {
    let (server, display) = start_xvfb()?;
    let client = TestClient::connect(&display);
    let manager = spawn_manager(&display, &client);
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            client.root,
            client.atoms._SELKIES_AGENT_SCREEN,
            AtomEnum::CARDINAL,
            &[1928u32, 1088, 1920, 1080],
        )
        .expect("set _SELKIES_AGENT_SCREEN");
    add_agent_seat(&client);
    let mpx = client.mpx_devices();
    Some((
        server,
        display,
        client,
        manager,
        mpx.agent_ptr.unwrap(),
        mpx.agent_kbd.unwrap(),
    ))
}

fn assert_seat0_focus_clean(trace: &[FocusTrace], win: Window, agent_kbd: u16, require_agent_out: bool) {
    let focus_in_idx = trace
        .iter()
        .position(|ev| matches!(ev, FocusTrace::FocusIn { win: w, dev: 3, .. } if *w == win))
        .unwrap_or_else(|| panic!("expected Seat-0 XI_FocusIn(3) on {win:#x}, trace={trace:?}"));
    match &trace[focus_in_idx] {
        FocusTrace::FocusIn { client_ptr, .. } => {
            assert_eq!(
                *client_ptr,
                Some((true, 2)),
                "XIGetClientPointer must already be core_ptr(2) at Seat-0 FocusIn: trace={trace:?}"
            );
        }
        _ => unreachable!(),
    }
    if require_agent_out {
        let agent_out_idx = trace
            .iter()
            .position(
                |ev| matches!(ev, FocusTrace::FocusOut { win: w, dev } if *w == win && *dev == agent_kbd),
            )
            .unwrap_or_else(|| panic!("expected XI_FocusOut({agent_kbd}) on {win:#x}, trace={trace:?}"));
        assert!(
            agent_out_idx < focus_in_idx,
            "XI_FocusOut(agent_kbd={agent_kbd}) must precede Seat-0 XI_FocusIn(3): trace={trace:?}"
        );
    }
    let trailing_out = trace[focus_in_idx + 1..]
        .iter()
        .any(|ev| matches!(ev, FocusTrace::FocusOut { win: w, .. } if *w == win));
    assert!(
        !trailing_out,
        "unexpected trailing XI_FocusOut after Seat-0 XI_FocusIn(3): trace={trace:?}"
    );
}

#[test]
fn start_minimized_handover_sets_client_pointer_before_seat0_focus_in() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };

    let agent_client = TestClient::connect(&display);
    let min_win = agent_client.create_window("StartMinimized", Some((2020, 1180)), 420, 300, None, None);
    // ICCCM IconicState (3) with StateHint (2) + InputHint (1) = flags 3.
    agent_client
        .conn
        .change_property32(
            PropMode::REPLACE,
            min_win,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &[3, 1, 3, 0, 0, 0, 0, 0, 0],
        )
        .expect("iconic wm_hints");
    agent_client.select_xi_focus(min_win);
    agent_client.map_window(min_win);

    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.agent_windows().contains(&min_win)
                && c.agent_focus(agent_kbd) == x11rb::NONE
                && c.client_pointer(min_win) == Some((true, agent_ptr))
        }),
        "minimized window on screen_2 has agent_focus=0 and ClientPointer=agent_ptr"
    );

    let _ = agent_client.pump();
    let _ = agent_client.take_focus_trace();

    client.send_move_to_agent(min_win, false);
    assert!(
        agent_client.until(Duration::from_secs(3), |ac| {
            ac.active_window() == Some(min_win)
                && ac.core_focus() == min_win
                && ac
                    .focus_trace
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|ev| matches!(ev, FocusTrace::FocusIn { win, dev: 3, .. } if *win == min_win))
        }),
        "pulled --start-minimized window received Seat-0 FocusIn(3)"
    );
    thread::sleep(Duration::from_millis(60));
    let _ = agent_client.pump();
    let trace = agent_client.take_focus_trace();
    assert_seat0_focus_clean(&trace, min_win, agent_kbd, false);

    manager.stop();
}

#[test]
fn focused_agent_handover_and_minimized_to_agent_ordering() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let remote = manager.remote();

    let agent_client = TestClient::connect(&display);
    let win = agent_client.create_window("HandoverOrder", Some((2020, 1180)), 420, 300, None, None);
    agent_client.select_xi_focus(win);
    agent_client.map_window(win);

    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.agent_windows().contains(&win)
                && c.agent_focus(agent_kbd) == win
                && c.client_pointer(win) == Some((true, agent_ptr))
        }),
        "focused window on screen_2"
    );

    // Path A: _SELKIES_MOVE_TO_AGENT(0)
    let _ = agent_client.pump();
    let _ = agent_client.take_focus_trace();
    client.send_move_to_agent(win, false);
    assert!(agent_client.until(Duration::from_secs(3), |ac| {
        ac.core_focus() == win
            && ac
                .focus_trace
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, FocusTrace::FocusIn { win: w, dev: 3, .. } if *w == win))
    }));
    thread::sleep(Duration::from_millis(60));
    let _ = agent_client.pump();
    let trace = agent_client.take_focus_trace();
    assert_seat0_focus_clean(&trace, win, agent_kbd, true);

    // Minimize on Seat 0, then send back to screen_2 via _SELKIES_MOVE_TO_AGENT(1):
    // must unminimize + map without BadMatch and focus on agent_kbd.
    let win_id = remote
        .view()
        .and_then(|v| {
            v.windows
                .iter()
                .find(|w| w.info.title == "HandoverOrder")
                .map(|w| w.info.id)
        })
        .expect("HandoverOrder in view");
    assert!(remote.request(win_id, Request::Minimize));
    assert!(client.until(Duration::from_secs(3), |c| c.core_focus() != win));

    client.send_move_to_agent(win, true);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.agent_windows().contains(&win)
                && c.agent_focus(agent_kbd) == win
                && c.client_pointer(win) == Some((true, agent_ptr))
        }),
        "minimized Seat-0 window sent to screen_2 mapped and focused on agent_kbd"
    );

    // Path B: Request::AgentScreen(false)
    let _ = agent_client.pump();
    let _ = agent_client.take_focus_trace();
    assert!(remote.request(win_id, Request::AgentScreen(false)));
    assert!(agent_client.until(Duration::from_secs(3), |ac| {
        ac.core_focus() == win
            && ac
                .focus_trace
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, FocusTrace::FocusIn { win: w, dev: 3, .. } if *w == win))
    }));
    thread::sleep(Duration::from_millis(60));
    let _ = agent_client.pump();
    let trace = agent_client.take_focus_trace();
    assert_seat0_focus_clean(&trace, win, agent_kbd, true);

    // Send back to screen_2, then Path C: Seat-0 mouse drag-off handover.
    let _ = agent_client.pump();
    let _ = agent_client.take_focus_trace();
    client.send_move_to_agent(win, true);
    assert!(agent_client.until(Duration::from_secs(3), |ac| {
        ac.agent_windows().contains(&win)
            && ac.agent_focus(agent_kbd) == win
            && ac.client_pointer(win) == Some((true, agent_ptr))
            && ac.focus_trace.lock().unwrap().iter().any(|ev| {
                matches!(
                    ev,
                    FocusTrace::FocusIn { win: w, dev, .. } if *w == win && *dev == agent_kbd
                )
            })
    }));
    let to_agent_trace = agent_client.take_focus_trace();
    let agent_focus_in = to_agent_trace
        .iter()
        .find_map(|ev| match ev {
            FocusTrace::FocusIn {
                win: w,
                dev,
                client_ptr,
            } if *w == win && *dev == agent_kbd => Some(*client_ptr),
            _ => None,
        })
        .expect("XI_FocusIn(agent_kbd) on Seat 0 -> Seat 1 handover");
    assert_eq!(
        agent_focus_in,
        Some((true, agent_ptr)),
        "XIGetClientPointer must already be agent_ptr at Seat-1 FocusIn: trace={to_agent_trace:?}"
    );
    let frame = {
        let mut cur = win;
        for _ in 0..4 {
            let rep = client.conn.query_tree(cur).expect("tree").reply().expect("tree");
            if rep.parent == client.root || rep.parent == 0 {
                break;
            }
            cur = rep.parent;
        }
        cur
    };
    let (fx, fy, fw, _fh) = client.root_origin(frame);
    let _ = agent_client.pump();
    let _ = agent_client.take_focus_trace();
    let start_x = (fx + fw / 2) as i16;
    let start_y = (fy + 10) as i16;
    client
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            client.root,
            start_x,
            start_y,
            0,
        )
        .expect("move to titlebar");
    client
        .conn
        .xtest_fake_input(
            xproto::BUTTON_PRESS_EVENT,
            1,
            x11rb::CURRENT_TIME,
            client.root,
            start_x,
            start_y,
            0,
        )
        .expect("press titlebar");
    client.conn.flush().expect("flush");
    thread::sleep(Duration::from_millis(30));
    client
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            client.root,
            300,
            200,
            0,
        )
        .expect("drag to seat0");
    client.conn.flush().expect("flush");
    thread::sleep(Duration::from_millis(30));
    client
        .conn
        .xtest_fake_input(
            xproto::BUTTON_RELEASE_EVENT,
            1,
            x11rb::CURRENT_TIME,
            client.root,
            300,
            200,
            0,
        )
        .expect("release on seat0");
    client.conn.flush().expect("flush");

    assert!(agent_client.until(Duration::from_secs(3), |ac| {
        !ac.agent_windows().contains(&win)
            && ac.core_focus() == win
            && ac
                .focus_trace
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, FocusTrace::FocusIn { win: w, dev: 3, .. } if *w == win))
    }));
    thread::sleep(Duration::from_millis(60));
    let _ = agent_client.pump();
    let trace = agent_client.take_focus_trace();
    assert_seat0_focus_clean(&trace, win, agent_kbd, true);

    manager.stop();
}

/// Seat-1 input injector: its own connection whose XTEST events come from the `Agent` devices.
struct AgentInput {
    conn: RustConnection,
    root: Window,
    ptr: u8,
    kbd: u8,
}

impl AgentInput {
    fn new(display: &str, client: &TestClient, agent_ptr: u16) -> Self {
        assert!(client.until(Duration::from_secs(3), |c| {
            let d = c.mpx_devices();
            d.agent_xtest_ptr.is_some() && d.agent_xtest_kbd.is_some()
        }));
        let d = client.mpx_devices();
        let (conn, _) = x11rb::connect(Some(display)).expect("connect");
        conn.xinput_xi_query_version(2, 0)
            .expect("xi2")
            .reply()
            .expect("xi2");
        conn.xinput_xi_set_client_pointer(x11rb::NONE, agent_ptr)
            .expect("client pointer")
            .check()
            .expect("client pointer");
        Self {
            conn,
            root: client.root,
            ptr: d.agent_xtest_ptr.unwrap(),
            kbd: d.agent_xtest_kbd.unwrap(),
        }
    }

    fn fake(&self, kind: u8, detail: u8, x: i32, y: i32, device: u8) {
        self.conn
            .xtest_fake_input(
                kind,
                detail,
                x11rb::CURRENT_TIME,
                self.root,
                x as i16,
                y as i16,
                device,
            )
            .expect("fake")
            .check()
            .expect("fake");
    }

    fn motion(&self, x: i32, y: i32) {
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x, y, self.ptr);
    }

    fn button(&self, button: u8, down: bool) {
        let kind = if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.fake(kind, button, 0, 0, self.ptr);
    }

    fn key(&self, keycode: u8, down: bool) {
        let kind = if down {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.fake(kind, keycode, 0, 0, self.kbd);
    }
}

impl TestClient {
    /// The user's own input: the core seat's XTEST devices.
    fn user_input(&self, kind: u8, detail: u8, x: i32, y: i32) {
        self.conn
            .xtest_fake_input(
                kind,
                detail,
                x11rb::CURRENT_TIME,
                self.root,
                x as i16,
                y as i16,
                0,
            )
            .expect("fake")
            .check()
            .expect("fake");
    }

    fn settle(&self) {
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(15));
            let _ = self.pump();
        }
    }
}

/// A user window and an agent window on their screens, each focused on its seat.
fn two_windows(client: &TestClient, display: &str, agent_kbd: u16) -> (Window, TestClient, Window) {
    let user_win = client.create_window("UserWin", Some((300, 200)), 400, 300, Some(1001), None);
    client.map_window(user_win);
    assert!(
        client.until(Duration::from_secs(3), |c| c.active_window() == Some(user_win)
            && c.core_focus() == user_win)
    );
    let agent_client = TestClient::connect(display);
    let agent_win = agent_client.create_window("AgentWin", None, 500, 360, Some(2002), None);
    agent_client.map_window(agent_win);
    assert!(client.until(Duration::from_secs(3), |c| {
        let _ = agent_client.pump();
        c.active_window() == Some(agent_win)
    }));
    client.send_move_to_agent(agent_win, true);
    assert!(client.until(Duration::from_secs(3), |c| {
        let _ = agent_client.pump();
        c.agent_windows() == vec![agent_win]
            && c.active_window() == Some(user_win)
            && c.core_focus() == user_win
            && c.agent_focus(agent_kbd) == agent_win
    }));
    (user_win, agent_client, agent_win)
}

#[test]
fn the_agents_pointer_leaves_a_window_the_user_drags() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (user_win, _agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    let agent = AgentInput::new(&display, &client, agent_ptr);
    let (ux, uy, _, _) = client.root_origin(user_win);
    let (ax, ay, _, _) = client.root_origin(agent_win);
    agent.motion(ax + 100, ay + 100);
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 150, uy - 8);
    client.user_input(xproto::BUTTON_PRESS_EVENT, 1, 0, 0);
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 180, uy + 12);
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 190, uy + 22);
    client.settle();
    let dragged = client.root_origin(user_win);
    assert_eq!(
        (dragged.0, dragged.1),
        (ux + 40, uy + 30),
        "the user's drag moves the window"
    );
    // The agent's pointer over its own window's title bar.
    agent.motion(ax + 100, ay - 8);
    agent.motion(ax + 120, ay - 9);
    client.settle();
    let after = client.root_origin(user_win);
    agent.button(1, true);
    agent.button(1, false);
    client.settle();
    let clicked = client.root_origin(user_win);
    let on_agent = client.agent_windows();
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 200, uy + 32);
    client.user_input(xproto::BUTTON_RELEASE_EVENT, 1, 0, 0);
    client.settle();
    assert_eq!(after, dragged, "agent motion moved the user's dragged window");
    assert_eq!(clicked, dragged, "agent click moved the user's dragged window");
    assert_eq!(
        on_agent,
        vec![agent_win],
        "agent click sent the user's window away"
    );
    let end = client.root_origin(user_win);
    assert_eq!(
        (end.0, end.1),
        (ux + 50, uy + 40),
        "the drag goes on to its release"
    );
    manager.stop();
}

#[test]
fn a_key_bind_the_agent_presses_leaves_the_users_window() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (user_win, agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    let agent = AgentInput::new(&display, &client, agent_ptr);
    let (ax, ay, _, _) = client.root_origin(agent_win);
    let _ = client.pump();
    let alt = client.keycode_for_keysym(0xffe9);
    let f4 = client.keycode_for_keysym(0xffc1);
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, 900, 1400);
    // On its own screen, then where a drag that ends on the user's screen leaves its pointer.
    for (x, y) in [(ax + 100, ay + 100), (700, 1500)] {
        agent.motion(x, y);
        agent.key(alt, true);
        agent.key(f4, true);
        agent.key(f4, false);
        agent.key(alt, false);
        client.settle();
        let _ = agent_client.pump();
        let list = client.client_list();
        assert!(
            list.contains(&user_win),
            "the agent's Alt+F4 at {x},{y} closed the user's window (agent's there: {})",
            list.contains(&agent_win)
        );
    }
    manager.stop();
}

#[test]
fn a_connection_back_from_the_agent_screen_gets_the_users_pointer() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (_user_win, agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    assert_eq!(client.client_pointer(agent_win), Some((true, agent_ptr)));
    agent_client.conn.destroy_window(agent_win).unwrap();
    agent_client.conn.flush().unwrap();
    assert!(client.until(Duration::from_secs(3), |c| c.agent_windows().is_empty()));
    let next = agent_client.create_window("Next", Some((500, 300)), 300, 200, Some(3003), None);
    agent_client.map_window(next);
    assert!(client.until(Duration::from_secs(3), |c| {
        let _ = agent_client.pump();
        c.client_list().contains(&next)
    }));
    client.settle();
    assert!(!client.agent_windows().contains(&next));
    assert_eq!(
        client.client_pointer(next),
        Some((true, 2)),
        "a user's window keeps the agent's pointer"
    );
    manager.stop();
}

#[test]
fn the_agents_click_leaves_the_users_menu_open() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (user_win, agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    let agent = AgentInput::new(&display, &client, agent_ptr);
    let (ux, uy, _, _) = client.root_origin(user_win);
    let (ax, ay, _, _) = client.root_origin(agent_win);
    let menus = || manager.remote().view().map_or(0, |v| v.menus.len());
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 150, uy - 8);
    client.user_input(xproto::BUTTON_PRESS_EVENT, 3, 0, 0);
    client.user_input(xproto::BUTTON_RELEASE_EVENT, 3, 0, 0);
    client.settle();
    assert_eq!(menus(), 1, "the title bar's menu is open");
    let _ = agent_client.pump();
    agent.motion(ax + 100, ay + 100);
    client.settle();
    assert_eq!(menus(), 1, "agent motion closed the user's menu");
    agent.button(1, true);
    agent.button(1, false);
    client.settle();
    let got = agent_client
        .pump()
        .iter()
        .any(|(w, ev)| *w == agent_win && matches!(ev, Event::ButtonPress(_)));
    assert_eq!(
        menus(),
        1,
        "agent click closed the user's menu (click delivered: {got})"
    );
    assert!(got, "the agent's click reached its window");
    agent.motion(ax + 100, ay - 8);
    agent.button(1, true);
    agent.button(1, false);
    client.settle();
    assert_eq!(menus(), 1, "agent click on a title bar closed the user's menu");
    manager.stop();
}

#[test]
fn a_drag_an_agents_program_asks_for_leaves_the_users_pointer() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (user_win, agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    let agent = AgentInput::new(&display, &client, agent_ptr);
    let (ux, uy, _, _) = client.root_origin(user_win);
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 100, uy + 100);
    let (ax, ay, _, _) = client.root_origin(agent_win);
    agent.motion(ax + 100, ay + 20);
    agent.button(1, true);
    client.settle();
    let _ = agent_client.pump();
    let moveresize = client
        .conn
        .intern_atom(false, b"_NET_WM_MOVERESIZE")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    agent_client
        .conn
        .send_event(
            false,
            client.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(
                32,
                agent_win,
                moveresize,
                [(ax + 100) as u32, (ay + 20) as u32, 8, 1, 1],
            ),
        )
        .unwrap();
    agent_client.conn.flush().unwrap();
    client.settle();
    let grab = client
        .conn
        .grab_pointer(
            false,
            client.root,
            EventMask::BUTTON_PRESS,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
            0u32,
            0u32,
            x11rb::CURRENT_TIME,
        )
        .unwrap()
        .reply()
        .unwrap()
        .status;
    client.conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
    client.user_input(xproto::MOTION_NOTIFY_EVENT, 0, ux + 130, uy + 120);
    client.settle();
    let moved = client.root_origin(agent_win);
    agent.button(1, false);
    client.settle();
    assert_eq!(
        grab,
        xproto::GrabStatus::SUCCESS,
        "the user's pointer is held for the agent's drag"
    );
    assert_eq!(
        (moved.0, moved.1),
        (ax, ay),
        "the user's pointer drags the agent's window"
    );
    manager.stop();
}

/// Computer Use gives the program it clicks the agent's pointer; one with a window on each screen
/// is the user's too.
#[test]
fn a_program_with_a_window_on_each_screen_keeps_the_users_pointer() {
    let Some((_server, display, client, manager, agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (_user_win, program, agent_win) = two_windows(&client, &display, agent_kbd);
    let users = program.create_window("Users", Some((500, 300)), 300, 200, Some(3003), None);
    program.map_window(users);
    let has_pointer = |device: u16| {
        client.until(Duration::from_secs(3), |c| {
            let _ = program.pump();
            c.client_list().contains(&users) && c.client_pointer(users) == Some((true, device))
        })
    };
    assert!(has_pointer(2), "a window with the user");

    let give_agents = || {
        let cookie = client.conn.xinput_xi_set_client_pointer(agent_win, agent_ptr);
        cookie.unwrap().check().unwrap();
        assert!(has_pointer(agent_ptr));
    };
    let agent = AgentInput::new(&display, &client, agent_ptr);
    let (x, y, _, _) = client.root_origin(agent_win);
    agent.motion(x + 100, y + 100);
    give_agents();
    agent.button(1, true);
    agent.button(1, false);
    assert!(has_pointer(2), "after a click of the agent");

    give_agents();
    program.conn.destroy_window(agent_win).unwrap();
    program.conn.flush().unwrap();
    assert!(has_pointer(2), "after the agent's window closed");
    manager.stop();
}

/// The seat stays on the X server when its session ends, and so does the pointer of its programs.
#[test]
fn a_seat_left_behind_gives_its_programs_back_where_there_is_no_agent_screen() {
    let Some((_server, display)) = start_xvfb() else {
        panic!("Xvfb is needed for this test");
    };
    let client = TestClient::connect(&display);
    add_agent_seat(&client);
    let agent_ptr = client.mpx_devices().agent_ptr.unwrap();
    let left = client.create_window("Left", Some((300, 200)), 400, 300, Some(1001), None);
    client.conn.map_window(left).unwrap().check().unwrap();
    let cookie = client.conn.xinput_xi_set_client_pointer(left, agent_ptr);
    cookie.unwrap().check().unwrap();
    let manager = spawn_manager(&display, &client);
    assert!(client.until(Duration::from_secs(3), |c| {
        c.client_list().contains(&left) && c.client_pointer(left) == Some((true, 2))
    }));
    manager.stop();
}

/// A server that has none, or that turned the seat off, says so before the manager looks.
#[test]
fn a_host_without_an_agent_screen_is_heard_before_the_root_windows_property() {
    let Some((_server, display)) = start_xvfb() else {
        panic!("Xvfb is needed for this test");
    };
    let client = TestClient::connect(&display);
    let rect = [1928u32, 1088, 1920, 1080];
    let atom = client.atoms._SELKIES_AGENT_SCREEN;
    client
        .conn
        .change_property32(PropMode::REPLACE, client.root, atom, AtomEnum::CARDINAL, &rect)
        .unwrap()
        .check()
        .unwrap();
    let manager = started(&display, &client, |env, control| {
        selkies_wm::x11::spawn_hosted(&display, env, control, None)
    });
    let window = client.create_window("There", Some((2100, 1200)), 400, 300, Some(1001), None);
    client.map_window(window);
    assert!(client.until(Duration::from_secs(3), |c| c.active_window() == Some(window)));
    assert!(client.agent_windows().is_empty());
    assert!(client.mpx_devices().agent_ptr.is_none(), "a seat was made");
    manager.stop();
}

/// `wmctrl -a` and `xdotool windowactivate` ask for the window's desktop, which is all of them.
#[test]
fn activating_an_agents_window_leaves_the_user_on_the_desktop() {
    let Some((_server, display, client, manager, _agent_ptr, agent_kbd)) = spawn_mpx_test_session() else {
        panic!("Xvfb is needed for this test");
    };
    let (user_win, _agent_client, agent_win) = two_windows(&client, &display, agent_kbd);
    let ask = |window: Window, kind: u32, value: u32| {
        let event = ClientMessageEvent::new(32, window, kind, [value, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let sent = client.conn.send_event(false, client.root, mask, event);
        sent.unwrap().check().unwrap();
    };
    ask(client.root, client.atoms._NET_CURRENT_DESKTOP, 0xffff_ffff);
    ask(agent_win, client.atoms._NET_ACTIVE_WINDOW, 2);
    client.settle();
    assert_eq!(client.active_window(), Some(user_win));
    assert_eq!(client.core_focus(), user_win);
    assert_eq!(client.agent_focus(agent_kbd), agent_win);
    manager.stop();
}
