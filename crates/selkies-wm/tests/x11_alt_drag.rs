/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! X11 integration tests for `Context::Frame` Alt+click/drag passive client grabs,
//! press-time modifier preservation across the drag threshold, and lock-mask
//! click-to-focus on `ButtonPress`-selecting clients.

use std::cell::RefCell;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use selkies_wm::config::Policy;
use selkies_wm::session::{SessionControl, SessionEnv, SessionPolicy};
use x11rb::connection::Connection;
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt, CreateWindowAux, EventMask, KeyButMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _MOTIF_WM_HINTS,
        _NET_ACTIVE_WINDOW,
        _NET_SUPPORTING_WM_CHECK,
    }
}

const WIDTH: u16 = 1024;
const HEIGHT: u16 = 768;
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_ALT_L: u32 = 0xffe9;

/// A throwaway X server, stopped when the test ends.
struct Xvfb(Child);

impl Drop for Xvfb {
    /// Ended with SIGTERM, on which it removes its lock and socket, so its display number is
    /// free for the next run.
    fn drop(&mut self) {
        if let Ok(pid) = i32::try_from(self.0.id()) {
            // SAFETY: kill has no memory preconditions; the pid is our own unreaped child.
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

/// The process holding display `number`'s lock, if one does.
fn lock_holder(number: u32) -> Option<i32> {
    std::fs::read_to_string(format!("/tmp/.X{number}-lock"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// `Xvfb` on PATH, on a display number no running server holds, and its display name. A lock
/// whose process is gone is the server's to clear; a number another server takes first is
/// passed over, as the lock names that server rather than this one.
fn xvfb() -> (Xvfb, String) {
    // SAFETY: kill with signal 0 only checks that the process exists.
    let held = |number| lock_holder(number).is_some_and(|pid| unsafe { libc::kill(pid, 0) } == 0);
    for number in (160..250).filter(|n| !held(*n)).take(8) {
        let display = format!(":{number}");
        let child = Command::new("Xvfb")
            .args([
                display.as_str(),
                "-screen",
                "0",
                &format!("{WIDTH}x{HEIGHT}x24"),
                "-noreset",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("Xvfb on PATH");
        let mut server = Xvfb(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && matches!(server.0.try_wait(), Ok(None)) {
            if x11rb::connect(Some(&display)).is_ok() {
                if lock_holder(number) == i32::try_from(server.0.id()).ok() {
                    return (server, display);
                }
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    panic!("no display number from 160 yielded an Xvfb of this test's own");
}

/// An X11 test client with XTEST input injection and recorded `ButtonPress` delivery.
struct Client {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    /// `ButtonPress` event windows observed on this connection since the last drain.
    button_presses: RefCell<Vec<Window>>,
}

impl Client {
    /// Connects to `display` and interns the WM atoms used by the assertions.
    fn connect(display: &str) -> Self {
        let (conn, screen) = x11rb::connect(Some(display)).expect("connect");
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn).expect("atoms").reply().expect("atoms");
        Self {
            conn,
            root,
            atoms,
            button_presses: RefCell::new(Vec::new()),
        }
    }

    /// Drains queued X11 events and records any `ButtonPress` event windows.
    fn drain_events(&self) {
        while let Some(event) = self.conn.poll_for_event().expect("events") {
            if let Event::ButtonPress(e) = event {
                self.button_presses.borrow_mut().push(e.event);
            }
        }
    }

    /// Drains queued events and clears the recorded `ButtonPress` list.
    fn clear_button_presses(&self) {
        self.drain_events();
        self.button_presses.borrow_mut().clear();
    }

    /// Syncs with the X server and observes events for `window`, returning any `ButtonPress`
    /// event windows that arrive during that negative-observation window.
    fn observe_button_presses(&self, window: Duration) -> Vec<Window> {
        let _ = self.conn.get_input_focus().expect("sync").reply();
        let _ = self.until(window, |c| !c.button_presses.borrow().is_empty());
        std::mem::take(&mut *self.button_presses.borrow_mut())
    }

    /// Polls `done` every 20 ms until it returns `true` or `timeout` elapses.
    fn until(&self, timeout: Duration, done: impl Fn(&Client) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_events();
            if done(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reads a single `WINDOW` property on the root window.
    fn root_window(&self, atom: u32) -> Option<Window> {
        self.conn
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    /// Returns `_NET_ACTIVE_WINDOW` from the root window, if set.
    fn active(&self) -> Option<Window> {
        self.root_window(self.atoms._NET_ACTIVE_WINDOW)
    }

    /// Returns the window that currently holds X11 input focus.
    fn input_focus(&self) -> Window {
        self.conn
            .get_input_focus()
            .expect("focus")
            .reply()
            .expect("focus")
            .focus
    }

    /// Returns the reparented frame window of `window`.
    fn frame_window(&self, window: Window) -> Window {
        self.conn
            .query_tree(window)
            .expect("tree")
            .reply()
            .expect("tree")
            .parent
    }

    /// Returns the `(x, y, width, height)` geometry of `window`'s reparented frame.
    fn frame(&self, window: Window) -> (i32, i32, i32, i32) {
        let frame = self.frame_window(window);
        let g = self
            .conn
            .get_geometry(frame)
            .expect("geometry")
            .reply()
            .expect("geometry");
        (
            i32::from(g.x),
            i32::from(g.y),
            i32::from(g.width),
            i32::from(g.height),
        )
    }

    /// Creates, names, disables decorations on, maps, and waits for focus on a CSD window.
    fn map_csd(&self, name: &str, at: (i16, i16), width: u16, height: u16) -> Window {
        let window = self.conn.generate_id().expect("id");
        self.conn
            .create_window(
                0,
                window,
                self.root,
                at.0,
                at.1,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().background_pixel(0x00ff_ffff).event_mask(
                    EventMask::STRUCTURE_NOTIFY
                        | EventMask::FOCUS_CHANGE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION,
                ),
            )
            .expect("create");
        self.conn
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                name.as_bytes(),
            )
            .expect("name");
        self.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 1, 0, 0, 0, 0, 0, 0, 0],
            )
            .expect("hints");
        let motif = self.atoms._MOTIF_WM_HINTS;
        self.conn
            .change_property32(PropMode::REPLACE, window, motif, motif, &[2, 0, 0, 0, 0])
            .expect("disable decorations");
        let mut hints = WmSizeHints::new();
        hints.position = Some((
            WmSizeHintsSpecification::UserSpecified,
            i32::from(at.0),
            i32::from(at.1),
        ));
        hints.set_normal_hints(&self.conn, window).expect("normal hints");
        self.conn.map_window(window).expect("map");
        self.conn.flush().expect("flush");
        assert!(
            self.until(Duration::from_secs(5), |c| {
                c.active() == Some(window) && c.input_focus() == window
            }),
            "CSD window {window:#x} did not map and focus"
        );
        window
    }

    /// Looks up the X11 keycode whose first keysym matches `target_keysym`.
    fn keycode_for(&self, target_keysym: u32) -> u8 {
        let setup = self.conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        let mapping = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .expect("keyboard mapping")
            .reply()
            .expect("keyboard mapping");
        let per = usize::from(mapping.keysyms_per_keycode);
        for (i, chunk) in mapping.keysyms.chunks(per).enumerate() {
            if chunk.first().copied() == Some(target_keysym) {
                return min + u8::try_from(i).expect("keycode range");
            }
        }
        panic!("no keycode found for keysym {target_keysym:#x}");
    }

    /// Injects a synthetic key press or release via XTEST.
    fn fake_key(&self, keycode: u8, pressed: bool) {
        let kind = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(kind, keycode, x11rb::CURRENT_TIME, self.root, 0, 0, 0)
            .expect("fake key");
        self.conn.flush().expect("flush");
    }

    /// Injects a synthetic root-coordinate pointer motion event via XTEST.
    fn fake_motion(&self, x: i32, y: i32) {
        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                self.root,
                x as i16,
                y as i16,
                0,
            )
            .expect("fake motion");
        self.conn.flush().expect("flush");
    }

    /// Injects a synthetic pointer button press or release at `(x, y)` via XTEST.
    fn fake_button(&self, button: u8, pressed: bool, x: i32, y: i32) {
        let kind = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(
                kind,
                button,
                x11rb::CURRENT_TIME,
                self.root,
                x as i16,
                y as i16,
                0,
            )
            .expect("fake button");
        self.conn.flush().expect("flush");
    }

    /// Queries the current root pointer modifier and button mask.
    fn pointer_mask(&self) -> KeyButMask {
        self.conn
            .query_pointer(self.root)
            .expect("query pointer")
            .reply()
            .expect("query pointer")
            .mask
    }

    /// Returns `frame`'s index in the root window's bottom-to-top stacking order.
    fn stack_index(&self, frame: Window) -> usize {
        self.conn
            .query_tree(self.root)
            .expect("query tree")
            .reply()
            .expect("query tree")
            .children
            .iter()
            .position(|&w| w == frame)
            .expect("frame in root stack")
    }
}

/// Starts the X11 window manager on `display` and waits until `_NET_SUPPORTING_WM_CHECK` appears.
fn start_manager(display: &str, client: &Client) -> selkies_wm::x11::ManagerHandle {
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
    let manager =
        selkies_wm::x11::spawn_with_config(display, env, control, selkies_wm::config::Config::default())
            .expect("the manager starts");
    let check = client.atoms._NET_SUPPORTING_WM_CHECK;
    assert!(
        client.until(Duration::from_secs(10), |c| c.root_window(check).is_some()),
        "the manager never named its check window"
    );
    manager
}

/// Verifies `A-Left` move (held and momentary `Alt`), `A-Right` resize, and `A-Middle` lower
/// on a `ButtonPress`-selecting CSD window, ensuring consumed presses never reach the client.
#[test]
fn csd_alt_drag_moves_resizes_and_consumes_client_presses() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);

    let csd = client.map_csd("csd", (120, 100), 360, 260);
    let initial = client.frame(csd);
    assert_eq!(initial, (120, 100, 360, 260));

    let alt = client.keycode_for(XK_ALT_L);
    client.clear_button_presses();

    // 1) Hold Alt_L, press Button 1 inside the CSD window, drag past 8px, release Button 1, release Alt_L.
    let start = (initial.0 + 180, initial.1 + 130);
    client.fake_motion(start.0, start.1);
    client.fake_key(alt, true);
    assert!(
        client.until(Duration::from_secs(2), |c| {
            c.pointer_mask().contains(KeyButMask::MOD1)
        }),
        "Alt_L press did not set Mod1"
    );
    client.fake_button(1, true, start.0, start.1);
    thread::sleep(Duration::from_millis(50));
    client.fake_motion(start.0 + 40, start.1 + 30);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.frame(csd) == (initial.0 + 40, initial.1 + 30, initial.2, initial.3)
        }),
        "A-Left Drag did not move the CSD window: {:?}",
        client.frame(csd)
    );
    client.fake_button(1, false, start.0 + 40, start.1 + 30);
    client.fake_key(alt, false);
    assert!(
        client.until(Duration::from_secs(2), |c| {
            !c.pointer_mask().contains(KeyButMask::MOD1)
        }),
        "Alt_L release did not clear Mod1"
    );
    assert!(
        client
            .observe_button_presses(Duration::from_millis(150))
            .is_empty(),
        "CSD client must not receive ButtonPress consumed by A-Left"
    );

    // 2) Momentary Alt_L at press time: release Alt_L BEFORE crossing the 8px drag threshold.
    let after_first = client.frame(csd);
    let start2 = (after_first.0 + 180, after_first.1 + 130);
    client.fake_motion(start2.0, start2.1);
    client.fake_key(alt, true);
    assert!(client.until(Duration::from_secs(2), |c| {
        c.pointer_mask().contains(KeyButMask::MOD1)
    }));
    client.fake_button(1, true, start2.0, start2.1);
    thread::sleep(Duration::from_millis(50));
    client.fake_key(alt, false);
    assert!(client.until(Duration::from_secs(2), |c| {
        !c.pointer_mask().contains(KeyButMask::MOD1)
    }));
    client.fake_motion(start2.0 + 35, start2.1 + 25);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.frame(csd)
                == (
                    after_first.0 + 35,
                    after_first.1 + 25,
                    after_first.2,
                    after_first.3,
                )
        }),
        "momentary A-Left Drag failed to move after Alt release: {:?}",
        client.frame(csd)
    );
    client.fake_button(1, false, start2.0 + 35, start2.1 + 25);
    assert!(
        client
            .observe_button_presses(Duration::from_millis(150))
            .is_empty(),
        "CSD client must not receive ButtonPress on momentary A-Left Drag"
    );

    // 3) A-Right Drag near the bottom-right quadrant resizes the CSD window and consumes the press.
    let before_resize = client.frame(csd);
    let resize_start = (
        before_resize.0 + before_resize.2 - 30,
        before_resize.1 + before_resize.3 - 30,
    );
    client.fake_motion(resize_start.0, resize_start.1);
    client.fake_key(alt, true);
    assert!(client.until(Duration::from_secs(2), |c| {
        c.pointer_mask().contains(KeyButMask::MOD1)
    }));
    client.fake_button(3, true, resize_start.0, resize_start.1);
    thread::sleep(Duration::from_millis(50));
    client.fake_motion(resize_start.0 + 30, resize_start.1 + 20);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.frame(csd)
                == (
                    before_resize.0,
                    before_resize.1,
                    before_resize.2 + 30,
                    before_resize.3 + 20,
                )
        }),
        "A-Right Drag did not resize the CSD window: {:?}",
        client.frame(csd)
    );
    client.fake_button(3, false, resize_start.0 + 30, resize_start.1 + 20);
    client.fake_key(alt, false);
    assert!(client.until(Duration::from_secs(2), |c| {
        !c.pointer_mask().contains(KeyButMask::MOD1)
    }));
    assert!(
        client
            .observe_button_presses(Duration::from_millis(150))
            .is_empty(),
        "CSD client must not receive ButtonPress consumed by A-Right"
    );

    // 4) A-Middle Press lowers the CSD window behind an overlapping window and consumes the press.
    let under = client.map_csd("under", (260, 220), 320, 220);
    // Click the CSD window to bring it on top first.
    let click_csd = (before_resize.0 + 20, before_resize.1 + 20);
    client.fake_motion(click_csd.0, click_csd.1);
    client.fake_button(1, true, click_csd.0, click_csd.1);
    client.fake_button(1, false, click_csd.0, click_csd.1);
    assert!(client.until(Duration::from_secs(3), |c| {
        c.active() == Some(csd) && c.stack_index(c.frame_window(csd)) > c.stack_index(c.frame_window(under))
    }));
    client.clear_button_presses();

    client.fake_key(alt, true);
    assert!(client.until(Duration::from_secs(2), |c| {
        c.pointer_mask().contains(KeyButMask::MOD1)
    }));
    client.fake_button(2, true, click_csd.0, click_csd.1);
    client.fake_button(2, false, click_csd.0, click_csd.1);
    client.fake_key(alt, false);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.stack_index(c.frame_window(csd)) < c.stack_index(c.frame_window(under))
        }),
        "A-Middle did not lower the CSD window below the other window"
    );
    assert!(
        client
            .observe_button_presses(Duration::from_millis(150))
            .is_empty(),
        "CSD client must not receive ButtonPress consumed by A-Middle"
    );

    manager.stop();
}

