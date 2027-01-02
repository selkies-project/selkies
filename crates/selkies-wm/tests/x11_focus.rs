/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The X11 manager gives the input focus to the window it makes active.
//!
//! Runs the manager on an Xvfb of its own and maps two windows in turn from a client that
//! answers `WM_TAKE_FOCUS` as GTK does: a `SetInputFocus` of its own with the message's time, a
//! moment after the message. The first window maps under the pointer, so the manager handles a
//! crossing event stamped before the client's answer. A click then focuses the first window,
//! an activation through `_NET_ACTIVE_WINDOW` the second, and a click the manager reads behind
//! a third window's mapping the first again. Each window has to hold the X
//! input focus once `_NET_ACTIVE_WINDOW` names it; the server ignores a `SetInputFocus` stamped
//! before the last focus change, which leaves the keys with a window that is no longer active.

use std::cell::Cell;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use selkies_wm::config::Policy;
use selkies_wm::session::{SessionControl, SessionEnv, SessionPolicy};
use x11rb::connection::Connection;
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::Event;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xfixes;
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
        _NET_SUPPORTING_WM_CHECK,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _MOTIF_WM_HINTS,
        _NET_WM_MOVERESIZE,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
    }
}

const WIDTH: u16 = 1024;
const HEIGHT: u16 = 768;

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
    for number in (160..250).filter(|n| !held(*n)) {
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

/// A client of its own with toplevels that take the focus as GTK's do.
struct Client {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
}

impl Client {
    fn connect(display: &str) -> Client {
        let (conn, screen) = x11rb::connect(Some(display)).expect("connect");
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn).expect("atoms").reply().expect("atoms");
        Client { conn, root, atoms }
    }

    /// A toplevel of `width` x `height` that takes the focus (the input hint) and asks for
    /// `WM_TAKE_FOCUS`, mapped.
    fn map(&self, name: &str, width: u16, height: u16) -> Window {
        let window = self.map_unflushed(name, None, width, height);
        self.conn.flush().expect("flush");
        window
    }

    /// The same, at `at` where given (a position the user chose, which the manager keeps), its
    /// requests left unflushed.
    fn map_unflushed(&self, name: &str, at: Option<(i16, i16)>, width: u16, height: u16) -> Window {
        let window = self.create_toplevel(name, at, width, height);
        self.conn.map_window(window).expect("map");
        window
    }

    /// Create a toplevel so the client can set its ICCCM and EWMH properties before mapping.
    fn create_toplevel(&self, name: &str, at: Option<(i16, i16)>, width: u16, height: u16) -> Window {
        let window = self.conn.generate_id().expect("id");
        let (x, y) = at.unwrap_or((0, 0));
        self.conn
            .create_window(
                0,
                window,
                self.root,
                x,
                y,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .background_pixel(0x00ff_ffff)
                    .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::FOCUS_CHANGE),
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
        self.set_input_hint(window, true);
        self.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                self.atoms.WM_PROTOCOLS,
                AtomEnum::ATOM,
                &[self.atoms.WM_TAKE_FOCUS],
            )
            .expect("protocols");
        if let Some((x, y)) = at {
            let mut hints = WmSizeHints::new();
            hints.position = Some((
                WmSizeHintsSpecification::UserSpecified,
                i32::from(x),
                i32::from(y),
            ));
            hints.set_normal_hints(&self.conn, window).expect("normal hints");
        }
        window
    }

    fn set_input_hint(&self, window: Window, input: bool) {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, u32::from(input), 0, 0, 0, 0, 0, 0, 0],
            )
            .expect("hints");
    }

    /// Read the offer without accepting it, leaving the client's focus decision to the test.
    fn focus_offer(&self, window: Window) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match self.conn.poll_for_event().expect("event") {
                Some(Event::ClientMessage(message))
                    if message.window == window
                        && message.type_ == self.atoms.WM_PROTOCOLS
                        && message.data.as_data32()[0] == self.atoms.WM_TAKE_FOCUS =>
                {
                    return message.data.as_data32()[1];
                }
                None => thread::sleep(Duration::from_millis(10)),
                _ => {}
            }
        }
        panic!("no WM_TAKE_FOCUS offer for {window:#x}");
    }

    /// Answer what reached the client: a `WM_TAKE_FOCUS` with the client's own `SetInputFocus`
    /// at the message's time, a moment after it, as a client busy with its own mapping does.
    fn answer(&self) {
        while let Some(event) = self.conn.poll_for_event().expect("events") {
            if let Event::ClientMessage(message) = event {
                let data = message.data.as_data32();
                if message.type_ == self.atoms.WM_PROTOCOLS && data[0] == self.atoms.WM_TAKE_FOCUS {
                    thread::sleep(Duration::from_millis(30));
                    let _ = self
                        .conn
                        .set_input_focus(InputFocus::PARENT, message.window, data[1]);
                    let _ = self.conn.flush();
                }
            }
        }
    }

    fn input_focus(&self) -> Window {
        self.conn
            .get_input_focus()
            .expect("focus")
            .reply()
            .expect("focus")
            .focus
    }

    fn root_window(&self, atom: u32) -> Option<Window> {
        self.conn
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn active(&self) -> Option<Window> {
        self.root_window(self.atoms._NET_ACTIVE_WINDOW)
    }

    /// The frame the manager reparented a client into.
    fn frame_window(&self, window: Window) -> Window {
        self.conn
            .query_tree(window)
            .expect("tree")
            .reply()
            .expect("tree")
            .parent
    }

    /// The frame the manager put `window` in, as the root's child: its rectangle.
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

    /// A point on `window` that `over`'s frame leaves uncovered, in the root's coordinates.
    fn uncovered(&self, window: Window, over: Window) -> (i32, i32) {
        let (x, y, w, h) = self.frame(window);
        let (ox, oy, ow, oh) = self.frame(over);
        [
            (x + 20, y + h - 20),
            (x + w - 20, y + h - 20),
            (x + 20, y + 40),
            (x + w - 20, y + 40),
        ]
        .into_iter()
        .find(|&(px, py)| px < ox || px >= ox + ow || py < oy || py >= oy + oh)
        .expect("a part of the window the other leaves uncovered")
    }

    /// A press and release of the first button at `x`, `y` on the root, as the server injects one.
    fn click(&self, x: i32, y: i32) {
        let (x, y) = (x as i16, y as i16);
        for (kind, detail) in [
            (xproto::MOTION_NOTIFY_EVENT, 0),
            (xproto::BUTTON_PRESS_EVENT, 1),
            (xproto::BUTTON_RELEASE_EVENT, 1),
        ] {
            self.conn
                .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)
                .expect("fake input");
        }
        self.conn.flush().expect("flush");
    }

    /// Activate `window` as a pager or a taskbar does, with no time of its own.
    fn activate(&self, window: Window) {
        let activate = ClientMessageEvent::new(
            32,
            window,
            self.atoms._NET_ACTIVE_WINDOW,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        self.conn
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                activate,
            )
            .expect("activate");
        self.conn.flush().expect("flush");
    }

    /// Wait for `window` to be the active window, then for it to hold the input focus.
    fn holds_focus(&self, window: Window, what: &str) {
        assert!(
            self.until(Duration::from_secs(5), |c| c.active() == Some(window)),
            "{what} {window:#x} was not made active: {:?} is",
            self.active()
        );
        assert!(
            self.until(Duration::from_secs(2), |c| c.input_focus() == window),
            "{what} {window:#x} is active without the input focus, which {:#x} holds",
            self.input_focus()
        );
    }

    /// Answer the client's messages until `done` holds or `timeout` passes; whether it held.
    fn until(&self, timeout: Duration, done: impl Fn(&Client) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.answer();
            if done(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Start a manager on the test display after its root resources have been set.
fn start_manager(display: &str, client: &Client) -> selkies_wm::x11::ManagerHandle {
    start_manager_with_config(display, client, selkies_wm::config::Config::default())
}

/// Start a manager on the test display with an explicit configuration.
fn start_manager_with_config(
    display: &str,
    client: &Client,
    config: selkies_wm::config::Config,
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
    let manager =
        selkies_wm::x11::spawn_with_config(display, env, control, config).expect("the manager starts");
    let check = client.atoms._NET_SUPPORTING_WM_CHECK;
    assert!(
        client.until(Duration::from_secs(10), |c| c.root_window(check).is_some()),
        "the manager never named its check window"
    );
    manager
}

/// The session's scale changes under a maximized window, as when a client's first settings ask
/// for one pixel density and its next for another: the window fits the screen at each.
#[test]
fn a_maximized_window_fits_the_screen_at_a_new_scale() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let set_dpi = |dpi: u32| {
        client
            .conn
            .change_property8(
                PropMode::REPLACE,
                client.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                format!("Xft.dpi:\t{dpi}\n").as_bytes(),
            )
            .expect("resources");
        client.conn.flush().expect("flush");
    };
    set_dpi(192);
    let manager = start_manager(&display, &client);
    let window = client.create_toplevel("maximized", None, 400, 300);
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            window,
            client.atoms._NET_WM_STATE,
            AtomEnum::ATOM,
            &[
                client.atoms._NET_WM_STATE_MAXIMIZED_VERT,
                client.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            ],
        )
        .expect("state");
    client.conn.map_window(window).expect("map");
    client.conn.flush().expect("flush");
    let title_bar = |c: &Client| {
        let g = c
            .conn
            .get_geometry(window)
            .expect("geometry")
            .reply()
            .expect("geometry");
        (i32::from(g.y), i32::from(g.width), i32::from(g.height))
    };
    let screen = (0, 0, i32::from(WIDTH), i32::from(HEIGHT));
    let mut heights = Vec::new();
    for dpi in [192, 96, 192, 96] {
        set_dpi(dpi);
        let expected = heights.iter().rev().nth(1).copied();
        assert!(
            client.until(Duration::from_secs(3), |c| {
                let (top, width, height) = title_bar(c);
                c.frame(window) == screen
                    && (width, top + height) == (i32::from(WIDTH), i32::from(HEIGHT))
                    && expected.map_or(heights.last() != Some(&top), |known| known == top)
            }),
            "at {dpi} dpi the frame is {:?} and the client's top, width, and height {:?}",
            client.frame(window),
            title_bar(&client)
        );
        heights.push(title_bar(&client).0);
    }
    assert_eq!(heights[0], 2 * heights[1], "the title bar follows the scale");
    manager.stop();
}

