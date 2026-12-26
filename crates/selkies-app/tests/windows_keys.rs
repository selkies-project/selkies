/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the session is told of keys that Windows itself presses in a window of the program, under
//! the layouts of several languages. It needs a desktop, and the window has to get the focus.

#![cfg(windows)]

use std::time::{Duration, Instant};

use selkies_app::desktop::modifier_mask_from_winit;
use selkies_app::keys::{Does, Keys};
use selkies_client_core::input::{GrabController, GrabShortcut};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KLF_ACTIVATE, LoadKeyboardLayoutW, SendInput,
};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::platform::windows::EventLoopBuilderExtWindows as _;
use winit::window::{Window, WindowId};

/// The time from one change of a key to the next, and around a row.
const STEP: Duration = Duration::from_millis(60);
const REST: Duration = Duration::from_millis(400);
/// How long the window may take to get the focus.
const FOCUS: Duration = Duration::from_secs(20);

const US: &str = "00000409";
const GERMAN: &str = "00000407";
const FRENCH: &str = "0000040c";
const RUSSIAN: &str = "00000419";

/// The scan codes of the places used here.
const PLACES: [(&str, u16); 17] = [
    ("Shift", 0x2a),
    ("Ctrl", 0x1d),
    ("Alt", 0x38),
    ("AltGr", 0xe038),
    ("Caps", 0x3a),
    ("3", 0x04),
    ("4", 0x05),
    ("7", 0x08),
    ("9", 0x0a),
    ("A", 0x1e),
    ("C", 0x2e),
    ("E", 0x12),
    ("G", 0x22),
    ("Q", 0x10),
    ("T", 0x14),
    ("Y", 0x15),
    ("Backquote", 0x29),
];

/// Under a layout, the places that go down (`+`) and up (`-`), and the keysyms the session is told.
const ROWS: [(&str, &str, &str); 17] = [
    (US, "+G -G", "+67 -67"),
    (US, "+Shift +9 -Shift -9", "+ffe1 +28 -ffe1 -28"),
    (US, "+4 -4 +3 -3", "+34 -34 +33 -33"),
    (US, "+Caps -Caps +A -A +Caps -Caps +A -A", "+41 -41 +61 -61"),
    (US, "+Ctrl +C -C -Ctrl", "+ffe3 +63 -63 -ffe3"),
    (
        US,
        "+Ctrl +Alt +T -T -Alt -Ctrl",
        "+ffe3 +ffe9 +74 -74 -ffe9 -ffe3",
    ),
    (US, "+AltGr -AltGr", "+ffea -ffea"),
    (GERMAN, "+Y -Y", "+7a -7a"),
    (GERMAN, "+AltGr -AltGr", "+fe03 -fe03"),
    (GERMAN, "+AltGr +Q -Q -AltGr", "+fe03 +40 -40 -fe03"),
    (GERMAN, "+AltGr +E -E -AltGr", "+fe03 +20ac -20ac -fe03"),
    (GERMAN, "+AltGr +7 -7 -AltGr", "+fe03 +7b -7b -fe03"),
    (GERMAN, "+Backquote -Backquote +A -A", "+e2 -e2"),
    (GERMAN, "+Ctrl +Y -Y -Ctrl", "+ffe3 +7a -7a -ffe3"),
    (FRENCH, "+AltGr +3 -3 -AltGr", "+fe03 +23 -23 -fe03"),
    (RUSSIAN, "+G -G", "+100043f -100043f"),
    (RUSSIAN, "+Ctrl +C -C -Ctrl", "+ffe3 +63 -63 -ffe3"),
];