/// Verifies that a plain left click on a background `ButtonPress`-selecting window still
/// focuses, raises, and replays the click to the client when `CapsLock` is engaged.
#[test]
fn plain_click_focuses_raises_and_replays_with_caps_lock_on() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);

    let first = client.map_csd("first", (60, 60), 420, 320);
    let second = client.map_csd("second", (220, 140), 320, 220);
    assert_eq!(client.active(), Some(second));
    let above = |upper, lower| {
        client.until(Duration::from_secs(2), |c| {
            c.stack_index(c.frame_window(upper)) > c.stack_index(c.frame_window(lower))
        })
    };
    assert!(above(second, first));

    let caps = client.keycode_for(XK_CAPS_LOCK);
    client.fake_key(caps, true);
    client.fake_key(caps, false);
    assert!(
        client.until(Duration::from_secs(2), |c| {
            c.pointer_mask().contains(KeyButMask::LOCK)
        }),
        "Caps_Lock did not engage LockMask"
    );

    client.clear_button_presses();
    let spot = (90, 90);
    client.fake_motion(spot.0, spot.1);
    client.fake_button(1, true, spot.0, spot.1);
    client.fake_button(1, false, spot.0, spot.1);

    assert!(
        client.until(Duration::from_secs(3), |c| {
            c.active() == Some(first) && c.input_focus() == first
        }),
        "click with Caps_Lock on did not focus the first window"
    );
    assert!(
        above(first, second),
        "click with Caps_Lock on did not raise the first window"
    );
    assert!(
        client.until(Duration::from_secs(2), |c| {
            c.drain_events();
            c.button_presses.borrow().contains(&first)
        }),
        "replayed plain click with Caps_Lock on did not reach the client"
    );

    manager.stop();
}