#[test]
fn a_window_made_active_holds_the_input_focus() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    // Nothing has moved the pointer, which stands at the screen's middle, where the first
    // window maps.
    let first = client.map("first", WIDTH - 40, HEIGHT - 80);
    client.holds_focus(first, "the first window, mapped");
    let under = client
        .conn
        .query_pointer(client.root)
        .expect("pointer")
        .reply()
        .expect("pointer");
    assert_ne!(
        under.child,
        x11rb::NONE,
        "the first window did not map under the pointer"
    );

    let second = client.map("second", 400, 300);
    client.holds_focus(second, "the second window, mapped");

    // A click on the first window where the second does not cover it.
    let spot = client.uncovered(first, second);
    client.click(spot.0, spot.1);
    client.holds_focus(first, "the first window, clicked");

    client.activate(second);
    client.holds_focus(second, "the second window, activated");

    // A click sent with a window's mapping: the manager focuses the new window, stamped with a
    // read of the server's time later than the click, and then the clicked one.
    let spot = client.uncovered(first, second);
    let at = (
        if spot.0 < i32::from(WIDTH) / 2 {
            WIDTH as i16 - 180
        } else {
            20
        },
        if spot.1 < i32::from(HEIGHT) / 2 {
            HEIGHT as i16 - 160
        } else {
            40
        },
    );
    let third = client.map_unflushed("third", Some(at), 160, 120);
    client.click(spot.0, spot.1);
    assert!(
        client.until(Duration::from_secs(5), |c| c
            .active()
            .is_some_and(|a| a != second)),
        "the third window's mapping and the click were not taken"
    );
    client.holds_focus(first, "the first window, clicked behind a mapping");
    assert_ne!(client.input_focus(), third);
    let origin = client
        .conn
        .translate_coordinates(third, client.root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!((origin.dst_x, origin.dst_y), at);
    manager.stop();
}