/// Has the system press a key, or let go of it.
fn change(key: &str) {
    let (sign, name) = key.split_at(1);
    let place = PLACES.iter().find(|(place, _)| *place == name);
    let code = place.expect("a place that is listed").1;
    let mut flags = KEYEVENTF_SCANCODE;
    if sign == "-" {
        flags |= KEYEVENTF_KEYUP;
    }
    if code > 0xff {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let ki = KEYBDINPUT {
        wVk: 0,
        wScan: code & 0xff,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    };
    let size = i32::try_from(size_of::<INPUT>()).expect("a small structure");
    // SAFETY: it is one input, of this size.
    let sent = unsafe { SendInput(1, &raw const input, size) };
    assert_eq!(sent, 1, "Windows takes no keys from a program here");
}

/// Gives the windows of this thread a layout.
fn lay_out(layout: &str) {
    let name: Vec<u16> = layout.encode_utf16().chain([0]).collect();
    // SAFETY: the name ends with a zero, and outlives the call.
    let given = unsafe { LoadKeyboardLayoutW(name.as_ptr(), KLF_ACTIVATE) };
    assert!(!given.is_null(), "there is no layout {layout}");
}

/// `kd,65507` as `+ffe3`, and anything else as it is.
fn short(verb: &str) -> String {
    let (sign, keysym) = match verb.split_once(',') {
        Some(("kd", keysym)) => ('+', keysym),
        Some(("ku", keysym)) => ('-', keysym),
        _ => return verb.to_owned(),
    };
    keysym
        .parse::<u32>()
        .map_or_else(|_| verb.to_owned(), |keysym| format!("{sign}{keysym:x}"))
}

struct Typist {
    window: Option<Window>,
    focused: bool,
    modifiers: ModifiersState,
    keys: Keys,
    grab: GrabController,
    /// The rows that are still to come, the last first.
    rows: Vec<(&'static str, &'static str, &'static str)>,
    /// The row that is being typed, and its keys that are still to come, the last first.
    typing: Option<(&'static str, Vec<&'static str>)>,
    told: Vec<String>,
    began: Instant,
    next: Instant,
    wrong: Vec<String>,
}

impl Typist {
    /// Goes on by one key, or to the next row; whether there was one.
    fn go_on(&mut self, now: Instant) -> bool {
        self.next = now + REST;
        let Some((_, left)) = &mut self.typing else {
            let Some((layout, keys, _)) = self.rows.last() else {
                return false;
            };
            lay_out(layout);
            self.typing = Some((keys, keys.split(' ').rev().collect()));
            return true;
        };
        if let Some(key) = left.pop() {
            change(key);
            if !left.is_empty() {
                self.next = now + STEP;
            }
            return true;
        }
        self.typing = None;
        self.keys.clear();
        let told: Vec<String> = self.told.drain(..).map(|verb| short(&verb)).collect();
        let told = told.join(" ");
        if let Some((layout, keys, wanted)) = self.rows.pop() {
            println!("{layout} [{keys}] -> [{told}]");
            if told != wanted {
                let wrong = format!("{layout} [{keys}] came as [{told}], not [{wanted}]");
                self.wrong.push(wrong);
            }
        }
        true
    }
}

impl ApplicationHandler for Typist {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window = Window::default_attributes().with_title("keys");
        let window = event_loop.create_window(window).expect("a window");
        window.focus_window();
        self.window = Some(window);
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.next = Instant::now() + REST;
            }
            WindowEvent::ModifiersChanged(held) => self.modifiers = held.state(),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if self.typing.is_some() => {
                let held =
                    modifier_mask_from_winit(self.modifiers, event.physical_key, event.state);
                match self.keys.change(&event, held, &mut self.grab) {
                    Does::Say(verbs) => self.told.extend(verbs),
                    other => self.told.push(format!("{other:?}")),
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        event_loop.set_control_flow(ControlFlow::WaitUntil(now + Duration::from_millis(10)));
        if !self.focused {
            let waited = now.duration_since(self.began);
            assert!(waited < FOCUS, "the window does not get the focus");
        } else if now >= self.next && !self.go_on(now) {
            event_loop.exit();
        }
    }
}

#[test]
fn the_session_is_told_what_windows_types() {
    let mut builder = EventLoop::builder();
    let event_loop = builder.with_any_thread(true).build();
    let now = Instant::now();
    let mut typist = Typist {
        window: None,
        focused: false,
        modifiers: ModifiersState::empty(),
        keys: Keys::default(),
        grab: GrabController::new(GrabShortcut::default(), false),
        rows: ROWS.into_iter().rev().collect(),
        typing: None,
        told: Vec::new(),
        began: now,
        next: now,
        wrong: Vec::new(),
    };
    let ran = event_loop.expect("an event loop").run_app(&mut typist);
    ran.expect("a run to its end");
    assert!(typist.wrong.is_empty(), "{}", typist.wrong.join("\n"));
}