/// A click on a window that takes no buttons, which climb to its frame, and behind it another
/// window's activation, as a launcher sends one: the manager has read both before it answers the
/// click, and the window activated last keeps the focus.
#[test]
fn a_window_activated_behind_a_click_keeps_the_focus() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let first = client.map("first", WIDTH - 40, HEIGHT - 80);
    client.holds_focus(first, "the first window, mapped");
    let second = client.map("second", 400, 300);
    client.holds_focus(second, "the second window, mapped");
    for _ in 0..5 {
        let spot = client.uncovered(first, second);
        client.click(spot.0, spot.1);
        client.activate(second);
        // Long enough for the click's replay to have climbed.
        client.until(Duration::from_millis(300), |_| false);
        client.holds_focus(second, "the second window, activated behind a click");
    }
    manager.stop();
}

/// A program slow to answer the offer of the focus answers once the focus has gone on to another
/// program's window, by a click made before its own window was there.
#[test]
fn a_late_answer_takes_no_focus_back() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let slow = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let first = client.map("first", 400, 300);
    client.holds_focus(first, "the first window, mapped");
    let (x, y, _, _) = client.frame(first);
    let at = ((x + 600) as i16 % 800, (y + 400) as i16 % 600);
    for turn in 0..5 {
        let late = slow.map_unflushed("late", Some(at), 160, 120);
        slow.click(x + 200, y + 200);
        let offered = slow.focus_offer(late);
        client.holds_focus(first, "the first window, clicked behind a mapping");
        slow.conn
            .set_input_focus(InputFocus::PARENT, late, offered)
            .expect("the late answer");
        slow.conn.sync().expect("answered");
        assert_eq!(client.active(), Some(first), "turn {turn}");
        assert_eq!(
            client.input_focus(),
            first,
            "the late answer took the focus, turn {turn}"
        );
        slow.conn.destroy_window(late).expect("destroy");
        slow.conn.flush().expect("flush");
        client.holds_focus(first, "the first window, after the other went");
    }
    manager.stop();
}

/// Recover the frame's position at its first map from the root's ordered events. Querying
/// its geometry after the map would also pass if the manager moved an already visible frame.
fn first_frame_origin(observer: &RustConnection, frame: Window) -> (i16, i16) {
    observer.sync().expect("sync root events");
    let mut at = None;
    while let Some(event) = observer.poll_for_event().expect("root event") {
        match event {
            Event::CreateNotify(e) if e.window == frame => at = Some((e.x, e.y)),
            Event::ConfigureNotify(e) if e.window == frame => at = Some((e.x, e.y)),
            Event::MapNotify(e) if e.window == frame => return at.expect("frame created before map"),
            _ => {}
        }
    }
    panic!("no first map for {frame:#x}");
}

/// Borderless transient windows must open at their requested root coordinates on the first map.
#[test]
fn positioned_transients_keep_the_client_origin() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let owner = client.map("owner", 480, 320);
    client.holds_focus(owner, "the owner");
    let (observer, _) = x11rb::connect(Some(&display)).expect("connect observer");
    observer
        .change_window_attributes(
            client.root,
            &xproto::ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .expect("watch frame events")
        .check()
        .expect("select root events");

    for kind in [
        client.atoms._NET_WM_WINDOW_TYPE_UTILITY,
        client.atoms._NET_WM_WINDOW_TYPE_DIALOG,
    ] {
        let at = (618, 447);
        let panel = client.create_toplevel("panel", Some(at), 160, 120);
        client
            .conn
            .change_property32(
                PropMode::REPLACE,
                panel,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[owner],
            )
            .unwrap();
        client
            .conn
            .change_property32(
                PropMode::REPLACE,
                panel,
                client.atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                &[kind],
            )
            .unwrap();
        // The client draws this panel without a title bar, so the frame and client origins coincide.
        let motif = client.atoms._MOTIF_WM_HINTS;
        client
            .conn
            .change_property32(PropMode::REPLACE, panel, motif, motif, &[2, 0, 0, 0, 0])
            .expect("disable decorations");
        client.conn.map_window(panel).unwrap();
        assert!(client.until(Duration::from_secs(3), |c| {
            c.conn
                .get_window_attributes(panel)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == xproto::MapState::VIEWABLE
        }));
        let frame = client.frame_window(panel);
        assert_eq!(first_frame_origin(&observer, frame), at);
        let (x, y, _, _) = client.frame(panel);
        assert_eq!((x, y), (i32::from(at.0), i32::from(at.1)));
        client.conn.destroy_window(panel).unwrap();
    }
    manager.stop();
}

#[test]
fn activation_uses_one_snapshot_of_the_focus_protocols() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let popup = client.map("popup", 320, 200);
    client.holds_focus(popup, "initial popup");
    client
        .conn
        .delete_property(popup, client.atoms.WM_PROTOCOLS)
        .unwrap();
    let owner = client.map("owner", 400, 300);
    client.holds_focus(owner, "owner");

    // Queue activation between the two notifications. Both properties are set when the
    // manager reads them, but it has only handled the first notification when it activates.
    client.conn.grab_server().unwrap();
    client.set_input_hint(popup, false);
    client.activate(popup);
    client
        .conn
        .change_property32(
            PropMode::REPLACE,
            popup,
            client.atoms.WM_PROTOCOLS,
            AtomEnum::ATOM,
            &[client.atoms.WM_TAKE_FOCUS],
        )
        .unwrap();
    client.conn.ungrab_server().unwrap();
    client.conn.flush().unwrap();

    client.focus_offer(popup);
    assert_eq!(client.input_focus(), owner);
    assert_eq!(client.active(), Some(owner));
    manager.stop();
}

#[test]
fn a_client_can_accept_a_focus_offer_after_changing_hints_or_in_another_window() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let popup = client.map("popup", 320, 200);
    client.holds_focus(popup, "initial popup");
    let sibling = client.map("sibling", 320, 200);
    client.holds_focus(sibling, "sibling");
    let owner = client.map("owner", 400, 300);
    client.holds_focus(owner, "owner");

    for target in [popup, sibling] {
        client.set_input_hint(popup, false);
        client.activate(popup);
        let time = client.focus_offer(popup);
        assert_eq!(client.input_focus(), owner);
        if target == popup {
            client.set_input_hint(popup, true);
        }
        client
            .conn
            .set_input_focus(InputFocus::PARENT, target, time)
            .unwrap();
        client.conn.flush().unwrap();
        client.holds_focus(target, "client's chosen window");
        client.activate(owner);
        client.holds_focus(owner, "owner reactivated");
    }
    manager.stop();
}

/// An accepted offer allows the popup to return focus to its previous owner exactly once.
#[test]
fn a_completed_focus_offer_only_allows_a_return_to_the_previous_window() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let other = client.map("other", 300, 200);
    client.holds_focus(other, "other window");
    let popup = client.map("popup", 320, 200);
    client.holds_focus(popup, "initial popup");
    let owner = client.map("owner", 400, 300);
    client.holds_focus(owner, "owner");
    client.set_input_hint(popup, false);
    client.activate(popup);
    let time = client.focus_offer(popup);

    let move_focus = |window| {
        client
            .conn
            .set_input_focus(InputFocus::PARENT, window, time)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(client.input_focus(), window);
    };
    move_focus(popup);
    client.holds_focus(popup, "accepted popup");
    move_focus(other);
    assert!(
        !client.until(Duration::from_millis(300), |c| c.active() != Some(popup)),
        "a third window was published on the completed offer"
    );
    move_focus(owner);
    client.holds_focus(owner, "owner after the popup returned focus");
    move_focus(popup);
    assert!(
        !client.until(Duration::from_millis(300), |c| c.active() != Some(owner)),
        "returning focus opened another handoff"
    );
    manager.stop();
}

/// A window mapped with an odd pixel height at scale two accepts pointer input below
/// its original size after it grows.
#[test]
fn the_frame_accepts_pointer_input_in_the_grown_client_area() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    client
        .conn
        .change_property8(
            PropMode::REPLACE,
            client.root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            b"Xft.dpi: 168\n",
        )
        .unwrap()
        .check()
        .unwrap();
    let manager = start_manager(&display, &client);
    let popup = client.map("popup", 490, 215);
    client.holds_focus(popup, "the popup");
    client
        .conn
        .configure_window(popup, &xproto::ConfigureWindowAux::new().height(492))
        .unwrap();
    assert!(client.until(Duration::from_secs(3), |c| {
        c.conn.get_geometry(popup).unwrap().reply().unwrap().height == 492
    }));
    client
        .conn
        .warp_pointer(x11rb::NONE, popup, 0, 0, 0, 0, 200, 320)
        .unwrap();
    let frame = client.conn.query_tree(popup).unwrap().reply().unwrap().parent;
    assert!(
        client.until(Duration::from_secs(2), |c| c
            .conn
            .query_pointer(c.root)
            .unwrap()
            .reply()
            .unwrap()
            .child
            == frame),
        "clicks in the grown area pass through the frame"
    );
    manager.stop();
}

/// The view says what of a window shows: its frame but for the round corners, and of its client
/// the part that it cut itself to, or all of it.
#[test]
fn the_view_says_what_shows_of_a_window() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let window = client.map("panel", 400, 300);
    client.holds_focus(window, "the panel");
    // The frame's corner, its title bar, and the client's top and bottom.
    let seen = || {
        let view = manager.remote().view().expect("the manager answers");
        let mut panels = view.windows.into_iter().filter(|w| w.info.title == "panel");
        let panel = panels.next().expect("the panel is in the view");
        let (rect, around) = (panel.rect, panel.rect.grown(panel.frame));
        let shape = panel.shape.unwrap_or_default();
        [
            (around.x, around.y),
            (rect.x + 200, rect.y - 5),
            (rect.x + 200, rect.y + 10),
            (rect.x + 200, rect.y + 200),
        ]
        .map(|(x, y)| shape.iter().any(|part| part.contains(x, y)))
    };
    let whole = [false, true, true, true];
    assert!(
        client.until(Duration::from_secs(3), |_| seen() == whole),
        "{:?}",
        seen()
    );
    let bar = xproto::Rectangle {
        x: 0,
        y: 0,
        width: 400,
        height: 30,
    };
    let (set, bounding) = (shape::SO::SET, shape::SK::BOUNDING);
    let order = xproto::ClipOrdering::UNSORTED;
    client
        .conn
        .shape_rectangles(set, bounding, order, window, 0, 0, &[bar])
        .unwrap()
        .check()
        .unwrap();
    let cut = [false, true, true, false];
    assert!(
        client.until(Duration::from_secs(3), |_| seen() == cut),
        "{:?}",
        seen()
    );
    client
        .conn
        .shape_mask(set, bounding, window, 0, 0, x11rb::NONE)
        .unwrap()
        .check()
        .unwrap();
    assert!(
        client.until(Duration::from_secs(3), |_| seen() == whole),
        "{:?}",
        seen()
    );
    manager.stop();
}

/// Whether this system has a cursor theme: without one no name gives a cursor.
fn has_cursor_theme(client: &Client) -> bool {
    let resources = x11rb::resource_manager::new_from_default(&client.conn).expect("resources");
    let handle = x11rb::cursor::Handle::new(&client.conn, 0, &resources).expect("cursors");
    let handle = handle.reply().expect("cursors");
    let arrow = handle.load_cursor(&client.conn, "left_ptr");
    arrow.is_ok_and(|cursor| cursor != x11rb::NONE)
}

/// Changing `Xcursor.size` in `RESOURCE_MANAGER` without crossing an `Xft.dpi` integer scale
/// boundary reloads the WM cursor cache, updates the root cursor immediately (preserving any
/// active resize cursor), and keeps the new cursor after crossing a window frame.
#[test]
fn root_cursor_reloads_on_resource_manager_change_without_a_scale_change() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    xfixes::query_version(&client.conn, 4, 0)
        .expect("xfixes")
        .reply()
        .expect("xfixes");
    let set_resources = |dpi: u32, cursor_size: u32| {
        client
            .conn
            .change_property8(
                PropMode::REPLACE,
                client.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                format!("Xft.dpi:\t{dpi}\nXcursor.size:\t{cursor_size}\n").as_bytes(),
            )
            .expect("resources");
        client.conn.flush().expect("flush");
    };
    let cursor_image = |c: &Client| {
        let reply = xfixes::get_cursor_image(&c.conn)
            .expect("get_cursor_image")
            .reply()
            .expect("get_cursor_image");
        (reply.cursor_serial, reply.width, reply.height)
    };
    let warp = |x: i16, y: i16| {
        client
            .conn
            .warp_pointer(x11rb::NONE, client.root, 0, 0, 0, 0, x, y)
            .expect("warp");
        client.conn.flush().expect("flush");
    };

    // 120 DPI stays at scale 1, matching a 125 DPI desktop without a scale change.
    set_resources(120, 24);
    if !has_cursor_theme(&client) {
        eprintln!("skipped: no cursor theme here");
        return;
    }
    let manager = start_manager(&display, &client);
    warp(10, 10);
    let window = client.map_unflushed("cursor-test", Some((100, 100)), 300, 200);
    client.conn.flush().expect("flush");
    client.holds_focus(window, "cursor test window");

    let (serial_24, width_24, _) = cursor_image(&client);
    assert_ne!(serial_24, 0, "manager installed an initial root cursor");

    // Change Xcursor.size without crossing a scale boundary.
    set_resources(120, 48);
    assert!(
        client.until(Duration::from_secs(3), |c| cursor_image(c).0 != serial_24),
        "root cursor did not reload when Xcursor.size changed at the same scale"
    );
    let (serial_48, width_48, height_48) = cursor_image(&client);
    if std::env::var_os("XCURSOR_SIZE").is_none() && width_24 == 24 {
        assert_eq!((width_48, height_48), (48, 48));
    }

    // Hover the right frame edge so the engine switches to an edge resize cursor.
    let (fx, fy, fw, fh) = client.frame(window);
    let edge_x = (fx + fw - 1) as i16;
    let edge_y = (fy + fh / 2) as i16;
    warp(edge_x, edge_y);
    assert!(
        client.until(Duration::from_secs(3), |c| cursor_image(c).0 != serial_48),
        "frame border did not switch to a resize cursor"
    );
    let (resize_serial_48, _, _) = cursor_image(&client);

    // Reloading resources mid-resize updates the resize cursor instead of resetting to default.
    set_resources(120, 32);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            cursor_image(c).0 != resize_serial_48
        }),
        "resize cursor did not reload on RESOURCE_MANAGER update"
    );
    let (resize_serial_32, _, _) = cursor_image(&client);

    // Moving back onto the root window switches from the resize cursor to the newly loaded
    // default cursor (not the stale startup cursor).
    warp(10, 10);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let s = cursor_image(c).0;
            s != resize_serial_32 && s != serial_24 && s != serial_48
        }),
        "leaving the frame did not apply the reloaded default cursor"
    );
    manager.stop();
}

/// Wait until `window` receives a button press (`pressed = true`) or release for `button`,
/// answering any `WM_TAKE_FOCUS` offers that arrive while waiting.
fn wait_button_event(client: &Client, window: Window, button: u8, pressed: bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        while let Some(event) = client.conn.poll_for_event().expect("events") {
            match event {
                Event::ButtonPress(e) if pressed && e.event == window && e.detail == button => return,
                Event::ButtonRelease(e) if !pressed && e.event == window && e.detail == button => return,
                Event::ClientMessage(message) => {
                    let data = message.data.as_data32();
                    if message.type_ == client.atoms.WM_PROTOCOLS && data[0] == client.atoms.WM_TAKE_FOCUS {
                        let _ = client
                            .conn
                            .set_input_focus(InputFocus::PARENT, message.window, data[1]);
                        let _ = client.conn.flush();
                    }
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let kind = if pressed { "ButtonPress" } else { "ButtonRelease" };
    panic!("no {kind}({button}) delivered to {window:#x}");
}

/// Move the pointer to `(x, y)` and press button 1 via XTEST without releasing it.
fn fake_press(client: &Client, x: i32, y: i32) {
    for (kind, detail) in [(xproto::MOTION_NOTIFY_EVENT, 0), (xproto::BUTTON_PRESS_EVENT, 1)] {
        client
            .conn
            .xtest_fake_input(
                kind,
                detail,
                x11rb::CURRENT_TIME,
                client.root,
                x as i16,
                y as i16,
                0,
            )
            .expect("fake press");
        // The press of a hand comes later than the last move, and not every one is the manager's.
        client.conn.flush().expect("flush");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Send `_NET_WM_MOVERESIZE` (move with button 1) for `window` at root coordinates `(x, y)`.
fn send_moveresize_move(client: &Client, window: Window, x: i32, y: i32) {
    let msg = ClientMessageEvent::new(
        32,
        window,
        client.atoms._NET_WM_MOVERESIZE,
        [x as u32, y as u32, 8, 1, 1],
    );
    client
        .conn
        .send_event(
            false,
            client.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            msg,
        )
        .expect("_NET_WM_MOVERESIZE");
    client.conn.flush().expect("flush");
}

/// Verify via `observer` that no active pointer grab remains stuck on the root window.
fn assert_no_stuck_pointer_grab(client: &Client, observer: &RustConnection) {
    assert!(
        client.until(Duration::from_secs(3), |_| {
            let reply = observer
                .grab_pointer(
                    false,
                    client.root,
                    EventMask::NO_EVENT,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .expect("grab_pointer")
                .reply()
                .expect("grab_pointer");
            if reply.status == xproto::GrabStatus::SUCCESS {
                let _ = observer.ungrab_pointer(x11rb::CURRENT_TIME);
                let _ = observer.flush();
                true
            } else {
                false
            }
        }),
        "pointer remained grabbed after first ButtonRelease"
    );
}

/// Drag `window` via XTEST from `start`, send a single `ButtonRelease(1)`, and assert the grab
/// ends immediately and later pointer motion no longer moves `window`.
fn assert_moveresize_drag_releases(
    client: &Client,
    observer: &RustConnection,
    window: Window,
    start: (i32, i32),
) {
    let before = client.frame(window);
    let step = Cell::new(0i32);
    assert!(
        client.until(Duration::from_secs(3), |c| {
            let next = step.get() + 1;
            step.set(next);
            let _ = c.conn.xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                x11rb::CURRENT_TIME,
                c.root,
                (start.0 + 40 + next) as i16,
                (start.1 + 30 + next) as i16,
                0,
            );
            let _ = c.conn.flush();
            let now = c.frame(window);
            now.0 > before.0 && now.1 > before.1
        }),
        "window did not move during _NET_WM_MOVERESIZE drag: before={before:?}, now={:?}",
        client.frame(window)
    );

    let rx = (start.0 + 40 + step.get()) as i16;
    let ry = (start.1 + 30 + step.get()) as i16;
    client
        .conn
        .xtest_fake_input(
            xproto::BUTTON_RELEASE_EVENT,
            1,
            x11rb::CURRENT_TIME,
            client.root,
            rx,
            ry,
            0,
        )
        .expect("fake release");
    client.conn.flush().expect("flush");
    assert_no_stuck_pointer_grab(client, observer);
    // Capture the settled geometry after the grab ends so any queued pre-release drag motion
    // has already been applied before testing post-release pointer movement.
    let settled = client.frame(window);

    client
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            client.root,
            rx + 80,
            ry + 60,
            0,
        )
        .expect("post-release motion");
    client.conn.flush().expect("flush");
    assert!(
        !client.until(Duration::from_millis(300), |c| c.frame(window) != settled),
        "window kept moving after first ButtonRelease: settled={settled:?}, after={:?}",
        client.frame(window)
    );
}

/// Dragging a CSD window that selects `ButtonPress` via `_NET_WM_MOVERESIZE` must end the
/// manager's pointer grab on the first `ButtonRelease` rather than swallowing it as a climbed
/// replayed release.
#[test]
fn csd_moveresize_releases_on_first_button_release() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let (observer, _) = x11rb::connect(Some(&display)).expect("connect observer");
    let manager = start_manager(&display, &client);

    let window = client.create_toplevel("csd-window", Some((100, 100)), 320, 200);
    let motif = client.atoms._MOTIF_WM_HINTS;
    client
        .conn
        .change_property32(PropMode::REPLACE, window, motif, motif, &[2, 0, 0, 0, 0])
        .expect("disable decorations");
    client
        .conn
        .change_window_attributes(
            window,
            &xproto::ChangeWindowAttributesAux::new().event_mask(
                EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE,
            ),
        )
        .expect("select button events");
    client.conn.map_window(window).expect("map");
    client.conn.flush().expect("flush");
    client.holds_focus(window, "CSD window");

    let initial = client.frame(window);
    let (px, py) = (initial.0 + 80, initial.1 + 20);
    fake_press(&client, px, py);

    wait_button_event(&client, window, 1, true);
    client
        .conn
        .ungrab_pointer(x11rb::CURRENT_TIME)
        .expect("ungrab_pointer");
    send_moveresize_move(&client, window, px, py);
    assert_moveresize_drag_releases(&client, &observer, window, (px, py));

    manager.stop();
}

/// A prior normal click on a `ButtonPress`-selecting client must not leave stale replay state
/// that swallows a later WM grab's `ButtonRelease` (e.g., when a press happens on an
/// override-redirect popup before `_NET_WM_MOVERESIZE`).
#[test]
fn prior_client_click_does_not_swallow_subsequent_moveresize_release() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let (observer, _) = x11rb::connect(Some(&display)).expect("connect observer");
    let manager = start_manager(&display, &client);

    let window = client.create_toplevel("client", Some((100, 100)), 300, 200);
    client
        .conn
        .change_window_attributes(
            window,
            &xproto::ChangeWindowAttributesAux::new().event_mask(
                EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE,
            ),
        )
        .expect("select button events");
    client.conn.map_window(window).expect("map");
    client.conn.flush().expect("flush");
    client.holds_focus(window, "client");

    // Normal click+release inside the client arms replay state for button 1.
    let (fx, fy, _, _) = client.frame(window);
    client.click(fx + 100, fy + 100);
    wait_button_event(&client, window, 1, true);
    wait_button_event(&client, window, 1, false);

    // Press on an override-redirect window (bypassing the WM's passive client grab), then start
    // `_NET_WM_MOVERESIZE` on `window`.
    let popup = client.conn.generate_id().expect("id");
    client
        .conn
        .create_window(
            0,
            popup,
            client.root,
            520,
            120,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0x00ff_ffff)
                .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
        )
        .expect("create popup");
    client.conn.map_window(popup).expect("map popup");
    client.conn.flush().expect("flush");

    fake_press(&client, 550, 150);
    wait_button_event(&client, popup, 1, true);
    client
        .conn
        .ungrab_pointer(x11rb::CURRENT_TIME)
        .expect("ungrab popup");
    send_moveresize_move(&client, window, 550, 150);
    assert_moveresize_drag_releases(&client, &observer, window, (550, 150));

    manager.stop();
}

fn move_pointer(client: &Client, x: i32, y: i32) {
    client
        .conn
        .xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            client.root,
            x as i16,
            y as i16,
            0,
        )
        .expect("fake motion");
    client.conn.flush().expect("flush");
}

fn keycode_for(client: &Client, keysym: u32) -> u8 {
    let setup = client.conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode - min + 1;
    let mapping = client
        .conn
        .get_keyboard_mapping(min, count)
        .expect("keyboard mapping")
        .reply()
        .expect("keyboard mapping");
    let per = usize::from(mapping.keysyms_per_keycode);
    for (idx, chunk) in mapping.keysyms.chunks(per).enumerate() {
        if chunk.first().copied() == Some(keysym) {
            return min + idx as u8;
        }
    }
    panic!("keysym {keysym:#x} missing from keymap");
}

/// The viewable windows on the root that no manager places.
fn overlays(client: &Client) -> usize {
    let tree = client
        .conn
        .query_tree(client.root)
        .expect("tree")
        .reply()
        .expect("tree");
    let shown = |w: &Window| {
        let asked = client
            .conn
            .get_window_attributes(*w)
            .ok()
            .and_then(|c| c.reply().ok());
        asked.is_some_and(|a| a.override_redirect && a.map_state == xproto::MapState::VIEWABLE)
    };
    tree.children.iter().filter(|w| shown(w)).count()
}

fn send_alt_tab(client: &Client) {
    let before = overlays(client);
    const XK_TAB: u32 = 0xff09;
    const XK_RETURN: u32 = 0xff0d;
    const XK_ALT_L: u32 = 0xffe9;
    let alt = keycode_for(client, XK_ALT_L);
    let tab = keycode_for(client, XK_TAB);
    let ret = keycode_for(client, XK_RETURN);
    client
        .conn
        .xtest_fake_input(
            xproto::KEY_PRESS_EVENT,
            alt,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("alt press");
    client.conn.flush().expect("flush");
    assert!(
        client.until(Duration::from_secs(2), |c| {
            c.conn
                .query_pointer(c.root)
                .expect("query pointer")
                .reply()
                .expect("query pointer")
                .mask
                .contains(xproto::KeyButMask::MOD1)
        }),
        "Alt_L did not set Mod1"
    );
    client
        .conn
        .xtest_fake_input(
            xproto::KEY_PRESS_EVENT,
            tab,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("tab press");
    client.conn.flush().expect("flush");

    // The switcher's own window is the last thing of the manager's to be mapped.
    assert!(
        client.until(Duration::from_secs(2), |c| overlays(c) > before),
        "Alt-Tab shows no switcher"
    );

    client
        .conn
        .xtest_fake_input(
            xproto::KEY_RELEASE_EVENT,
            tab,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("tab release");
    client
        .conn
        .xtest_fake_input(
            xproto::KEY_PRESS_EVENT,
            ret,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("return press");
    client
        .conn
        .xtest_fake_input(
            xproto::KEY_RELEASE_EVENT,
            ret,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("return release");
    client
        .conn
        .xtest_fake_input(
            xproto::KEY_RELEASE_EVENT,
            alt,
            x11rb::CURRENT_TIME,
            client.root,
            0,
            0,
            0,
        )
        .expect("alt release");
    client.conn.flush().expect("flush");
}

fn stacked_above(client: &Client, upper: Window, lower: Window) -> bool {
    let upper_frame = client.frame_window(upper);
    let lower_frame = client.frame_window(lower);
    let tree = client
        .conn
        .query_tree(client.root)
        .expect("query_tree")
        .reply()
        .expect("query_tree");
    let upper_pos = tree.children.iter().position(|w| *w == upper_frame);
    let lower_pos = tree.children.iter().position(|w| *w == lower_frame);
    matches!((upper_pos, lower_pos), (Some(u), Some(l)) if u > l)
}

#[test]
fn follow_mouse_focuses_on_enter_without_raising_when_raise_on_focus_is_false() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let config = selkies_wm::config::Config {
        follow_mouse: true,
        raise_on_focus: false,
        ..selkies_wm::config::Config::default()
    };
    let manager = start_manager_with_config(&display, &client, config);

    let first = client.map_unflushed("first", Some((40, 40)), 600, 400);
    client.conn.flush().expect("flush");
    client.holds_focus(first, "first window");

    let second = client.map_unflushed("second", Some((220, 120)), 400, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(second, "second window");
    assert!(client.until(Duration::from_secs(2), |c| stacked_above(c, second, first)));

    // Move onto an uncovered region of `first` without clicking.
    let spot = client.uncovered(first, second);
    move_pointer(&client, spot.0, spot.1);
    client.holds_focus(first, "first window after hover");
    assert!(
        stacked_above(&client, second, first),
        "hover-focus must not raise `first` above `second` when raise_on_focus is false"
    );

    manager.stop();
}

#[test]
fn follow_mouse_ignores_ungrab_and_stationary_motion_after_alt_tab() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let config = selkies_wm::config::Config {
        follow_mouse: true,
        raise_on_focus: false,
        ..selkies_wm::config::Config::default()
    };
    let manager = start_manager_with_config(&display, &client, config);

    let first = client.map_unflushed("first", Some((40, 40)), 360, 300);
    let second = client.map_unflushed("second", Some((460, 40)), 360, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(second, "second window");

    let (fx, fy, _, _) = client.frame(first);
    move_pointer(&client, fx + 120, fy + 120);
    client.holds_focus(first, "first window hovered");

    // Alt-Tab switches to `second` and ungrabs the pointer over stationary `first`.
    send_alt_tab(&client);
    client.holds_focus(second, "second window after Alt-Tab");

    // EnterNotify(UNGRAB) and moving slightly inside `first` must not yank focus back.
    move_pointer(&client, fx + 125, fy + 125);
    assert!(
        !client.until(Duration::from_millis(300), |c| c.active() != Some(second)
            || c.input_focus() != second),
        "stationary pointer over `first` stole focus back from `second`"
    );

    // Moving onto root and back onto `first` triggers an edge transition to `first`.
    move_pointer(&client, 430, 500);
    assert_eq!(client.active(), Some(second));
    move_pointer(&client, fx + 120, fy + 120);
    client.holds_focus(first, "first window re-entered from root");

    manager.stop();
}

#[test]
fn follow_mouse_globally_active_take_focus_preserves_stack_order() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let config = selkies_wm::config::Config {
        follow_mouse: true,
        raise_on_focus: false,
        ..selkies_wm::config::Config::default()
    };
    let manager = start_manager_with_config(&display, &client, config);

    let bottom = client.create_toplevel("bottom", Some((40, 40)), 600, 400);
    client.set_input_hint(bottom, false);
    client.conn.map_window(bottom).expect("map bottom");
    client.conn.flush().expect("flush");
    client.holds_focus(bottom, "bottom globally-active window");

    let top = client.map_unflushed("top", Some((220, 120)), 400, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(top, "top window");
    assert!(stacked_above(&client, top, bottom));

    let spot = client.uncovered(bottom, top);
    move_pointer(&client, spot.0, spot.1);
    client.holds_focus(bottom, "bottom window after hover WM_TAKE_FOCUS");
    assert!(
        stacked_above(&client, top, bottom),
        "WM_TAKE_FOCUS confirmation after hover must not raise `bottom` above `top`"
    );

    manager.stop();
}

/// A pointer that comes out of a drag is where the button was let go, for what opens at the
/// pointer, whether the focus follows the mouse or not.
#[test]
fn a_menu_opened_by_a_key_after_a_drag_is_at_the_pointer() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let first = client.map_unflushed("first", Some((40, 40)), 360, 300);
    let second = client.map_unflushed("second", Some((460, 40)), 360, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(second, "second window");
    for window in [first, second] {
        let events = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let aux = xproto::ChangeWindowAttributesAux::new().event_mask(events);
        client
            .conn
            .change_window_attributes(window, &aux)
            .expect("events");
    }
    let key = |kind, keysym| {
        let code = keycode_for(&client, keysym);
        client
            .conn
            .xtest_fake_input(kind, code, x11rb::CURRENT_TIME, client.root, 0, 0, 0)
            .expect("key");
        client.conn.flush().expect("flush");
    };
    let button = |kind| {
        client
            .conn
            .xtest_fake_input(kind, 1, x11rb::CURRENT_TIME, client.root, 0, 0, 0)
            .expect("button");
        client.conn.flush().expect("flush");
        thread::sleep(Duration::from_millis(60));
    };
    move_pointer(&client, 150, 200);
    button(xproto::BUTTON_PRESS_EVENT);
    for x in [200, 300, 500, 600] {
        move_pointer(&client, x, 210);
    }
    button(xproto::BUTTON_RELEASE_EVENT);
    key(xproto::KEY_PRESS_EVENT, 0xffe9);
    key(xproto::KEY_PRESS_EVENT, 0x20);
    key(xproto::KEY_RELEASE_EVENT, 0x20);
    key(xproto::KEY_RELEASE_EVENT, 0xffe9);
    let menu = || {
        manager
            .remote()
            .view()?
            .menus
            .first()
            .map(|m| (m.rect.x, m.rect.y))
    };
    client.until(Duration::from_secs(2), |_| menu().is_some());
    let (x, y) = menu().expect("the window menu");
    assert!((590..620).contains(&x) && (200..225).contains(&y), "at {x},{y}");
    manager.stop();
}

/// The switch of windows ends as the key that holds it is let go.
#[test]
fn alt_tab_ends_as_alt_is_let_go() {
    let (_server, display) = xvfb();
    let client = Client::connect(&display);
    let manager = start_manager(&display, &client);
    let first = client.map_unflushed("first", Some((40, 40)), 360, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(first, "first window");
    let second = client.map_unflushed("second", Some((460, 40)), 360, 300);
    client.conn.flush().expect("flush");
    client.holds_focus(second, "second window");
    let before = overlays(&client);
    let key = |kind, keysym| {
        let code = keycode_for(&client, keysym);
        client
            .conn
            .xtest_fake_input(kind, code, x11rb::CURRENT_TIME, client.root, 0, 0, 0)
            .expect("key");
        client.conn.flush().expect("flush");
    };
    key(xproto::KEY_PRESS_EVENT, 0xffe9);
    key(xproto::KEY_PRESS_EVENT, 0xff09);
    assert!(client.until(Duration::from_secs(2), |c| overlays(c) > before));
    key(xproto::KEY_RELEASE_EVENT, 0xff09);
    key(xproto::KEY_RELEASE_EVENT, 0xffe9);
    client.holds_focus(first, "the window switched to");
    assert!(client.until(Duration::from_secs(2), |c| overlays(c) == before));
    manager.stop();
}
