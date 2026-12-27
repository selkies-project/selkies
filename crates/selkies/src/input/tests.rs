/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The handler end to end: wire messages through the real dispatcher and injectors, over a
//! recording seat and a fake core keymap, and against a real X server where a check needs one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pixelflux::Error;

use super::command::{AppSession, live_x_displays};
use super::dispatch::{FINGER_SCROLL_MAX_PX, POINTER_ECHO_MIN, POINTER_ECHO_POLL, PointerReader};
use super::handler::{InputConfig, KeyItem, detect_app_compositor_in, xdotool_type_args};
use super::pointer::Rect;
use super::wayland_keymap::testing::{FakeSeat, keymap_text};
use super::x11_keyboard::testing::{FakeKernelPen, FakeLink};
use super::x11_link::{LinkEvent, XLink};
use super::x11_worker::XWorker;
use super::*;
use crate::clipboard::{Pasted, Session};
use crate::core::Role;
use crate::session_screens::testing::{
    Owned, PrivateLabwc, Scratch, isolated, private_x_server, run_isolated,
};
use crate::session_screens::{AppCompositor, SessionScreens};

const A: Option<ConnId> = Some(1);
const B: Option<ConnId> = Some(2);
const SHIFT_L: u32 = 0xFFE1;
const CONTROL_L: u32 = 0xFFE3;
const ALTGR: u32 = 0xFE03;

/// The transport: records what the handler told it.
#[derive(Default)]
struct Rec {
    sent: Mutex<Vec<(Option<ConnId>, String)>>,
    answers: Mutex<Vec<(ConnId, String)>>,
    echoes: Mutex<Vec<(ConnId, String)>>,
    calls: Mutex<Vec<String>>,
    layouts: Mutex<Layouts>,
    sender: Mutex<Sender>,
    native_scale: Mutex<Option<(f64, f64)>>,
    /// Whether the frames of this transport carry masks.
    masks: std::sync::atomic::AtomicBool,
}

impl Rec {
    fn echoes_to(&self, conn: Option<ConnId>) -> Vec<String> {
        let conn = conn.unwrap();
        self.echoes
            .lock()
            .unwrap()
            .iter()
            .filter(|(c, _)| *c == conn)
            .map(|(_, a)| a.clone())
            .collect()
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn call(&self, text: String) {
        self.calls.lock().unwrap().push(text);
    }
}

#[async_trait]
impl InputHost for Rec {
    fn sender(&self, _conn: Option<ConnId>) -> Sender {
        self.sender.lock().unwrap().clone()
    }
    fn send_system_action(&self, conn: Option<ConnId>, action: &str) {
        self.sent.lock().unwrap().push((conn, action.to_string()));
    }
    fn answer(&self, conn: ConnId, action: &str) {
        self.answers
            .lock()
            .unwrap()
            .push((conn, action.to_string()));
    }
    fn send_cursor(&self, _cursor: &CursorMessage) {}
    fn set_chop(&self, _conn: Option<ConnId>, display_id: &str, on: bool) -> bool {
        let carries = self.masks.load(std::sync::atomic::Ordering::Relaxed);
        if carries {
            self.call(format!("masks {on} {display_id}"));
        }
        carries
    }
    fn display_layouts(&self) -> Layouts {
        self.layouts.lock().unwrap().clone()
    }
    fn video_to_native_scale(&self, _display_id: &str) -> Option<(f64, f64)> {
        *self.native_scale.lock().unwrap()
    }
    async fn resize(&self, resolution: &str, display_id: &DisplayId) {
        self.call(format!("resize {resolution} {display_id}"));
    }
    async fn scaling_ratio(&self, scale: f64, display_id: &DisplayId) {
        self.call(format!("scale {scale} {display_id}"));
    }
    async fn update_settings(&self, settings: serde_json::Value, display_id: &DisplayId) {
        self.call(format!("settings {settings} {display_id}"));
    }
    async fn video_bitrate(&self, kbps: i64, display_id: &DisplayId) {
        self.call(format!("vb {kbps} {display_id}"));
    }
    async fn audio_bitrate(&self, kbps: i64) {
        self.call(format!("ab {kbps}"));
    }
    async fn set_fps(&self, fps: f64, display_id: &DisplayId) {
        self.call(format!("fps {fps} {display_id}"));
    }
    async fn request_keyframe(&self, display_id: &DisplayId) {
        self.call(format!("keyframe {display_id}"));
    }
    async fn pointer_visible(&self, _conn: Option<ConnId>, visible: bool) {
        self.call(format!("visible {visible}"));
    }
    async fn connect_machine_again(&self) {
        self.call("connect".into());
    }
    async fn rate_control_mode(&self, mode: &str, display_id: &DisplayId) {
        self.call(format!("rc {mode} {display_id}"));
    }
    async fn crf(&self, value: i64, display_id: &DisplayId) {
        self.call(format!("crf {value} {display_id}"));
    }
    fn client_fps(&self, fps: i64) {
        self.call(format!("client_fps {fps}"));
    }
    fn client_latency(&self, ms: i64) {
        self.call(format!("client_latency {ms}"));
    }
    async fn client_webrtc_stats(&self, kind: &str, csv: &str) {
        self.call(format!("{kind} {csv}"));
    }
    fn ping_response(&self, _latency_ms: f64) {
        self.call("pong".into());
    }
    async fn set_client_stream_box(
        &self,
        display_id: &DisplayId,
        ox: f64,
        oy: f64,
        sx: f64,
        sy: f64,
    ) {
        self.call(format!("box {display_id} {ox} {oy} {sx} {sy}"));
    }
    fn app_compositor_adopted(&self, display: &str) {
        self.call(format!("adopted {display}"));
    }
    async fn input_capabilities_changed(&self) {
        self.call("input capabilities".into());
    }
    fn session_screens_changed(&self) {
        self.call("screens".into());
    }
}

impl PointerSink for Rec {
    fn pointer_echo(&self, conn: ConnId, action: &str) {
        self.echoes.lock().unwrap().push((conn, action.to_string()));
    }
}

/// The gamepads: records the messages handed over.
#[derive(Default)]
struct Pads(Mutex<Vec<String>>);

impl GamepadSink for Pads {
    fn handle(&self, _conn: ConnId, msg: &str) {
        self.0.lock().unwrap().push(msg.to_string());
    }
    fn release_conn(&self, _conn: ConnId) {}
    fn release_slots(&self, _conn: ConnId, _slots: &[u8]) {}
}

fn layouts(entries: &[(&str, i32, i32, i32, i32)]) -> Layouts {
    entries
        .iter()
        .map(|(id, x, y, w, h)| {
            (
                id.to_string(),
                Rect {
                    x: *x,
                    y: *y,
                    w: *w,
                    h: *h,
                },
            )
        })
        .collect()
}

fn dispatcher(cfg: InputConfig, seat: Option<Arc<dyn WaylandSeat>>) -> (Arc<Dispatcher>, Arc<Rec>) {
    let rec = Arc::new(Rec::default());
    *rec.sender.lock().unwrap() = Sender {
        role: Some(Role::Controller),
        input_authorized: true,
        ..Default::default()
    };
    let h = Dispatcher::new(
        cfg,
        rec.clone(),
        Arc::new(NullSink),
        rec.clone(),
        seat,
        None,
        Arc::new(crate::session_screens::AppsRunner::default()),
    );
    (h, rec)
}

/// An X11 handler over a fake core keymap.
fn x11(link: Arc<FakeLink>) -> (Arc<Dispatcher>, Arc<Rec>) {
    let (h, rec) = dispatcher(InputConfig::default(), None);
    h.install_x(XWorker::spawn(link as Arc<dyn XLink>).expect("the X thread starts"));
    (h, rec)
}

/// A Wayland handler whose apps run on the capture compositor, or on a nested one.
fn wayland(seat: Arc<dyn WaylandSeat>, separate: bool) -> (Arc<Dispatcher>, Arc<Rec>) {
    let cfg = InputConfig {
        is_wayland: true,
        ..Default::default()
    };
    let (h, rec) = dispatcher(cfg, Some(seat));
    set_topology(&h, separate);
    (h, rec)
}

/// Report the app compositor as resolved, nested or not, with no socket to find.
fn set_topology(h: &Dispatcher, separate: bool) {
    let mut st = h.state.lock();
    st.app_wl_cached = Some(
        if separate {
            "wayland-nested"
        } else {
            "wayland-capture"
        }
        .to_string(),
    );
    st.app_wl_is_separate = separate;
}

/// Deliver wire messages as the transport does, then let everything queued land.
async fn send(h: &Arc<Dispatcher>, messages: &[&str], conn: Option<ConnId>) {
    for msg in messages {
        h.on_message(msg, "primary", conn).await;
    }
    settle(h).await;
}

/// Wait for the Wayland worker's queue and the X thread's jobs to drain.
async fn settle(h: &Arc<Dispatcher>) {
    loop {
        let idle = {
            let st = h.state.lock();
            st.wl_queue.is_empty() && !st.keyboard_busy
        };
        if idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    if let Some(x) = h.x() {
        x.drain().await;
    }
}

/// A us core keymap slice of the navigation and editing keys.
const NAVIGATION: [(&str, u32); 12] = [
    ("Left", 0xFF51),
    ("Right", 0xFF53),
    ("Up", 0xFF52),
    ("Down", 0xFF54),
    ("Home", 0xFF50),
    ("End", 0xFF57),
    ("Page_Up", 0xFF55),
    ("Page_Down", 0xFF56),
    ("Tab", 0xFF09),
    ("Insert", 0xFF63),
    ("Delete", 0xFFFF),
    ("F3", 0xFFC0),
];

fn us_core_keymap() -> HashMap<u8, Vec<u32>> {
    let mut m: HashMap<u8, Vec<u32>> = HashMap::new();
    for (kc, syms) in [
        (37u8, vec![CONTROL_L]),
        (64, vec![0xFFE9]),
        (50, vec![SHIFT_L]),
        (62, vec![0xFFE2]),
        (108, vec![ALTGR]),
        (38, vec![0x61, 0x41]),
        (54, vec![0x63, 0x43]),
        (10, vec![0x31, 0x21]),
        (23, vec![0xFF09]),
        (110, vec![0xFF50]),
        (111, vec![0xFF52]),
        (112, vec![0xFF55]),
        (113, vec![0xFF51]),
        (114, vec![0xFF53]),
        (115, vec![0xFF57]),
        (116, vec![0xFF54]),
        (117, vec![0xFF56]),
        (118, vec![0xFF63]),
        (119, vec![0xFFFF]),
        (69, vec![0xFFC0]),
    ] {
        m.insert(kc, syms);
    }
    m
}

/// Whether Shift went up at any point before the key's own press.
fn shift_lifted(events: &[(u32, u32)], shift_kc: u32, key_kc: u32) -> bool {
    for (kc, state) in events {
        if (*kc, *state) == (key_kc, 1) {
            return false;
        }
        if *kc == shift_kc && *state == 0 {
            return true;
        }
    }
    false
}

/// The three checks on one backend: navigation keeps Shift, a glyph does not, a chord passes.
async fn shift_navigation_on<I, C, K>(
    name: &str,
    h: &Arc<Dispatcher>,
    injected: I,
    clear: C,
    shift_kc: u32,
    ctrl_kc: u32,
    keycode_of: K,
) where
    I: Fn() -> Vec<(u32, u32)>,
    C: Fn(),
    K: Fn(u32) -> u32,
{
    send(h, &[&format!("kd,{SHIFT_L}")], None).await;
    assert!(
        injected().contains(&(shift_kc, 1)),
        "{name}: Shift goes down"
    );
    for (label, keysym) in NAVIGATION {
        clear();
        send(h, &[&format!("kd,{keysym}"), &format!("ku,{keysym}")], None).await;
        let kc = keycode_of(keysym);
        let got = injected();
        assert!(
            got.contains(&(kc, 1)) && !shift_lifted(&got, shift_kc, kc),
            "{name}: Shift+{label} keeps Shift down: {got:?}"
        );
    }
    clear();
    send(h, &["kd,97", "ku,97"], None).await;
    assert!(
        shift_lifted(&injected(), shift_kc, keycode_of(0x61)),
        "{name}: a glyph under a held Shift is still neutralized: {:?}",
        injected()
    );
    send(h, &[&format!("kd,{CONTROL_L}")], None).await;
    clear();
    let left = 0xFF51;
    send(h, &[&format!("kd,{left}"), &format!("ku,{left}")], None).await;
    let got = injected();
    assert!(
        got.contains(&(keycode_of(left), 1))
            && !got.contains(&(shift_kc, 0))
            && !got.contains(&(ctrl_kc, 0)),
        "{name}: Ctrl+Shift+Left passes through untouched: {got:?}"
    );
    send(
        h,
        &[&format!("ku,{CONTROL_L}"), &format!("ku,{SHIFT_L}")],
        None,
    )
    .await;
    let got = injected();
    assert_eq!(
        got.iter().filter(|e| **e == (shift_kc, 0)).count(),
        1,
        "{name}: releasing the chord lifts Shift once: {got:?}"
    );
}

#[tokio::test]
async fn shift_navigation_x11() {
    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _rec) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    let l = link.clone();
    let c = link.clone();
    let k = link.clone();
    shift_navigation_on(
        "x11",
        &h,
        move || {
            l.presses()
                .iter()
                .map(|(kc, d)| (u32::from(*kc), u32::from(*d)))
                .collect()
        },
        move || c.clear(),
        50,
        37,
        move |ks| u32::from(k.keysym_to_keycode(ks)),
    )
    .await;
}

#[tokio::test]
async fn shift_navigation_wayland() {
    let us = keymap_text("us");
    assert!(!us.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&us));
    let (h, _rec) = wayland(seat.clone(), false);
    assert!(
        h.ensure_wayland_keymap_owner().await,
        "wayland: owner built from the us base"
    );
    h.start_tasks();
    let kc = |ks: u32| {
        h.state
            .lock()
            .wl_keymap_owner
            .as_ref()
            .unwrap()
            .base_keycode(ks)
            .unwrap()
    };
    let (shift, ctrl) = (kc(SHIFT_L), kc(CONTROL_L));
    let map: HashMap<u32, u32> = NAVIGATION
        .iter()
        .map(|(_, ks)| (*ks, kc(*ks)))
        .chain([(0x61, kc(0x61))])
        .collect();
    let (s1, s2) = (seat.clone(), seat.clone());
    shift_navigation_on(
        "wayland",
        &h,
        move || s1.injected(),
        move || s2.clear(),
        shift,
        ctrl,
        move |ks| map[&ks],
    )
    .await;
    h.disconnect().await;
}

/// A Latin-1 character the seat's layout lacks goes down on an overlay key and comes back up
/// there, with the handler answering after it. Run on a thread of its own, so a release that
/// wedges the handler fails the test instead of hanging it.
#[test]
fn a_latin1_key_the_layout_lacks_is_released_on_its_overlay_key() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let us = keymap_text("us");
            assert!(!us.is_empty(), "the xkb data files are in the sandbox");
            let seat = Arc::new(FakeSeat::new(&us));
            let (h, _rec) = wayland(seat.clone(), false);
            assert!(h.ensure_wayland_keymap_owner().await);
            h.start_tasks();
            send(&h, &["kd,228", "ku,228"], None).await;
            let overlay = h
                .state
                .lock()
                .wl_keymap_owner
                .as_ref()
                .and_then(|o| o.overlay_keycode(0xE4));
            let _ = tx.send((overlay, seat.injected()));
            h.disconnect().await;
        });
    });
    let (overlay, injected) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the handler answers after the release");
    let kc = overlay.expect("ä is bound on an overlay key");
    assert_eq!(injected, vec![(kc, 1), (kc, 0)]);
}

/// AltGr, and a character behind it, go down on the keys a keyboard has for them: a virtual
/// machine reads the key, and knows no other. An option's own AltGr stays, and so does a right
/// Alt that is Compose with Shift.
#[tokio::test]
async fn altgr_characters_go_down_on_keys_a_keyboard_has() {
    const LEVEL3: u32 = 92;
    const RIGHT_ALT: u32 = 108;
    const CAPS_LOCK: u32 = 66;
    for (layout, options, altgr, character, key) in [
        ("de", "", RIGHT_ALT, '@', 24),
        ("de", "", RIGHT_ALT, '€', 26),
        ("fr", "", RIGHT_ALT, '€', 26),
        ("se", "", RIGHT_ALT, '$', 13),
        ("de", "lv3:caps_switch", CAPS_LOCK, '@', 24),
        ("de", "lv3:ralt_switch_multikey", LEVEL3, '@', 24),
    ] {
        let text = pixelflux::wayland::keymap::compile_rmlvo("", "", layout, "", options)
            .expect("the xkb data files are in the sandbox");
        let seat = Arc::new(FakeSeat::new(&text));
        let (h, _rec) = wayland(seat.clone(), false);
        assert!(h.ensure_wayland_keymap_owner().await);
        h.start_tasks();
        let (down, up) = (
            format!("kd,{}", u32::from(character)),
            format!("ku,{}", u32::from(character)),
        );
        send(&h, &["kd,65027", &down, &up, "ku,65027"], None).await;
        assert_eq!(
            seat.injected(),
            [(altgr, 1), (key, 1), (key, 0), (altgr, 0)],
            "{character} on {layout} {options}"
        );
        h.disconnect().await;
    }
}

/// Held keys survive a Wayland base-layout change.
#[tokio::test]
async fn held_keys_survive_a_base_layout_change() {
    let (de, us) = (keymap_text("de"), keymap_text("us"));
    assert!(
        !de.is_empty() && !us.is_empty(),
        "the xkb data files are in the sandbox"
    );
    const Z: u32 = 0x7A;
    let seat = Arc::new(FakeSeat::new(&de));
    let (h, _rec) = wayland(seat.clone(), false);
    let owner_kc = |h: &Dispatcher, ks: u32| {
        h.state
            .lock()
            .wl_keymap_owner
            .as_ref()
            .unwrap()
            .base_keycode(ks)
            .unwrap()
    };
    assert!(
        h.ensure_wayland_keymap_owner().await,
        "owner built from the de base"
    );
    let kc_de = owner_kc(&h, Z);
    h.send_keypress(Z, true, None).await;
    h.state.lock().pressed_keys.insert(Z, Instant::now());
    assert_eq!(
        seat.injected().last(),
        Some(&(kc_de, 1)),
        "z pressed at its de keycode"
    );

    seat.set_text(&us);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    let kc_us = owner_kc(&h, Z);
    assert_ne!(
        kc_us, kc_de,
        "the two layouts place z on different keycodes (the test means something)"
    );
    {
        let st = h.state.lock();
        let rebuilt = st.wl_keymap_owner.as_ref().unwrap();
        assert_eq!(
            rebuilt.held_keycode(Z),
            Some(kc_de),
            "rebuilt owner carries the held key"
        );
        assert!(rebuilt.is_down(kc_de));
    }
    h.send_keypress(Z, false, None).await;
    assert_eq!(
        seat.injected().last(),
        Some(&(kc_de, 0)),
        "release lifts the keycode that was pressed"
    );
    assert!(
        seat.injected().iter().all(|(kc, _)| *kc != kc_us),
        "nothing injected at the new keycode"
    );
    {
        let st = h.state.lock();
        let rebuilt = st.wl_keymap_owner.as_ref().unwrap();
        assert!(
            rebuilt.held_keycode(Z).is_none() && !rebuilt.is_down(kc_de),
            "the release untracks the key"
        );
    }

    // A shifted press synthesizes Shift; the refcount rides along.
    seat.set_text(&de);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    seat.clear();
    h.send_keypress(0x5A, true, None).await;
    let key = owner_kc(&h, 0x5A);
    let synth: Vec<u32> = seat
        .injected()
        .iter()
        .filter(|(kc, st)| *st == 1 && *kc != key)
        .map(|(kc, _)| *kc)
        .collect();
    assert_eq!(synth.len(), 1, "shifted press synthesizes a modifier");
    seat.set_text(&us);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    seat.clear();
    h.send_keypress(0x5A, false, None).await;
    assert!(
        seat.injected().contains(&(synth[0], 0)),
        "release after the rebuild lifts the synthesized modifier as well"
    );

    // A reset after the change releases the held key through the rebuilt owner.
    seat.set_text(&de);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    h.send_keypress(Z, true, None).await;
    h.state.lock().pressed_keys.insert(Z, Instant::now());
    seat.set_text(&us);
    h.invalidate_wayland_keymap_owner();
    seat.clear();
    h.reset_keyboard().await;
    assert!(
        seat.injected().contains(&(kc_de, 0)) && h.state.lock().pressed_keys.is_empty(),
        "reset after a layout change lifts the held keycode"
    );
    assert!(
        seat.pressed().is_empty(),
        "the seat has nothing left pressed"
    );

    // Overlay binds are carried: the compositor keeps them spliced on the new base.
    seat.set_text(&de);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    const EMOJI: u32 = 0x0100_0000 | 0x1F600;
    let bound = h
        .state
        .lock()
        .wl_keymap_owner
        .as_mut()
        .unwrap()
        .overlay_bind(EMOJI)
        .unwrap();
    seat.set_text(&us);
    h.invalidate_wayland_keymap_owner();
    assert!(h.ensure_wayland_keymap_owner().await);
    assert_eq!(
        h.state
            .lock()
            .wl_keymap_owner
            .as_ref()
            .unwrap()
            .overlay_binds(),
        vec![(EMOJI, bound)],
        "the rebuilt owner keeps the overlay bind on its keycode"
    );
}

/// What the seat's keymap gives the key a press went down on.
fn typed_as(seat: &FakeSeat, injected_from: usize) -> Vec<u32> {
    let pressed = seat.injected()[injected_from..]
        .iter()
        .rev()
        .find(|(_, state)| *state == 1)
        .map(|(kc, _)| *kc)
        .expect("the press reached the seat");
    seat.keysyms_at(pressed)
}

/// Every key typed after a client hint moves the seat's base layout is the keysym it was asked
/// for, by the keymap the compositor serves: one that splices the overlay binds on whatever base
/// it has, and keeps them across the change. A bind made under the old layout is typed on after
/// the new layout's first bind, a key the new layout carries goes to its own keycode, and a key
/// held across the change goes up as what it went down as.
#[tokio::test]
async fn overlay_binds_type_true_across_a_base_layout_change() {
    const A: u32 = 0x61;
    const A_UMLAUT: u32 = 0xE4;
    const CYRILLIC_EF: u32 = 0x6C6;
    const E_ACUTE: u32 = 0xE9;
    let us = keymap_text("us");
    assert!(!us.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::compositor(&us));
    let (h, _rec) = wayland(seat.clone(), false);
    h.apply_client_keyboard_layout("us").await;
    for ks in [A_UMLAUT, CYRILLIC_EF] {
        let from = seat.injected().len();
        h.send_keypress(ks, true, None).await;
        h.send_keypress(ks, false, None).await;
        assert!(
            !typed_as(&seat, from).is_empty(),
            "us: {ks:#x} goes down on a bound key"
        );
    }
    let from = seat.injected().len();
    h.send_keypress(E_ACUTE, true, None).await;
    let held = typed_as(&seat, from);

    h.apply_client_keyboard_layout("ru").await;
    assert_eq!(
        seat.layouts.lock().unwrap().last().map(|l| l.0.as_str()),
        Some("ru")
    );
    let from = seat.injected().len();
    h.send_keypress(A, true, None).await;
    h.send_keypress(A, false, None).await;
    assert_eq!(
        typed_as(&seat, from),
        vec![A],
        "ru: 'a' is bound and typed as itself"
    );
    let from = seat.injected().len();
    h.send_keypress(A_UMLAUT, true, None).await;
    h.send_keypress(A_UMLAUT, false, None).await;
    assert_eq!(
        typed_as(&seat, from),
        vec![A_UMLAUT],
        "ru: 'ä', bound under us, is still 'ä' after ru's own bind"
    );
    let from = seat.injected().len();
    h.send_keypress(CYRILLIC_EF, true, None).await;
    h.send_keypress(CYRILLIC_EF, false, None).await;
    let pressed = seat.injected()[from..]
        .iter()
        .find(|(_, s)| *s == 1)
        .unwrap()
        .0;
    assert_eq!(
        (pressed, typed_as(&seat, from)),
        (38, vec![CYRILLIC_EF]),
        "ru: 'ф' goes down on ru's own key"
    );
    let from = seat.injected().len();
    h.send_keypress(E_ACUTE, false, None).await;
    let released = seat.injected()[from..]
        .iter()
        .find(|(_, s)| *s == 0)
        .unwrap()
        .0;
    assert_eq!(
        seat.keysyms_at(released),
        held,
        "'é' held across the change goes up as itself"
    );
    assert!(
        seat.pressed().is_empty(),
        "the seat has nothing left pressed"
    );
}

/// The transports' handlers type through one compositor seat, a service at a time: each takes
/// the seat afresh as its service starts (`take_wayland_keymap`, from `connect`). A key the other
/// handler bound is typed true after this one's own first bind, and a base key after a hint the
/// other applied goes to the key the seat's layout puts it on.
#[tokio::test]
async fn transports_take_the_seat_keymap_in_turn() {
    const Y: u32 = 0x79;
    const A_UMLAUT: u32 = 0xE4;
    const E_ACUTE: u32 = 0xE9;
    let (us, de) = (keymap_text("us"), keymap_text("de"));
    assert!(
        !us.is_empty() && !de.is_empty(),
        "the xkb data files are in the sandbox"
    );
    let seat = Arc::new(FakeSeat::compositor(&us));
    let (ws, _ws_rec) = wayland(seat.clone(), false);
    let (rtc, _rtc_rec) = wayland(seat.clone(), false);
    let tap = |h: Arc<Dispatcher>, ks: u32| {
        let seat = seat.clone();
        async move {
            let from = seat.injected().len();
            h.send_keypress(ks, true, None).await;
            h.send_keypress(ks, false, None).await;
            let pressed = seat.injected()[from..]
                .iter()
                .rev()
                .find(|(_, s)| *s == 1)
                .unwrap()
                .0;
            (pressed, typed_as(&seat, from))
        }
    };

    ws.take_wayland_keymap().await;
    ws.apply_client_keyboard_layout("us").await;
    assert_eq!(tap(ws.clone(), A_UMLAUT).await.1, vec![A_UMLAUT]);
    let (y_us, typed) = tap(ws.clone(), Y).await;
    assert_eq!(typed, vec![Y]);

    rtc.take_wayland_keymap().await;
    assert_eq!(
        tap(rtc.clone(), E_ACUTE).await.1,
        vec![E_ACUTE],
        "rtc: 'é' is bound and typed"
    );
    assert_eq!(
        tap(rtc.clone(), A_UMLAUT).await.1,
        vec![A_UMLAUT],
        "rtc: 'ä', which ws bound, is 'ä' after rtc's own bind"
    );
    rtc.apply_client_keyboard_layout("de").await;

    ws.take_wayland_keymap().await;
    let (y_de, typed) = tap(ws.clone(), Y).await;
    assert_eq!(
        typed,
        vec![Y],
        "ws: 'y' after rtc's client moved the seat to de"
    );
    assert_ne!(
        y_de, y_us,
        "de puts 'y' on another key (the test means something)"
    );
    assert_eq!(tap(ws.clone(), E_ACUTE).await.1, vec![E_ACUTE]);
    assert!(
        seat.pressed().is_empty(),
        "the seat has nothing left pressed"
    );
}

/// Where the client `keyboardLayout` hint lands.
#[tokio::test]
async fn layout_hint_lands_on_the_seat_only_without_a_session_compositor() {
    let pushed = |seat: &FakeSeat| seat.layouts.lock().unwrap().clone();
    let tuple = |l: &str, v: &str| {
        (
            l.to_string(),
            v.to_string(),
            String::new(),
            String::new(),
            String::new(),
        )
    };

    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), true);
    h.apply_client_keyboard_layout("de").await;
    h.apply_client_keyboard_layout("de").await;
    assert!(
        pushed(&seat).is_empty(),
        "nested session: hint not pushed onto the seat"
    );
    assert_eq!(
        h.client_keyboard_layout().as_deref(),
        Some("de"),
        "nested session: hint noted"
    );
    assert!(
        h.state.lock().wl_seat_client_layout.is_none(),
        "nested session: seat records no client layout"
    );

    set_topology(&h, false);
    h.apply_client_keyboard_layout("de").await;
    assert_eq!(
        pushed(&seat),
        vec![tuple("de", "")],
        "direct topology later: the noted hint is applied"
    );
    assert_eq!(
        h.state.lock().wl_seat_client_layout.as_deref(),
        Some("de"),
        "seat records the client layout"
    );
    assert!(
        h.state.lock().wl_keymap_stale,
        "keymap owner marked stale for the new base"
    );

    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    h.apply_client_keyboard_layout("ch(fr)").await;
    h.apply_client_keyboard_layout("ch(fr)").await;
    assert_eq!(
        pushed(&seat),
        vec![tuple("ch", "fr")],
        "direct: layout and variant pushed once"
    );
    h.apply_client_keyboard_layout("us").await;
    assert_eq!(pushed(&seat).len(), 2, "direct: a new value is pushed");
    assert_eq!(pushed(&seat)[1].0, "us");

    let (hx, _) = dispatcher(InputConfig::default(), Some(Arc::new(FakeSeat::new(""))));
    hx.apply_client_keyboard_layout("de").await;
    assert_eq!(
        hx.client_keyboard_layout().as_deref(),
        Some("de"),
        "x11: hint noted, nothing pushed"
    );

    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    h.apply_client_keyboard_layout("de;rm -rf").await;
    assert!(
        pushed(&seat).is_empty() && h.client_keyboard_layout().is_none(),
        "malformed hint rejected"
    );

    // The deployment layout, as the process env names it.
    let with_env = |layout: &str, seat: Arc<FakeSeat>| {
        let mut cfg = InputConfig {
            is_wayland: true,
            ..Default::default()
        };
        cfg.xkb_defaults[0] = layout.to_string();
        let (h, _) = dispatcher(cfg, Some(seat));
        set_topology(&h, false);
        h
    };
    let seat = Arc::new(FakeSeat::new(""));
    let h = with_env("fr", seat.clone());
    h.apply_client_keyboard_layout("de").await;
    set_topology(&h, true);
    h.schedule_seat_layout_restore();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        pushed(&seat).last().unwrap().0,
        "fr",
        "late session compositor: seat restored to the deployment layout"
    );
    assert!(h.state.lock().wl_seat_client_layout.is_none());
    h.apply_client_keyboard_layout("de").await;
    assert_eq!(
        pushed(&seat).last().unwrap().0,
        "fr",
        "the re-asserted hint stays informational under the session"
    );

    let seat = Arc::new(FakeSeat::new(""));
    let h = with_env("", seat.clone());
    h.apply_client_keyboard_layout("de").await;
    set_topology(&h, true);
    h.schedule_seat_layout_restore();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        pushed(&seat).last(),
        Some(&tuple("", "")),
        "no env layout: restore pushes the xkbcommon default"
    );
    assert!(h.state.lock().wl_seat_client_layout.is_none());

    let seat = Arc::new(FakeSeat::new(""));
    let h = with_env("", seat.clone());
    set_topology(&h, true);
    h.schedule_seat_layout_restore();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        pushed(&seat).is_empty(),
        "nothing to restore when the seat never took a client layout"
    );

    let seat = Arc::new(FakeSeat::new(""));
    let h = with_env("", seat.clone());
    h.push_wayland_base_layout(false).await;
    assert!(
        pushed(&seat).is_empty(),
        "session start without an env layout pushes nothing"
    );
}

/// A held key repeats as a keyboard's does: a Shift pressed beside it stays down, and one let go
/// stays up. A Shift its press lifted, for a digit that needs it on the client's keyboard alone, is
/// lifted again.
#[tokio::test]
async fn a_repeat_leaves_shift_as_the_client_has_it() {
    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_delay = Duration::ZERO;
    let (down, up) = (format!("kd,{SHIFT_L}"), format!("ku,{SHIFT_L}"));
    for (messages, repeat) in [
        (["kd,97", &down, "kh,97"], vec![(38, true)]),
        ([&down, "kd,65", &up], vec![(38, true)]),
        (
            [&down, "kd,49", "kh,49"],
            vec![(50, false), (10, true), (50, true)],
        ),
    ] {
        send(&h, &messages, A).await;
        link.clear();
        h.key_repeat_tick().await;
        assert_eq!(link.presses(), repeat, "{messages:?}");
        send(&h, &["kr"], A).await;
    }
}

/// Deliver `steps`, `(seconds, message)`, on the clock, plus a rest for what they set off.
async fn on_the_clock(h: &Arc<Dispatcher>, steps: &[(f64, String)]) {
    let start = tokio::time::Instant::now();
    for (at, msg) in steps {
        tokio::time::sleep_until(start + Duration::from_secs_f64(*at)).await;
        h.on_message(msg, "primary", A).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    settle(h).await;
}

/// The stall scenarios, `(seconds since the start, down)` read back per backend.
async fn stall_scenarios<I, C>(name: &str, h: &Arc<Dispatcher>, injected: I, reset: C)
where
    I: Fn() -> Vec<(f64, bool)>,
    C: Fn(),
{
    const FIRST_REPEAT_S: f64 = 0.6;
    let (kd, ku, kh) = (
        "kd,101".to_string(),
        "ku,101".to_string(),
        "kh,101".to_string(),
    );
    let downs = |got: &[(f64, bool)]| got.iter().map(|(_, d)| *d).collect::<Vec<_>>();

    reset();
    on_the_clock(h, &[(0.0, kd.clone()), (1.0, ku.clone())]).await;
    let got = injected();
    assert_eq!(
        downs(&got),
        [true, false],
        "{name}: a release a stall holds back is let go before the first repeat: {got:?}"
    );
    assert!(
        got[1].0 < FIRST_REPEAT_S,
        "{name}: before the first repeat: {got:?}"
    );

    reset();
    let mut steps = vec![(0.0, kd.clone())];
    steps.extend((1..=10).map(|i| (0.1 * f64::from(i), kh.clone())));
    steps.push((1.05, ku.clone()));
    steps.sort_by(|a, b| a.0.total_cmp(&b.0));
    on_the_clock(h, &steps).await;
    let got = injected();
    assert_eq!(
        downs(&got),
        [true, false],
        "{name}: a key whose heartbeats keep coming is let go by its release alone: {got:?}"
    );
    assert!(got[1].0 > 1.0, "{name}: by its release: {got:?}");

    reset();
    on_the_clock(
        h,
        &[
            (0.0, kd.clone()),
            (1.0, kh.clone()),
            (1.0, kh.clone()),
            (1.0, ku.clone()),
        ],
    )
    .await;
    let got = injected();
    assert_eq!(
        downs(&got),
        [true, false],
        "{name}: a heartbeat arriving with the held-back release presses nothing again: {got:?}"
    );
    assert!(got[1].0 < FIRST_REPEAT_S);

    reset();
    on_the_clock(
        h,
        &[
            (0.0, kd.clone()),
            (1.0, kh.clone()),
            (1.1, kh.clone()),
            (1.2, kh.clone()),
            (1.3, ku.clone()),
        ],
    )
    .await;
    let got = injected();
    assert_eq!(
        downs(&got),
        [true, false, true, false],
        "{name}: a heartbeat after a stall presses the held key again until its release: {got:?}"
    );

    reset();
    on_the_clock(
        h,
        &[
            (0.0, kd.clone()),
            (1.0, kh.clone()),
            (2.0, kh.clone()),
            (3.0, kh.clone()),
            (3.5, ku.clone()),
        ],
    )
    .await;
    let got = injected();
    assert_eq!(
        downs(&got),
        [true, false],
        "{name}: a hidden tab's heartbeat, one a second, leaves the key up: {got:?}"
    );
}

/// A stalled release, X11.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_release_types_once_x11() {
    let link = Arc::new(FakeLink::new(HashMap::from([(26u8, vec![0x65])]), vec![]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    h.start_tasks();
    let (l, c) = (link.clone(), link.clone());
    stall_scenarios(
        "x11",
        &h,
        move || {
            l.recorded
                .lock()
                .unwrap()
                .keys
                .iter()
                .map(|(_, d, at)| (*at, *d))
                .collect()
        },
        move || c.clear(),
    )
    .await;
    h.disconnect().await;
}

/// A stalled release, Wayland.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_release_types_once_wayland() {
    let us = keymap_text("us");
    assert!(!us.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&us));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    let start = Arc::new(Mutex::new(Instant::now()));
    let (s1, s2, t1, t2) = (seat.clone(), seat.clone(), start.clone(), start.clone());
    stall_scenarios(
        "wayland",
        &h,
        move || {
            let at = *t1.lock().unwrap();
            s1.injected()
                .iter()
                .zip(s1.stamps.lock().unwrap().iter())
                .map(|((_, st), when)| (when.duration_since(at).as_secs_f64(), *st == 1))
                .collect()
        },
        move || {
            s2.clear();
            *t2.lock().unwrap() = Instant::now();
        },
    )
    .await;
    h.disconnect().await;
}

/// Numbered pointer messages over a channel that keeps no order.
#[tokio::test]
async fn numbered_pointer_messages() {
    let link = Arc::new(FakeLink::new(HashMap::new(), vec![]));
    let (h, _) = x11(link.clone());
    let motions = |l: &FakeLink| l.recorded.lock().unwrap().motions.clone();
    for (msg, conn) in [
        ("m,10,10,0,0,1", A),
        ("m,30,30,0,0,3", A),
        ("m,20,20,0,0,2", A),
        ("m2,5,5,0,0,2", A),
        ("m,40,40,1,0,4", A),
        ("m,7,7,0,0", A),
        ("m,50,50,0,0,1", B),
        ("m,60,60,0,0,x", A),
    ] {
        send(&h, &[msg], conn).await;
    }
    let m = motions(&link);
    assert_eq!(
        m[..2],
        [(10, 10, false), (30, 30, false)],
        "positions apply in order"
    );
    assert!(
        !m.contains(&(20, 20, false)),
        "a position numbered below the last applied is dropped"
    );
    assert!(
        m.contains(&(5, 5, true)),
        "a delta numbered below the last applied still counts"
    );
    assert!(m.contains(&(40, 40, false)), "a later click is applied");
    assert_eq!(
        link.recorded.lock().unwrap().buttons[..1],
        [(1, true)],
        "and its button goes down"
    );
    assert!(
        m.contains(&(7, 7, false)),
        "an unnumbered message applies as before"
    );
    assert!(
        m.contains(&(50, 50, false)),
        "another connection counts on its own"
    );
    assert!(
        !m.contains(&(60, 60, false)),
        "an unreadable number drops the message"
    );
    assert_eq!(
        h.state.lock().pointer_seq.get(&1),
        Some(&4),
        "the count is the last number each connection sent"
    );

    send(&h, &["m,1,1,0,0,9"], Some(3)).await;
    assert_eq!(
        h.state.lock().pointer_seq.get(&3),
        Some(&9),
        "a connection's count is kept until it goes"
    );
    h.release_conn(3);
    assert!(
        !h.state.lock().pointer_seq.contains_key(&3),
        "and forgotten when it does"
    );

    // A delta that lands after the release that followed it still moves the pointer, but the
    // button it carried is not pressed again.
    let link = Arc::new(FakeLink::new(HashMap::new(), vec![]));
    let (h, _) = x11(link.clone());
    send(
        &h,
        &[
            "m2,0,0,1,0,20",
            "m2,4,0,1,0,22",
            "m2,0,0,0,0,23",
            "m2,3,0,1,0,21",
        ],
        Some(4),
    )
    .await;
    assert!(
        motions(&link).contains(&(3, 0, true)),
        "a late delta still moves the pointer"
    );
    assert_eq!(
        link.recorded.lock().unwrap().buttons,
        [(1, true), (1, false)],
        "but does not press again the button released after it"
    );

    // A wheel pulse overtaken by later motion is a click, not a state: its scroll bit still
    // rises, over the buttons held now rather than those it carried.
    link.recorded.lock().unwrap().buttons.clear();
    send(
        &h,
        &[
            "m2,0,0,1,0,30",
            "m2,5,0,0,0,33",
            "m2,0,0,1,1,31",
            "m2,0,0,9,1,32",
        ],
        Some(5),
    )
    .await;
    let buttons = link.recorded.lock().unwrap().buttons.clone();
    assert_eq!(
        buttons,
        [(1, true), (1, false), (5, true), (5, false)],
        "a late wheel pulse still scrolls, without pressing again the button held when it was sent"
    );
}

/// What each backend injects as the pointer is tracked; the tracking itself is in `pointer`.
#[tokio::test]
async fn pointer_tracking_on_each_backend() {
    let single = layouts(&[("primary", 0, 0, 1920, 1080)]);
    let seat = Arc::new(FakeSeat::new(""));
    let (h, rec) = wayland(seat.clone(), false);
    *rec.layouts.lock().unwrap() = single.clone();
    send(&h, &["m,900,500,0,0"], None).await;
    send(&h, &["m2,4000,0,0,0"], None).await;
    assert_eq!(
        seat.moves.lock().unwrap().last(),
        Some(&("relative", 4000.0, 0.0)),
        "a backend with relative injection gets the delta verbatim"
    );
    assert_eq!(
        h.state.lock().pointer.last_x,
        1919,
        "the tracked position still stops at the edge"
    );
    let before = seat.moves.lock().unwrap().len();
    send(&h, &["m2,0,0,1,0"], None).await;
    assert_eq!(
        seat.moves.lock().unwrap().len(),
        before,
        "wayland: a zero delta injects no motion"
    );
    assert_eq!(
        *seat.buttons.lock().unwrap(),
        [(272, 1)],
        "wayland: the button still goes down"
    );

    let link = Arc::new(FakeLink::new(HashMap::new(), vec![]));
    let (h, rec) = x11(link.clone());
    *rec.layouts.lock().unwrap() = single;
    let motions = |l: &FakeLink| l.recorded.lock().unwrap().motions.clone();
    send(&h, &["m,900,500,0,0"], None).await;
    let before = motions(&link).len();
    send(&h, &["m2,0,0,1,0"], None).await;
    assert!(
        motions(&link)[before..].iter().all(|m| !m.2),
        "x11: a zero delta injects no motion"
    );
    send(&h, &["m2,0,0,0,0", "m2,300,0,0,0", "m2,-300,0,0,0"], None).await;
    let before = motions(&link).len();
    send(&h, &["m,900,500,0,0"], None).await;
    assert_eq!(
        motions(&link)[before..],
        [(900, 500, false)],
        "an absolute position after deltas warps even where it was tracked"
    );
    let before = motions(&link).len();
    send(&h, &["m,900,500,0,0"], None).await;
    assert_eq!(
        motions(&link).len(),
        before,
        "a repeat of it does not warp again"
    );
    send(&h, &["m2,99999,0,0,0"], None).await;
    assert_eq!(
        motions(&link).last(),
        Some(&(32767, 0, true)),
        "a delta too large for the request is saturated, not dropped"
    );
}

/// One pointer message, one warp, one flush; `--` before typed text.
#[tokio::test]
async fn pointer_message_is_one_request_and_one_flush() {
    let link = Arc::new(FakeLink::new(HashMap::new(), vec![]));
    let (h, _) = x11(link.clone());
    settle(&h).await;
    link.recorded.lock().unwrap().flushes = 0;
    send(&h, &["m,100,200,0,0"], None).await;
    let r = link.recorded.lock().unwrap();
    assert_eq!(
        r.motions,
        [(100, 200, false)],
        "an absolute move queues one warp"
    );
    assert_eq!(r.flushes, 1, "and flushes once");
    assert_eq!(
        xdotool_type_args("--delay 5"),
        ["type", "--", "--delay 5"],
        "xdotool type gets '--' before the text"
    );
}

/// Stands in for pixelflux: moves are numbered as they are injected and applied only when
/// `apply` says, as the compositor thread would, a relative one by `gain` (a compositor's own
/// acceleration) times the output's scale, held inside the 1920x1080 primary.
struct Compositor {
    state: Mutex<CompositorState>,
}

struct CompositorState {
    x: f64,
    y: f64,
    scale: f64,
    gain: f64,
    numbered: u64,
    applied: u64,
    queue: Vec<(u64, bool, f64, f64)>,
    unknown: bool,
}

impl Compositor {
    fn new(scale: f64, gain: f64) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CompositorState {
                x: 100.0,
                y: 100.0,
                scale,
                gain,
                numbered: 0,
                applied: 0,
                queue: Vec::new(),
                unknown: false,
            }),
        })
    }

    fn apply(&self) {
        let mut s = self.state.lock().unwrap();
        for (number, relative, a, b) in std::mem::take(&mut s.queue) {
            if relative {
                let k = s.gain * s.scale;
                s.x = (s.x + a * k).clamp(0.0, 1919.0);
                s.y = (s.y + b * k).clamp(0.0, 1079.0);
            } else {
                s.x = a;
                s.y = b;
            }
            s.applied = number;
        }
    }

    fn at(&self) -> (f64, f64) {
        let s = self.state.lock().unwrap();
        (s.x, s.y)
    }

    fn warp(&self, x: f64, y: f64) {
        let mut s = self.state.lock().unwrap();
        s.x = x;
        s.y = y;
    }

    fn number(&self, relative: bool, a: f64, b: f64) -> Result<Option<u64>, Error> {
        let mut s = self.state.lock().unwrap();
        s.numbered += 1;
        let n = s.numbered;
        s.queue.push((n, relative, a, b));
        Ok(Some(n))
    }
}

impl WaylandSeat for Compositor {
    fn inject_key(&self, _kc: u32, _state: u32) -> Result<(), Error> {
        Ok(())
    }
    fn inject_keys(&self, _events: Vec<(u32, u32)>) -> Result<(), Error> {
        Ok(())
    }
    fn set_keymap_overlay(&self, _binds: Vec<(u32, u32)>) -> Result<(), Error> {
        Ok(())
    }
    fn get_xkb_keymap_string(&self) -> Result<String, Error> {
        Ok(String::new())
    }
    fn get_seat_keymap(&self) -> Result<pixelflux::wayland::keymap::SeatKeymap, Error> {
        Ok(Default::default())
    }
    fn keymap_generation(&self) -> u64 {
        0
    }
    fn set_xkb_layout(
        &self,
        _l: String,
        _v: String,
        _o: String,
        _m: String,
        _r: String,
    ) -> Result<bool, Error> {
        Ok(true)
    }
    fn get_keyboard_state(&self) -> Result<(Vec<u32>, u32), Error> {
        Ok((Vec::new(), 0))
    }
    fn type_keysyms_wayland(&self, _display: String, _keysyms: Vec<u32>) -> Result<(), Error> {
        Ok(())
    }
    fn type_keysyms_fake_input(&self, _keysyms: Vec<u32>) -> Result<(), Error> {
        Err(Error::Unavailable("no org_kde_kwin_fake_input".into()))
    }
    fn type_text_host(&self, _text: String) -> Result<(), Error> {
        Err(Error::Unavailable("no host capture".into()))
    }
    fn inject_pen(&self, _sample: pixelflux::PenSample) -> Result<(), Error> {
        Ok(())
    }
    fn inject_mouse_move(&self, x: f64, y: f64) -> Result<Option<u64>, Error> {
        self.number(false, x, y)
    }
    fn inject_relative_mouse_move(&self, dx: f64, dy: f64) -> Result<Option<u64>, Error> {
        self.number(true, dx, dy)
    }
    fn inject_mouse_button(&self, _button: u32, _state: u32) -> Result<(), Error> {
        Ok(())
    }
    fn inject_mouse_scroll(&self, _x: f64, _y: f64) -> Result<(), Error> {
        Ok(())
    }
    fn inject_finger_scroll(&self, _dx: f64, _dy: f64) -> Result<(), Error> {
        Ok(())
    }
    fn inject_finger_scroll_end(&self) -> Result<(), Error> {
        Ok(())
    }
    fn pointer_location(&self) -> Option<(f64, f64, f64, u64)> {
        let s = self.state.lock().unwrap();
        (!s.unknown).then_some((s.x, s.y, s.scale, s.applied))
    }
    fn set_app_wayland_display(&self, _display: String) {}
    fn clipboard_unwatch_app(&self, _display: String) {}
    fn set_text_caret_sink(&self, _sink: Arc<dyn pixelflux::sink::TextCaretSink>) {}
}

fn echo_layouts() -> Layouts {
    layouts(&[
        ("primary", 0, 0, 1920, 1080),
        ("display2", 1920, 0, 1280, 720),
    ])
}

fn rest() -> Duration {
    POINTER_ECHO_POLL * 3
}

/// The echo a trackpad page draws its cursor from, on Wayland.
#[tokio::test]
async fn pointer_echo_wayland() {
    let comp = Compositor::new(1.0, 1.0);
    let (h, rec) = wayland(comp.clone(), false);
    *rec.layouts.lock().unwrap() = echo_layouts();
    send(&h, &["_pointer_echo,1"], A).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,100.0,100.0,1,0"],
        "a subscriber is sent the position at once"
    );
    assert!(
        h.state.lock().echo_poll_running,
        "and the pointer is read again while it is watched"
    );

    for seq in 1..=3 {
        send(&h, &[&format!("m2,10,5,0,0,{seq}")], A).await;
        tokio::time::sleep(POINTER_ECHO_MIN * 2).await;
        comp.apply();
    }
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,100.0,100.0,1,0"],
        "moves the page draws ahead of the echo, applied as it draws them, send nothing"
    );
    assert_eq!(comp.at(), (130.0, 115.0));

    comp.warp(2000.0, 50.0);
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A).last().unwrap(),
        "pointer,display2,80.0,50.0,1,3",
        "an application's warp reaches the page with no motion sent, with the messages the position includes"
    );
    let count = rec.echoes_to(A).len();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A).len(),
        count,
        "an unchanged pointer is not echoed again"
    );

    send(&h, &["m,50,60,0,0,4"], B).await;
    tokio::time::sleep(POINTER_ECHO_MIN * 2).await;
    comp.apply();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A).last().unwrap(),
        "pointer,primary,50.0,60.0,1,3",
        "another connection's move is echoed, and the subscriber keeps its own count"
    );
    assert!(
        rec.echoes_to(B).is_empty(),
        "and a connection that did not ask is sent nothing"
    );

    h.release_conn(1);
    assert!(
        h.state.lock().pointer_echoes.is_empty(),
        "an echo stops with its connection"
    );
    tokio::time::sleep(rest()).await;
    assert!(!h.state.lock().echo_poll_running, "and so does the reading");
}

/// The echo: moves the page cannot predict, and ones it can at a display's edge.
#[tokio::test]
async fn pointer_echo_surprises() {
    let comp = Compositor::new(1.0, 1.5);
    let (h, rec) = wayland(comp.clone(), false);
    *rec.layouts.lock().unwrap() = echo_layouts();
    send(&h, &["_pointer_echo,1", "m2,10,0,0,0,1"], A).await;
    comp.apply();
    send(&h, &["m2,10,0,0,0,2"], A).await;
    assert_eq!(
        rec.echoes_to(A).len(),
        1,
        "a move inside the interval is not echoed at once"
    );
    tokio::time::sleep(POINTER_ECHO_MIN * 3).await;
    assert_eq!(
        rec.echoes_to(A).last().unwrap(),
        "pointer,primary,115.0,100.0,1,1",
        "but when it ends, where the compositor's gain left the pointer elsewhere"
    );
    comp.apply();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A).last().unwrap(),
        "pointer,primary,130.0,100.0,1,2",
        "naming the last message the applied moves include"
    );
    h.release_conn(1);

    let edge = Compositor::new(1.0, 1.0);
    edge.warp(1915.0, 100.0);
    let (h, rec) = wayland(edge.clone(), false);
    *rec.layouts.lock().unwrap() = echo_layouts();
    send(&h, &["_pointer_echo,1", "m2,10,0,0,0,1"], A).await;
    edge.apply();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,1915.0,100.0,1,0"],
        "a move the display's edge stops, which the page stops too, sends nothing"
    );
    assert_eq!(edge.at().0, 1919.0);
    send(&h, &["m2,-6,0,0,0,2"], A).await;
    edge.apply();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,1915.0,100.0,1,0"],
        "nor does one back from it, which the page draws from the edge as well"
    );
    assert_eq!(edge.at().0, 1913.0);
    h.release_conn(1);
}

/// The echo: a scaled output, and a session that cannot say.
#[tokio::test]
async fn pointer_echo_scale_and_unknown() {
    let comp = Compositor::new(2.0, 1.0);
    let (h, rec) = wayland(comp.clone(), false);
    *rec.layouts.lock().unwrap() = echo_layouts();
    send(&h, &["_pointer_echo,1"], A).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,100.0,100.0,2,0"],
        "the echo names how far a relative pixel moves the pointer"
    );
    send(&h, &["m2,10,0,0,0,1"], A).await;
    comp.apply();
    tokio::time::sleep(rest()).await;
    assert_eq!(
        rec.echoes_to(A).len(),
        1,
        "and a move scaled by it is the page's to draw"
    );
    assert_eq!(comp.at().0, 120.0);
    send(&h, &["_pointer_echo,0"], A).await;
    assert!(
        !h.state.lock().pointer_echoes.contains_key(&1),
        "a page that stops asking is dropped"
    );

    let comp = Compositor::new(1.0, 1.0);
    comp.state.lock().unwrap().unknown = true;
    let (h, rec) = wayland(comp, false);
    send(&h, &["_pointer_echo,1"], A).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,none"],
        "a session that cannot say where its pointer is answers none"
    );
    assert!(h.state.lock().pointer_echoes.is_empty());
}

/// The X server's pointer, counting how often it was asked and from which thread.
struct XServer {
    at: Mutex<(i16, i16)>,
    queries: Mutex<u32>,
    threads: Mutex<Vec<ThreadId>>,
}

impl PointerReader for XServer {
    fn read(&self) -> Option<(i16, i16)> {
        *self.queries.lock().unwrap() += 1;
        self.threads
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        Some(*self.at.lock().unwrap())
    }
    fn close(&self) {}
}

/// The echo on X11: it compares the position it tracks while the pointer moves and asks the server
/// once it rests, from a worker thread.
#[tokio::test]
async fn pointer_echo_x11() {
    let link = Arc::new(FakeLink::new(HashMap::new(), vec![]));
    let (h, rec) = x11(link);
    *rec.layouts.lock().unwrap() = echo_layouts();
    let server = Arc::new(XServer {
        at: Mutex::new((300, 200)),
        queries: Mutex::new(0),
        threads: Mutex::new(Vec::new()),
    });
    h.state.lock().pointer_reader = Some(server.clone());
    let queries = |s: &XServer| *s.queries.lock().unwrap();

    send(&h, &["_pointer_echo,1"], A).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,300.0,200.0,1,0"],
        "X11 asks the server where the pointer is on subscribing"
    );
    assert_eq!(queries(&server), 1);
    {
        let st = h.state.lock();
        assert_eq!(
            (st.pointer.last_x, st.pointer.last_y),
            (300, 200),
            "and tracks from its answer"
        );
    }
    for seq in 1..=5 {
        send(&h, &[&format!("m2,4,2,0,0,{seq}")], A).await;
        tokio::time::sleep(POINTER_ECHO_MIN + POINTER_ECHO_MIN / 2).await;
    }
    assert_eq!(
        queries(&server),
        1,
        "a moving pointer is compared from the tracking, with no round trip"
    );
    assert_eq!(rec.echoes_to(A).len(), 1, "and the page drew it");
    *server.at.lock().unwrap() = (330, 214);
    tokio::time::sleep(rest()).await;
    assert!(queries(&server) >= 2);
    assert_eq!(
        rec.echoes_to(A).last().unwrap(),
        "pointer,primary,330.0,214.0,1,5",
        "a resting pointer is read from the server, and echoed where it is not where the page drew it"
    );
    send(&h, &["m2,1,1,0,0,6"], A).await;
    {
        let st = h.state.lock();
        assert_eq!(
            (st.pointer.last_x, st.pointer.last_y),
            (331, 215),
            "and the tracking continues from that answer"
        );
    }
    *server.at.lock().unwrap() = (3500, 900);
    tokio::time::sleep(rest()).await;
    let runtime = std::thread::current().id();
    assert!(
        server.threads.lock().unwrap().iter().all(|t| *t != runtime),
        "the server is only ever asked from a worker thread, never the runtime"
    );
    let last = rec.echoes_to(A).last().unwrap().clone();
    assert_eq!(
        last.split(',').collect::<Vec<_>>()[1..4],
        ["display2", "1279.0", "719.0"],
        "a point outside every display is placed on the nearest, clamped into it"
    );
    h.release_conn(1);
}

/// A pen's sample: on the Wayland seat's tablet, its values held to their ranges, out of range
/// when its connection leaves; on an X server without a tablet the mouse a pen was before.
#[tokio::test]
async fn pen() {
    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    let pens = |s: &FakeSeat| std::mem::take(&mut *s.pens.lock().unwrap());
    assert!(
        h.pen_available(),
        "a Wayland session takes a pen's pressure and tilt"
    );
    send(&h, &["pn,100,50,0.5,30,-20,370,3,1"], A).await;
    assert_eq!(
        pens(&seat),
        [pixelflux::PenSample {
            x: 100.0,
            y: 50.0,
            pressure: 0.5,
            tilt: (30.0, -20.0),
            twist: 10.0,
            contact: true,
            eraser: true,
            barrel: 1,
            out: false,
            pen: 1,
            gone: false,
        }],
        "the eraser's sample, its twist turned into 0 to 359"
    );
    send(
        &h,
        &[
            "pn,1,1,7,-100,100,-90,1,6",
            "pn,1,1,nan,inf,x,0,0,0",
            "pn,1",
            "pn,x,1",
        ],
        A,
    )
    .await;
    let held = pens(&seat);
    assert_eq!(
        held.len(),
        2,
        "a sample without a position is dropped: {held:?}"
    );
    assert_eq!(
        (
            held[0].pressure,
            held[0].tilt,
            held[0].twist,
            held[0].barrel
        ),
        (1.0, (-90.0, 90.0), 270.0, 2),
        "values past their range are held to it"
    );
    assert_eq!(
        (held[1].pressure, held[1].tilt),
        (0.0, (0.0, 0.0)),
        "values that are not finite numbers read as rest"
    );
    send(
        &h,
        &[
            "pn,5,5,0.5,0,0,0,1,0,10",
            "pn,6,6,0.5,0,0,0,1,0,9",
            "pn,7,7,0.5,0,0,0,1,0,11",
        ],
        A,
    )
    .await;
    assert!(
        pens(&seat).iter().map(|s| s.x).eq([5.0, 7.0]),
        "a sample a later one overtook is dropped"
    );
    send(&h, &["m,100,100,0,0"], A).await;
    seat.moves.lock().unwrap().clear();
    send(&h, &["pn,300,300,0.5,0,0,0,0,0", "m,100,100,0,0"], A).await;
    assert!(
        seat.moves
            .lock()
            .unwrap()
            .contains(&("absolute", 100.0, 100.0)),
        "the mouse returns to its position after a pen sample, which may have moved the pointer"
    );
    pens(&seat);
    h.release_conn(2);
    assert!(
        pens(&seat).is_empty(),
        "another connection's leaving leaves the pen"
    );
    send(
        &h,
        &["pn,5,5,0.5,0,0,0,1,0", "pn,5,5,0.5,0,0,0,1,0"],
        Some(2),
    )
    .await;
    assert!(
        pens(&seat).iter().map(|s| s.pen).eq([2, 2]),
        "another connection's pen is a pen of its own"
    );
    h.release_mouse_buttons().await;
    let mut released: Vec<_> = pens(&seat).iter().map(|s| (s.pen, s.out, s.gone)).collect();
    released.sort_unstable();
    assert_eq!(
        released,
        [(1, true, false), (2, true, false)],
        "releasing held input takes every pen out of range"
    );
    h.release_mouse_buttons().await;
    assert!(pens(&seat).is_empty(), "and a pen out of range stays so");
    h.release_conn(A.unwrap());
    assert!(
        pens(&seat)
            .iter()
            .map(|s| (s.pen, s.out, s.gone))
            .eq([(1, true, true)]),
        "a pen's connection leaving takes it out of range for good"
    );

    let cfg = InputConfig {
        is_wayland: true,
        pen_tablet: false,
        ..Default::default()
    };
    let (host, _) = dispatcher(cfg, Some(seat.clone()));
    assert!(
        !host.pen_available(),
        "a host session without a uinput tablet has none to give a pen"
    );

    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    assert!(
        !h.pen_available(),
        "a stock X server has no tablet to give a pen"
    );
    send(&h, &["pn,10,20,0.5,0,0,0,1,0", "pn,12,20,0.5,0,0,0,0,0"], A).await;
    assert_eq!(
        link.recorded.lock().unwrap().buttons,
        [(1, true), (1, false)],
        "the pen's contact is the left button there"
    );
}

/// A pen on the X server's tablet: its axes over the whole screen, the tip and the barrel its
/// buttons, the eraser a device of its own, and one pen at a time.
#[tokio::test]
async fn pen_on_x11() {
    use super::x11_pen::PenEvent::{Button, Motion, ProximityIn, ProximityOut};
    let mut link = FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]);
    link.tablet = Some((2560, 720));
    let link = Arc::new(link);
    let (h, _) = x11(link.clone());
    assert!(h.pen_available(), "the server's tablet takes a pen");
    let pens = async |h: &Arc<Dispatcher>| {
        h.x().unwrap().drain().await;
        std::mem::take(&mut link.recorded.lock().unwrap().pens)
    };
    let events = |recorded: &[(bool, _, _)]| -> Vec<_> {
        recorded
            .iter()
            .map(|(eraser, e, _)| (*eraser, *e))
            .collect()
    };

    send(&h, &["pn,1280,360,0,0,0,0,0,0"], A).await;
    let hover = [131_072, 131_072, 0, 0, 0, 450];
    assert_eq!(
        pens(&h).await,
        [(false, ProximityIn, hover), (false, Motion, hover)],
        "a hover comes into range and moves the pointer"
    );
    send(
        &h,
        &["pn,0,719,0.6,30,-20,45,1,1", "pn,2559,0,0.6,30,-20,135,1,1"],
        A,
    )
    .await;
    let (down, held) = (
        [0, 261_780, 39_321, 30, -20, 675],
        [262_042, 0, 39_321, 30, -20, -675],
    );
    assert_eq!(
        pens(&h).await,
        [
            (false, Motion, down),
            (false, Button(1, true), down),
            (false, Button(3, true), down),
            (false, Motion, held),
        ],
        "the contact is button 1 and the barrel the right button, with the axes"
    );
    send(&h, &["pn,5,5,0.5,0,0,0,1,0"], Some(2)).await;
    assert!(
        pens(&h).await.is_empty(),
        "another browser's pen waits for the one that touches"
    );
    send(&h, &["pn,10,10,0.5,0,0,0,3,0"], A).await;
    assert_eq!(
        events(&pens(&h).await),
        [
            (false, Button(1, false)),
            (false, Button(3, false)),
            (false, ProximityOut),
            (true, ProximityIn),
            (true, Motion),
            (true, Button(1, true)),
        ],
        "a pen turned over leaves as the pen and comes back as the eraser"
    );
    h.release_conn(2);
    assert!(
        pens(&h).await.is_empty(),
        "another connection's leaving leaves the pen"
    );
    h.release_conn(A.unwrap());
    assert_eq!(
        events(&pens(&h).await),
        [(true, Button(1, false)), (true, ProximityOut)],
        "a pen's connection leaving takes it out of range"
    );
    send(&h, &["pn,5,5,0,0,0,0,0,0"], Some(2)).await;
    send(&h, &["pn,6,6,0,0,0,0,0,0"], A).await;
    assert_eq!(
        events(&pens(&h).await),
        [
            (false, ProximityIn),
            (false, Motion),
            (false, ProximityOut),
            (false, ProximityIn),
            (false, Motion),
        ],
        "a pen that only hovers gives way to another"
    );
    h.release_mouse_buttons().await;
    assert_eq!(
        events(&pens(&h).await),
        [(false, ProximityOut)],
        "releasing held input takes the pen out of range"
    );

    send(&h, &["m,100,100,0,0", "pn,300,300,0,0,0,0,0,0"], A).await;
    link.recorded.lock().unwrap().motions.clear();
    send(&h, &["m,100,100,0,0"], A).await;
    h.x().unwrap().drain().await;
    let recorded = link.recorded.lock().unwrap();
    assert_eq!(
        (recorded.motions.as_slice(), recorded.buttons.as_slice()),
        ([(100, 100, false)].as_slice(), [].as_slice()),
        "the mouse returns to its position after a pen, which presses no button of the mouse's"
    );
}

/// A pen on a server that reads the kernel's devices: a uinput tablet once the server has it, its
/// tools shown first, every browser's pen one tool of it, and none made for an Xvfb.
#[tokio::test]
async fn pen_on_a_kernel_tablet() {
    use std::sync::atomic::Ordering;

    let mut link = FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]);
    link.hotplugs = Some((2560, 720));
    *link.pointer.lock().unwrap() = (2559, 0, 0);
    let link = Arc::new(link);
    let (h, _) = x11(link.clone());
    assert!(!h.pen_available(), "no tablet yet");
    let recorded = link.recorded.clone();
    let x = h.x().unwrap();
    assert!(x.may_adopt_kernel_pen().await);
    assert!(x.adopt_kernel_pen(FakeKernelPen(recorded)).await);
    assert!(h.pen_available(), "the server took the uinput tablet");
    let pens = async || {
        x.drain().await;
        std::mem::take(&mut link.recorded.lock().unwrap().kernel_pens)
    };
    let shown: Vec<_> = pens().await;
    assert_eq!(
        shown
            .iter()
            .map(|(s, x, y)| (s.eraser, s.out, *x, *y))
            .collect::<Vec<_>>(),
        [(true, false, 65535, 0), (true, true, 65535, 0),],
        "its tools came into range where the pointer is"
    );
    send(&h, &["pn,0,719,0.6,30,-20,45,1,1"], A).await;
    send(&h, &["pn,5,5,0.5,0,0,0,1,0"], Some(2)).await;
    let drawn = pens().await;
    assert_eq!(drawn.len(), 1, "one pen at a time: {drawn:?}");
    let (s, x_axis, y_axis) = drawn[0];
    assert_eq!((x_axis, y_axis), (0, 65535), "over the whole screen");
    assert_eq!(
        (s.pen, s.contact, s.pressure, s.tilt, s.barrel),
        (0, true, 0.6, (30.0, -20.0), 2),
        "the one tool, its first barrel button the X driver's right button"
    );
    assert_eq!(
        link.recorded.lock().unwrap().kernel_spans,
        1,
        "the tablet spans the screen as the pen comes into range"
    );

    link.switched_off.store(true, Ordering::Relaxed);
    x.call(|s| {
        let link = s.link().clone();
        s.pen.devices_changed(&*link)
    })
    .await;
    assert!(
        pens().await.iter().map(|(s, ..)| s.out).eq([true]),
        "a server that switched the tablet off loses the pen at once"
    );
    send(&h, &["pn,7,8,0.6,0,0,0,1,1", "pn,7,9,0,0,0,0,0,0"], A).await;
    assert!(pens().await.is_empty(), "nothing more of the stroke");
    {
        let mut r = link.recorded.lock().unwrap();
        assert!(
            !r.buttons.iter().any(|b| b.1),
            "nor a press: {:?}",
            r.buttons
        );
        assert_eq!(
            r.motions,
            [(7, 8, false), (7, 9, false)],
            "it moves as the mouse"
        );
        r.buttons.clear();
    }
    send(&h, &["pn,7,9,0.6,0,0,0,1,0", "pn,7,9,0,0,0,0,0,0"], A).await;
    assert!(
        pens().await.is_empty(),
        "the tablet is another server's to read"
    );
    assert_eq!(
        link.recorded.lock().unwrap().buttons,
        [(1, true), (1, false)],
        "the next stroke is the mouse's"
    );
    link.switched_off.store(false, Ordering::Relaxed);
    send(&h, &["pn,7,9,0.6,0,0,0,1,0"], A).await;
    assert_eq!(pens().await.len(), 1, "and the tablet's once it is back on");

    h.release_conn(A.unwrap());
    let left = pens().await;
    assert!(
        left.len() == 1 && left[0].0.out,
        "and leaves with its page: {left:?}"
    );
    assert!(
        link.recorded.lock().unwrap().pens.is_empty(),
        "nothing over XTEST"
    );

    let (server, events) = std::sync::mpsc::channel();
    let link = FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]);
    *link.events.lock().unwrap() = Some(events);
    let (h, _) = x11(Arc::new(link));
    let x = h.x().unwrap();
    let on = x.device_switched_on();
    tokio::pin!(on);
    server.send(LinkEvent::Devices { enabled: false }).unwrap();
    let early = tokio::time::timeout(Duration::from_millis(200), on.as_mut()).await;
    assert!(
        early.is_err(),
        "a device that went is no reason to offer a tablet again"
    );
    server.send(LinkEvent::Devices { enabled: true }).unwrap();
    assert!(on.await, "one switched on is");
    drop(server);
    assert!(
        !x.device_switched_on().await,
        "the wait ends with the connection"
    );

    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _) = x11(link);
    assert!(
        !h.x().unwrap().may_adopt_kernel_pen().await,
        "an Xvfb is offered no tablet"
    );
}

/// A page's fingers on a host that takes contacts: every finger in one message, each where its
/// display is on the desktop whatever size its stream has, and gone with the page.
#[tokio::test]
async fn fingers() {
    use super::touch::{Contact, TouchPanel, pointer};

    #[derive(Clone, Default)]
    struct Screen(Arc<Mutex<Vec<Vec<Contact>>>>);
    impl TouchPanel for Screen {
        fn inject(&mut self, frame: &[Contact]) -> Result<(), String> {
            self.0.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }
    const DOWN: u32 = pointer::INRANGE | pointer::INCONTACT | pointer::DOWN;
    const UPDATE: u32 = pointer::INRANGE | pointer::INCONTACT | pointer::UPDATE;

    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, rec) = x11(link.clone());
    assert!(!h.touch_available(), "an X server has no such screen");
    send(&h, &["tc,0,0,5,5,1"], A).await;
    let screen = Screen::default();
    assert!(h.x().unwrap().adopt_touch(screen.clone()).await);
    assert!(h.touch_available());
    /// Contacts as their number, flags, and position.
    type Frame = Vec<(u32, u32, (i32, i32))>;
    // The keep-alive's frames, which come when they are due, are left out.
    let seen = || -> Vec<Frame> {
        let frames = std::mem::take(&mut *screen.0.lock().unwrap());
        let mut seen: Vec<Vec<_>> = Vec::new();
        for frame in frames {
            let frame: Vec<_> = frame
                .iter()
                .map(|c| (c.id, c.pointer_flags, c.at))
                .collect();
            let still = frame.iter().all(|c| c.1 == UPDATE);
            let before = seen
                .last()
                .map(|f: &Vec<_>| f.iter().map(|c: &(u32, u32, _)| c.2));
            if !(still && before.is_some_and(|b| b.eq(frame.iter().map(|c| c.2)))) {
                seen.push(frame);
            }
        }
        seen
    };

    send(&h, &["tc,0,0,100,50,-7,300,60,2"], A).await;
    assert_eq!(seen(), [[(0, DOWN, (100, 50)), (1, DOWN, (300, 60))]]);
    let broken = [
        "tc",
        "tc,",
        "tc,0",
        "tc,x,0,1,1,3",
        "tc,0,0,1,3",
        "tc,0,0,1,1,",
        "tc,0,0,nan,1,3",
    ];
    send(&h, &broken, A).await;
    send(&h, &["tc,0,1"], A).await;
    assert!(
        seen().iter().flatten().all(|c| c.1 == UPDATE),
        "a message that is not whole, or that a later one overtook, lifts nothing"
    );
    send(&h, &["tc,1,0,101,50,4"], A).await;
    let end = pointer::UP | pointer::CANCELED;
    assert_eq!(
        seen().last().unwrap(),
        &[(0, UPDATE, (101, 50)), (1, end, (300, 60))]
    );
    h.release_conn(A.unwrap());
    settle(&h).await;
    assert_eq!(seen().last().unwrap(), &[(0, end, (101, 50))]);

    rec.layouts.lock().unwrap().extend([
        (
            "primary".to_string(),
            Rect {
                x: 0,
                y: 0,
                w: 2560,
                h: 1440,
            },
        ),
        (
            "display2".to_string(),
            Rect {
                x: -1920,
                y: 200,
                w: 1920,
                h: 1080,
            },
        ),
    ]);
    *rec.native_scale.lock().unwrap() = Some((1.5, 1.5));
    h.on_message("tc,0,0,100,50,1", "display2", Some(2)).await;
    settle(&h).await;
    assert_eq!(
        seen(),
        [[(0, DOWN, (-1770, 275))]],
        "a stream of 1280x720 of a monitor of 1920x1080 left of the primary"
    );
    h.release_mouse_buttons().await;
    settle(&h).await;
    assert_eq!(seen().last().unwrap(), &[(0, end, (-1770, 275))]);

    let viewer = Sender {
        role: Some(Role::Viewer),
        ..Default::default()
    };
    *rec.sender.lock().unwrap() = viewer;
    send(&h, &["tc,0,0,1,1,1"], Some(3)).await;
    assert!(seen().is_empty(), "a viewer has no fingers here");
}

/// A touchpad's scroll as a finger's.
#[tokio::test]
async fn finger_scroll() {
    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    let finger = |s: &FakeSeat| s.finger.lock().unwrap().clone();
    assert!(
        h.finger_scroll_available(),
        "a Wayland session with the injection takes a finger's scroll"
    );
    send(&h, &["sf,1.5,-2.25", "sfe"], A).await;
    assert_eq!(
        finger(&seat),
        [Some((1.5, -2.25)), None],
        "the travel and the lift reach the seat"
    );
    seat.finger.lock().unwrap().clear();
    send(&h, &["sf,1e9,-1e9"], A).await;
    assert_eq!(
        finger(&seat),
        [Some((FINGER_SCROLL_MAX_PX, -FINGER_SCROLL_MAX_PX))],
        "a travel past the bound is held to it"
    );
    seat.finger.lock().unwrap().clear();
    send(&h, &["sf,nan,1", "sf,inf,1", "sf,x,1", "sf,1"], A).await;
    assert!(
        finger(&seat).is_empty(),
        "a travel that is not two finite numbers is dropped"
    );

    h.state.lock().keyboard_busy = true;
    h.on_message("sf,4,0", "primary", A).await;
    h.on_message("sfe", "primary", A).await;
    let queued: Vec<Option<(f64, f64)>> = h
        .state
        .lock()
        .wl_queue
        .iter()
        .map(|item| match item {
            KeyItem::FingerScroll(delta) => *delta,
            _ => panic!("only the scroll is queued"),
        })
        .collect();
    assert_eq!(
        queued,
        [Some((4.0, 0.0)), None],
        "behind a key the keyboard worker has yet to type, both wait their turn there"
    );
    assert!(finger(&seat).is_empty());
    h.state.lock().keyboard_busy = false;
    h.start_tasks();
    settle(&h).await;
    assert_eq!(
        finger(&seat),
        [Some((4.0, 0.0)), None],
        "and the worker gives them to the seat in order"
    );
    h.disconnect().await;

    let (x, _) = dispatcher(InputConfig::default(), Some(seat.clone()));
    seat.finger.lock().unwrap().clear();
    send(&x, &["sf,1,1", "sfe"], A).await;
    assert!(
        !x.finger_scroll_available() && finger(&seat).is_empty(),
        "X11 takes no finger's scroll"
    );
}

/// A touchpad's scroll on a wheel that takes less than a notch: 100 pixels a notch on a desktop at
/// 96 DPI and the less of it the denser the desktop, both axes, and nothing of it lost.
#[tokio::test]
async fn a_finger_turns_a_fine_wheel_by_fractions() {
    let link = Arc::new(FakeLink {
        fine_wheel: true,
        ..FakeLink::new(HashMap::new(), Vec::new())
    });
    let (h, _) = x11(link.clone());
    assert!(h.finger_scroll_available(), "the page is told to send it");
    let wheels = async |messages: &[&str]| {
        send(&h, messages, A).await;
        h.x().unwrap().call(|_| ()).await;
        std::mem::take(&mut link.recorded.lock().unwrap().wheels)
    };
    assert_eq!(
        wheels(&["sf,50,100", "sfe"]).await,
        [(true, 60), (false, -120)],
        "right is right, and down is a wheel turned toward the user"
    );
    let small = wheels(&["sf,0,-0.625"; 80]).await;
    assert!(small.iter().all(|(horizontal, _)| !horizontal));
    assert_eq!(small.iter().map(|(_, delta)| delta).sum::<i32>(), 60);
    h.set_system_dpi(192.0);
    assert_eq!(wheels(&["sf,0,100"]).await, [(false, -60)]);
}

/// A click sent right behind a key waits for the keyboard worker, as a scroll does, so a
/// Ctrl-click's press lands with its Control down and before Control's release.
#[tokio::test]
async fn a_click_waits_behind_queued_keys() {
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let (h, _) = wayland(seat.clone(), false);
    for msg in [
        format!("kd,{CONTROL_L}"),
        "m,1,1,1,0,1".into(),
        format!("ku,{CONTROL_L}"),
        "m,1,1,0,0,2".into(),
    ] {
        h.on_message(&msg, "primary", A).await;
    }
    let queued: Vec<(&str, u32, u32)> = h
        .state
        .lock()
        .wl_queue
        .iter()
        .map(|item| match item {
            KeyItem::Kd(keysym) => ("kd", *keysym, 1),
            KeyItem::Ku(keysym) => ("ku", *keysym, 0),
            KeyItem::Button(_, button, state) => ("button", *button, *state),
            _ => panic!("only the keys and the buttons are queued"),
        })
        .collect();
    assert_eq!(
        queued,
        [
            ("kd", CONTROL_L, 1),
            ("button", 272, 1),
            ("ku", CONTROL_L, 0),
            ("button", 272, 0)
        ],
        "the buttons wait in order between the keys"
    );
    assert!(seat.buttons.lock().unwrap().is_empty());
    h.start_tasks();
    settle(&h).await;
    assert_eq!(
        *seat.buttons.lock().unwrap(),
        [(272, 1), (272, 0)],
        "and the worker gives them to the seat"
    );
    assert!(
        seat.pressed().is_empty(),
        "with Control released after them"
    );
    h.disconnect().await;
}

/// A pinch reaches the session as Control, a wheel click and Control's release, back to back,
/// once per step. The keyboard worker runs on a thread of its own, so however the two
/// interleave, every click reaches the seat with Control down: one that overtakes the key is a
/// plain scroll to the application. Each step drains before the next, as a pinch's do between
/// touch events; a flood would only overflow the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wheel_click_behind_control_reaches_the_seat_with_control_down() {
    const STEPS: usize = 2000;
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    h.on_message(&format!("kd,{CONTROL_L}"), "primary", A).await;
    settle(&h).await;
    let control = seat.pressed();
    assert_eq!(control.len(), 1, "Control is one key on the seat");
    h.on_message(&format!("ku,{CONTROL_L}"), "primary", A).await;
    settle(&h).await;
    let mut number = 0;
    for step in 0..STEPS {
        h.on_message(&format!("kd,{CONTROL_L}"), "primary", A).await;
        for mask in [0, 16, 0] {
            number += 1;
            h.on_message(&format!("m2,0,0,{mask},1,{number}"), "primary", A)
                .await;
        }
        h.on_message(&format!("ku,{CONTROL_L}"), "primary", A).await;
        settle(&h).await;
        assert!(
            seat.pressed().is_empty(),
            "Control is released after step {step}"
        );
    }
    let held = seat.scroll_held.lock().unwrap().clone();
    assert_eq!(held.len(), STEPS, "every click reaches the seat");
    let bare = held
        .iter()
        .filter(|keys| !keys.contains(&control[0]))
        .count();
    assert_eq!(
        bare, 0,
        "{bare} of {STEPS} clicks reached the seat with Control up"
    );
    h.disconnect().await;
}

/// A drag begun behind a key the keyboard worker has yet to type still starts where it was
/// pressed: its motion goes to the seat at once, so the held press goes back there.
#[tokio::test]
async fn a_drag_behind_queued_keys_keeps_its_press_position() {
    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    h.state.lock().keyboard_busy = true;
    for msg in ["m,100,100,1,0,1", "m,400,400,1,0,2", "m,400,400,0,0,3"] {
        h.on_message(msg, "primary", A).await;
    }
    assert!(seat.buttons.lock().unwrap().is_empty(), "both buttons wait");
    h.state.lock().keyboard_busy = false;
    h.start_tasks();
    settle(&h).await;
    assert_eq!(*seat.buttons.lock().unwrap(), [(272, 1), (272, 0)]);
    let moves: Vec<(f64, f64)> = seat
        .moves
        .lock()
        .unwrap()
        .iter()
        .map(|(_, x, y)| (*x, *y))
        .collect();
    assert_eq!(
        moves,
        [
            (100.0, 100.0),
            (400.0, 400.0),
            (400.0, 400.0),
            (100.0, 100.0),
            (400.0, 400.0)
        ],
        "the press goes back to 100,100 and returns; the release is where the pointer is"
    );
    h.disconnect().await;
}

/// A release still queued behind a key when the handler goes reaches the seat first.
#[tokio::test]
async fn disconnect_lets_a_queued_release_out() {
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    send(&h, &["m,1,1,1,0,1"], A).await;
    h.state.lock().keyboard_busy = true;
    h.disconnect().await;
    assert_eq!(*seat.buttons.lock().unwrap(), [(272, 1), (272, 0)]);
}

/// Three unbound letters cost the runtime nothing but the binds.
#[tokio::test]
async fn ime_binds_keep_the_runtime_free() {
    let modmap = vec![50, 62, 66, 37, 105, 64, 108, 77, 133, 134, 92];
    let bound: HashMap<u8, Vec<u32>> = (38u8..64)
        .map(|kc| (kc, vec![0x61 + u32::from(kc) - 38]))
        .collect();
    let link = Arc::new(FakeLink::new(bound, modmap));
    let (h, _) = x11(link.clone());
    const HANGUL: [u32; 3] = [0x100D55C, 0x100AD6D, 0x100C5B4];
    let ticks = Arc::new(Mutex::new(Vec::new()));
    let t = ticks.clone();
    let ticker = tokio::spawn(async move {
        loop {
            t.lock().unwrap().push(Instant::now());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let start = Instant::now();
    for ks in HANGUL {
        h.send_keypress(ks, true, None).await;
        h.send_keypress(ks, false, None).await;
    }
    let took = start.elapsed();
    ticker.abort();
    let end = start + took;
    let mut points = vec![start];
    points.extend(
        ticks
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|t| *t >= start),
    );
    points.push(end);
    let gap = points
        .windows(2)
        .map(|w| w[1].saturating_duration_since(w[0]))
        .max()
        .unwrap();
    let typed = link.typed();
    assert_eq!(typed, HANGUL, "three unbound letters are typed whole");
    assert!(
        took >= super::x11_keyboard::BIND_SETTLE.mul_f64(2.7),
        "each waits out its bind's settle: {took:?}"
    );
    assert!(
        gap < Duration::from_millis(22),
        "with the runtime free throughout: longest gap {gap:?}"
    );
}

/// Where the link holds signs, a digit is down as long as the page's key is, through a Shift that
/// comes and goes, and goes up with a page that leaves. A sign that wants Shift is typed whole.
#[tokio::test]
async fn a_digit_is_held_where_the_link_holds_signs() {
    let link = Arc::new(FakeLink {
        holds_signs: true,
        ..FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108])
    });
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    let shift = [format!("kd,{SHIFT_L}"), format!("ku,{SHIFT_L}")];
    send(&h, &["kd,49", &shift[0], &shift[1]], A).await;
    assert_eq!(link.presses(), [(10, true), (50, true), (50, false)]);
    send(&h, &["ku,49"], A).await;
    assert_eq!(link.presses().last(), Some(&(10, false)));

    link.clear();
    send(&h, &["kd,49", "kr"], A).await;
    let ups = |link: &FakeLink| link.presses().contains(&(10, false));
    assert!(ups(&link), "a page that leaves lets go of it");

    link.clear();
    send(&h, &["kd,33"], A).await;
    assert_eq!(
        link.presses(),
        [(50, true), (10, true), (10, false), (50, false)],
        "the sign above it"
    );
}

/// A letter outside Latin-1 goes down with the Shift that its key has it at, as one of Latin-1
/// does: the page keeps Caps Lock to itself and names the capital.
#[tokio::test]
async fn a_letter_outside_latin_1_takes_the_shift_of_its_level() {
    let (small, capital) = (0x6C6, 0x6E6);
    let mut keymap = us_core_keymap();
    keymap.insert(38, vec![small, capital]);
    let link = Arc::new(FakeLink::new(keymap, vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    let key = |verb: &str, keysym: u32| format!("{verb},{keysym}");
    send(&h, &[&key("kd", capital), &key("ku", capital)], A).await;
    assert_eq!(
        link.presses(),
        [(50, true), (38, true), (38, false), (50, false)],
        "the capital without a Shift at the page"
    );

    link.clear();
    send(&h, &[&key("kd", SHIFT_L), &key("kd", small)], A).await;
    assert_eq!(
        link.presses(),
        [(50, true), (50, false), (38, true), (50, true)],
        "the small one with it"
    );
}

/// A chord on a sign goes down with the Shift that its key has it at, or it would be the shortcut
/// of the digit below. A Shift of the client's stays down, and whichever key is let go first, none
/// stays held. A digit goes as its key alone, on a layout that has it with Shift too.
#[tokio::test]
async fn a_chord_on_a_sign_takes_the_shift_of_its_level() {
    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    let (ctrl, no_ctrl) = (format!("kd,{CONTROL_L}"), format!("ku,{CONTROL_L}"));
    let (shift, no_shift) = (format!("kd,{SHIFT_L}"), format!("ku,{SHIFT_L}"));
    let (c, s, one) = (37, 50, 10);
    for (messages, typed) in [
        (
            vec![&*ctrl, "kd,33", "ku,33", &no_ctrl],
            vec![
                (c, true),
                (s, true),
                (one, true),
                (one, false),
                (s, false),
                (c, false),
            ],
        ),
        (
            vec![&*ctrl, "kd,33", &no_ctrl, "ku,33"],
            vec![
                (c, true),
                (s, true),
                (one, true),
                (c, false),
                (one, false),
                (s, false),
            ],
        ),
        (
            vec![&*ctrl, "kd,49", "ku,49", &no_ctrl],
            vec![(c, true), (one, true), (one, false), (c, false)],
        ),
        (
            vec![&*ctrl, &shift, "kd,33", "ku,33", &no_shift, &no_ctrl],
            vec![
                (c, true),
                (s, true),
                (one, true),
                (one, false),
                (s, false),
                (c, false),
            ],
        ),
    ] {
        link.clear();
        send(&h, &messages, A).await;
        assert_eq!(link.presses(), typed, "{messages:?}");
    }

    let mut french = us_core_keymap();
    french.insert(10, vec![0x26, 0x31]);
    let link = Arc::new(FakeLink::new(french, vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    for messages in [
        [&*ctrl, "kd,49", "ku,49", &no_ctrl],
        [&*ctrl, "kd,38", "ku,38", &no_ctrl],
    ] {
        link.clear();
        send(&h, &messages, A).await;
        assert_eq!(
            link.presses(),
            [(c, true), (one, true), (one, false), (c, false)],
            "{messages:?}"
        );
    }
}

/// The Cyrillic chord translation, atomic keys, and the Alt+Arrow mouse buttons on X11.
#[tokio::test]
async fn x11_key_classification() {
    let link = Arc::new(FakeLink::new(us_core_keymap(), vec![50, 62, 37, 108]));
    let (h, _) = x11(link.clone());
    h.state.lock().key_repeat_enabled = false;
    send(
        &h,
        &[
            &format!("kd,{CONTROL_L}"),
            "kd,1747",
            "ku,1747",
            &format!("ku,{CONTROL_L}"),
        ],
        A,
    )
    .await;
    assert_eq!(
        link.presses(),
        [(37, true), (54, true), (54, false), (37, false)],
        "Ctrl+Cyrillic_es reaches the application as Ctrl+c"
    );

    link.clear();
    send(&h, &["kd,49"], A).await;
    assert_eq!(
        link.presses(),
        [(10, true), (10, false)],
        "a digit is typed whole"
    );
    assert!(h.state.lock().atomically_typed_keys.contains(&0x31));
    send(&h, &["ku,49"], A).await;
    assert_eq!(link.presses().len(), 2, "and its release injects nothing");
    assert!(!h.state.lock().atomically_typed_keys.contains(&0x31));

    link.clear();
    send(&h, &["m,1,1,16,0"], A).await;
    assert_eq!(
        link.presses(),
        [(64, true), (114, true), (114, false), (64, false)],
        "the forward button is Alt+Right, whole"
    );
}

/// The gates in front of the handler, and what the handler hands on.
#[tokio::test]
async fn receive_gates_and_verbs() {
    let pads = Arc::new(Pads::default());
    let rec = Arc::new(Rec::default());
    let seat = Arc::new(FakeSeat::new(""));
    let cfg = InputConfig {
        is_wayland: true,
        command_enabled: false,
        ..Default::default()
    };
    let h = Dispatcher::new(
        cfg,
        rec.clone(),
        pads.clone(),
        rec.clone(),
        Some(seat),
        None,
        Arc::new(crate::session_screens::AppsRunner::default()),
    );
    set_topology(&h, false);

    *rec.sender.lock().unwrap() = Sender {
        role: Some(Role::Viewer),
        ..Default::default()
    };
    assert_eq!(
        h.on_message("kd,97", "primary", A).await,
        Admission::UnauthorizedViewer
    );
    assert!(
        h.state.lock().pressed_keys.is_empty(),
        "a refused key is not tracked"
    );
    assert_eq!(
        h.on_message("kr", "primary", A).await,
        Admission::DroppedSilently
    );
    assert_eq!(
        h.on_message("SETTINGS,{}", "primary", A).await,
        Admission::Allowed
    );
    assert!(
        rec.calls().is_empty(),
        "a viewer's settings never reach the display"
    );
    assert_eq!(
        h.on_message("js,b,0,1,1", "primary", A).await,
        Admission::GamepadSlot,
        "a viewer without a slot drives none"
    );
    *rec.sender.lock().unwrap() = Sender {
        role: Some(Role::Viewer),
        slot: Some(serde_json::json!(1)),
        ..Default::default()
    };
    assert_eq!(
        h.on_message("js,b,0,1,1", "primary", A).await,
        Admission::Allowed
    );
    assert_eq!(
        *pads.0.lock().unwrap(),
        ["js,b,0,1,1"],
        "the slots get the message whole"
    );

    *rec.sender.lock().unwrap() = Sender {
        role: Some(Role::Controller),
        input_authorized: true,
        ..Default::default()
    };
    for msg in [
        "r,1920x1080",
        "r,bad",
        "s,1.5",
        "s,1.5.0",
        "vb,4000",
        "vb,-1",
        "ab,128",
        "_arg_fps,60",
        "_arg_fps,inf",
        "_f,59",
        "_l,12",
        "_rc,crf",
        "_rc,nope",
        "_crf,25",
        "_crf,99",
        "SETTINGS,{\"a\":1,\"b\":2}",
        "SET_NATIVE_CURSOR_RENDERING,true",
        "p,0",
        "REQUEST_KEYFRAME",
        "vnc",
        "vp,1,2,1.5,1.5",
        "_stats_video,a,b",
        "pong",
        "cmd,true",
    ] {
        h.on_message(msg, "primary", A).await;
    }
    assert_eq!(
        rec.calls(),
        [
            "resize 1920x1080 primary",
            "scale 1.5 primary",
            "vb 4000 primary",
            "ab 128",
            "fps 60 primary",
            "client_fps 59",
            "client_latency 12",
            "rc crf primary",
            "crf 25 primary",
            "settings {\"a\":1,\"b\":2} primary",
            "visible true",
            "visible false",
            "keyframe primary",
            "connect",
            "box primary 1 2 1.5 1.5",
            "_stats_video a,b",
        ],
        "every verb reaches its callback, and a value out of bounds does not"
    );
    assert!(
        rec.sent.lock().unwrap().is_empty(),
        "cmd stays off while command_enabled is off"
    );

    for extreme in [
        "m,99999999999,-99999999999,0,0",
        "m2,99999999999,-99999999999,0,0",
        "kd,-1",
        "kd,99999999999",
        "kd,4294967295",
        "ku,4294967295",
    ] {
        h.on_message(extreme, "primary", A).await;
    }
    for malformed in [
        "kd", "kd,x", "ku,", "m", "m,1", "p", "_f", "_crf,x", "co", "co,", "vp,1", "s", "r", "",
        ",",
    ] {
        h.on_message(malformed, "primary", A).await;
    }
}

/// A key the seat cannot place, under a nested compositor, rides the virtual keyboard's batch;
/// a compositor without the protocol is left alone on a cooldown.
#[tokio::test]
async fn nested_compositor_routes_text_to_the_virtual_keyboard() {
    let us = keymap_text("us");
    assert!(!us.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&us));
    let (h, _) = wayland(seat.clone(), true);
    h.start_tasks();
    let hangul = 0x0100_D55Cu32;
    send(
        &h,
        &[
            &format!("kd,{hangul}"),
            &format!("ku,{hangul}"),
            "co,end,ok",
        ],
        A,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        *seat.typed.lock().unwrap(),
        [vec![hangul, 0x6F, 0x6B]],
        "one batch, in order, for the two commits"
    );
    assert!(
        seat.injected().is_empty(),
        "and nothing on the seat, whose overlay the session never sees"
    );

    send(&h, &["kd,97", "ku,97"], A).await;
    assert_eq!(
        seat.injected().len(),
        2,
        "a key the base layout carries stays on the seat"
    );

    *seat.typer_unavailable.lock().unwrap() = true;
    send(&h, &["co,end,x"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        h.state.lock().wl_typer_retry_at.is_some(),
        "a compositor without the protocol is re-probed on a cooldown"
    );
    h.disconnect().await;
}

/// Wait, five seconds at most, for `done` to hold; a loaded machine may take longer than any
/// fixed pause to dispatch.
async fn until(done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// On a host whose keymap can be set, text the seat cannot place goes to the host whole, as
/// keys in order with the ones around it, ahead of KWin's fake input and the paste; on one
/// whose keymap cannot, the ladder goes on as before.
#[tokio::test]
async fn text_a_host_types_through_its_keymap_goes_there_before_the_other_ways() {
    let ch = keymap_text("ch");
    assert!(!ch.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&ch));
    *seat.typer_unavailable.lock().unwrap() = true;
    *seat.fake_input.lock().unwrap() = Some(Vec::new());
    *seat.host_text.lock().unwrap() = Some(Vec::new());
    let (h, _) = wayland(seat.clone(), true);
    h.start_tasks();
    send(&h, &["co,end,äé無🤷"], A).await;
    until(|| {
        seat.host_text
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    })
    .await;
    assert_eq!(
        *seat.host_text.lock().unwrap(),
        Some(vec!["äé無🤷".to_string()])
    );
    assert_eq!(*seat.fake_input.lock().unwrap(), Some(Vec::new()));

    *seat.host_text.lock().unwrap() = None;
    send(&h, &["co,end,äé"], A).await;
    until(|| {
        seat.fake_input
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    })
    .await;
    assert_eq!(
        *seat.fake_input.lock().unwrap(),
        Some(vec![vec![0xE4, 0xE9]]),
        "a host that takes no text leaves it to the fake input"
    );
    h.disconnect().await;
}

/// The keys pressed on the seat, by keycode, since the last look.
fn seat_presses(seat: &FakeSeat) -> Vec<u32> {
    let keys = seat
        .injected()
        .into_iter()
        .filter(|(_, state)| *state == 1)
        .map(|(kc, _)| kc)
        .collect();
    seat.clear();
    keys
}

/// On a host that keys pass to, what its layout has a key for goes on that key, what it has
/// none for goes as text, and a chord on such a character is left out rather than typed
/// without its modifier.
#[tokio::test]
async fn on_a_host_a_character_its_layout_lacks_goes_as_text_and_a_chord_on_one_is_left_out() {
    let seat = Arc::new(FakeSeat::host("de"));
    *seat.host_text.lock().unwrap() = Some(Vec::new());
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    send(&h, &["kd,64", "ku,64"], A).await;
    assert_eq!(
        seat_presses(&seat),
        [108, 24],
        "@ is AltGr on the right Alt key and Q on a German host"
    );
    send(&h, &["kd,16803301", "ku,16803301"], A).await;
    send(&h, &["kd,97", "ku,97"], A).await;
    until(|| {
        seat.host_text
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    })
    .await;
    assert_eq!(
        *seat.host_text.lock().unwrap(),
        Some(vec!["日".to_string()])
    );
    assert_eq!(seat_presses(&seat), [38], "the a after it, on its key");
    send(
        &h,
        &[
            &format!("kd,{CONTROL_L}"),
            "kd,16803301",
            "ku,16803301",
            &format!("ku,{CONTROL_L}"),
        ],
        A,
    )
    .await;
    assert_eq!(seat_presses(&seat), [37], "Ctrl alone");
    assert_eq!(
        *seat.host_text.lock().unwrap(),
        Some(vec!["日".to_string()])
    );
    h.disconnect().await;
}

/// A chord on a letter the host's active layout lacks goes on the key another of its layouts
/// has it on: Ctrl+C on a Russian layout beside a US one is Ctrl and the US C key, whether the
/// client sends c or the Cyrillic letter on that key. A chord is never spelled with a dead key.
#[tokio::test]
async fn on_a_host_a_chord_takes_a_key_of_any_of_its_layouts_and_never_a_dead_key() {
    let seat = Arc::new(FakeSeat::host("us,ru"));
    seat.switch_host(&keymap_text("us,ru"), 1);
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    let ctrl = |key: &str| {
        [
            format!("kd,{CONTROL_L}"),
            format!("kd,{key}"),
            format!("ku,{key}"),
            format!("ku,{CONTROL_L}"),
        ]
    };
    let chord = ctrl("99");
    send(&h, &chord.each_ref().map(String::as_str), A).await;
    assert_eq!(seat_presses(&seat), [37, 54], "Ctrl and the US C key");
    let chord = ctrl("1747");
    send(&h, &chord.each_ref().map(String::as_str), A).await;
    assert_eq!(
        seat_presses(&seat),
        [37, 54],
        "Ctrl and the key of the Cyrillic es"
    );
    seat.switch_host(&keymap_text("de"), 0);
    let chord = ctrl("94");
    send(&h, &chord.each_ref().map(String::as_str), A).await;
    assert_eq!(seat_presses(&seat), [37], "Ctrl alone, no dead circumflex");
    h.disconnect().await;
}

/// On a host none of whose layouts has Latin letters, a chord on a letter goes on the key a US
/// keyboard has it on, where the user of a Russian keyboard presses it: Ctrl+C is Ctrl and the
/// C key, whether the client sends c or the Cyrillic letter on that key.
#[tokio::test]
async fn on_a_host_with_no_latin_layout_a_chord_on_a_letter_takes_its_us_key() {
    let seat = Arc::new(FakeSeat::host("ru"));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    let ctrl = |key: &str| {
        [
            format!("kd,{CONTROL_L}"),
            format!("kd,{key}"),
            format!("ku,{key}"),
            format!("ku,{CONTROL_L}"),
        ]
    };
    let chord = ctrl("99");
    send(&h, &chord.each_ref().map(String::as_str), A).await;
    assert_eq!(seat_presses(&seat), [37, 54], "Ctrl and the C key");
    let chord = ctrl("1747");
    send(&h, &chord.each_ref().map(String::as_str), A).await;
    assert_eq!(seat_presses(&seat), [37, 54], "Ctrl and the key of the es");
    h.disconnect().await;
}

/// A key held while the host switches layouts goes up on the key it went down on, and the
/// next one is placed on the layout switched to.
#[tokio::test]
async fn a_key_held_across_a_host_layout_switch_is_released_where_it_was_pressed() {
    let seat = Arc::new(FakeSeat::host("fr"));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    send(&h, &["kd,33"], A).await;
    assert_eq!(seat_presses(&seat), [61]);
    seat.switch_host(&keymap_text("us"), 0);
    send(&h, &["ku,33"], A).await;
    assert_eq!(seat.injected(), [(61, 0)]);
    seat.clear();
    send(&h, &["kd,33", "ku,33"], A).await;
    assert_eq!(seat_presses(&seat), [50, 10]);
    h.disconnect().await;
}

/// A letter past ASCII that the host's layout has goes down and up on its key, as a letter of
/// ASCII does, also where the programs run under a compositor of their own, which a captured
/// host is.
#[tokio::test]
async fn on_a_host_an_accented_letters_key_goes_up_again() {
    for separate in [false, true] {
        let seat = Arc::new(FakeSeat::host("fr"));
        let (h, _) = wayland(seat.clone(), separate);
        h.start_tasks();
        send(&h, &["kd,233", "ku,233"], A).await;
        assert_eq!(seat.injected(), [(11, 1), (11, 0)], "separate: {separate}");
        h.disconnect().await;
    }
}

/// The accent a dead key shows before its letter is typed on a host as that dead key twice, so
/// the BackSpace the client sends next takes the accent and not the letter before it, and the
/// letter after it is spelled with the same dead key.
#[tokio::test]
async fn on_a_host_the_preview_of_a_dead_key_is_typed_and_taken_back() {
    let seat = Arc::new(FakeSeat::host("de"));
    let (h, _) = wayland(seat.clone(), true);
    h.start_tasks();
    for message in [
        "kd,180", "ku,180", "kd,65288", "ku,65288", "kd,233", "ku,233",
    ] {
        send(&h, &[message], A).await;
    }
    assert_eq!(
        seat_presses(&seat),
        [21, 21, 22, 21, 26],
        "the acute twice, BackSpace, the acute and e"
    );
    h.disconnect().await;
}

/// Text for a host that neither has its keymap set nor takes keysyms is typed on its layout's
/// keys where they spell all of it, a held Shift lifted around it, and goes on to the ways
/// after that where they do not or a Ctrl is held.
#[tokio::test]
async fn text_a_hosts_layout_spells_is_typed_on_its_keys_where_nothing_else_takes_it() {
    let seat = Arc::new(FakeSeat::host("de"));
    *seat.typer_unavailable.lock().unwrap() = true;
    let (h, _) = wayland(seat.clone(), true);
    h.start_tasks();
    let send_text = |text: &'static str| {
        let (h, seat) = (h.clone(), seat.clone());
        async move {
            seat.clear();
            send(&h, &[&format!("co,end,{text}")], A).await;
        }
    };
    let typed = |text: &'static str, events: usize| {
        let (sent, seat) = (send_text(text), seat.clone());
        async move {
            sent.await;
            until(|| seat.injected().len() >= events).await;
            seat_presses(&seat)
        }
    };
    let left = |text: &'static str| {
        let (sent, seat) = (send_text(text), seat.clone());
        async move {
            sent.await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            seat_presses(&seat)
        }
    };
    assert_eq!(typed("aé", 6).await, [38, 21, 26]);
    send(&h, &[&format!("kd,{SHIFT_L}")], A).await;
    assert_eq!(
        typed("a", 4).await,
        [38, 50],
        "Shift lifted, and pressed again"
    );
    send(&h, &[&format!("ku,{SHIFT_L}")], A).await;
    assert_eq!(left("a無").await, [0u32; 0], "all of a text or none of it");
    *seat.fake_input.lock().unwrap() = Some(Vec::new());
    assert_eq!(left("aé").await, [0u32; 0], "the fake input takes it");
    h.disconnect().await;
}

/// With physical keys on, a host gets nothing but its layout's keys, in a program's own
/// compositor or not: a letter its layout lacks on the key a US keyboard has it on, a Hangul
/// syllable as the keys it is made of, text the same way, and what has no key left out.
#[tokio::test]
async fn with_physical_keys_a_host_gets_keys_and_nothing_else() {
    for separate in [false, true] {
        let seat = Arc::new(FakeSeat::host("fr"));
        *seat.host_text.lock().unwrap() = Some(Vec::new());
        *seat.fake_input.lock().unwrap() = Some(Vec::new());
        let cfg = InputConfig {
            is_wayland: true,
            physical_keys: true,
            ..Default::default()
        };
        let (h, _) = dispatcher(cfg, Some(seat.clone() as Arc<dyn WaylandSeat>));
        set_topology(&h, separate);
        h.start_tasks();
        // 가, then ê, 無, and a.
        send(&h, &["kd,16821248", "ku,16821248", "kd,234", "ku,234"], A).await;
        send(&h, &["kd,16807169", "ku,16807169", "kd,97", "ku,97"], A).await;
        assert_eq!(
            seat_presses(&seat),
            [27, 45, 34, 26, 24],
            "r and k, the circumflex and e, a; separate: {separate}"
        );
        send(&h, &["co,end,가無a"], A).await;
        until(|| seat.injected().len() == 6).await;
        assert_eq!(seat_presses(&seat), [27, 45, 24], "separate: {separate}");
        assert_eq!(*seat.host_text.lock().unwrap(), Some(Vec::new()));
        assert_eq!(*seat.fake_input.lock().unwrap(), Some(Vec::new()));
        h.disconnect().await;
    }
}

/// With physical keys on, keys passing to a host are placed in the host's own keymap, with
/// nothing bound there: `!` is the French key left of the right Shift, never Shift and the key
/// that has it on the seat's US keymap.
#[tokio::test]
async fn with_physical_keys_a_hosts_keys_are_placed_in_the_hosts_keymap() {
    let seat = Arc::new(FakeSeat::host("fr"));
    seat.set_text(&keymap_text("us"));
    let cfg = InputConfig {
        is_wayland: true,
        physical_keys: true,
        ..Default::default()
    };
    let (h, _) = dispatcher(cfg, Some(seat.clone() as Arc<dyn WaylandSeat>));
    set_topology(&h, false);
    h.start_tasks();
    send(&h, &["kd,33", "ku,33"], A).await;
    assert_eq!(seat_presses(&seat), [61]);
    h.disconnect().await;
}

/// With physical keys on, a character the host's layout has no key for is typed on the keys
/// that make it on a keyboard, never as text: a Hangul syllable on the keys it is composed of,
/// a Cyrillic letter on the key it shares with a Latin one.
#[tokio::test]
async fn with_physical_keys_a_character_a_hosts_layout_lacks_goes_on_the_keys_that_make_it() {
    let seat = Arc::new(FakeSeat::host("fr"));
    seat.set_text(&keymap_text("us"));
    *seat.host_text.lock().unwrap() = Some(Vec::new());
    let cfg = InputConfig {
        is_wayland: true,
        physical_keys: true,
        ..Default::default()
    };
    let (h, _) = dispatcher(cfg, Some(seat.clone() as Arc<dyn WaylandSeat>));
    set_topology(&h, false);
    h.start_tasks();
    send(&h, &["kd,16831836", "ku,16831836"], A).await;
    assert_eq!(seat_presses(&seat), [42, 45, 39], "한 is G, K and S");
    send(&h, &["kd,1734", "ku,1734"], A).await;
    assert_eq!(seat_presses(&seat), [24], "ф is the French A key");
    assert_eq!(*seat.host_text.lock().unwrap(), Some(Vec::new()));
    h.disconnect().await;
}

/// With physical keys on, the host's keymap is left as the user set it: text goes the other
/// ways, never to the host's keymap.
#[tokio::test]
async fn with_physical_keys_text_never_changes_the_hosts_keymap() {
    let ch = keymap_text("ch");
    assert!(!ch.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&ch));
    *seat.typer_unavailable.lock().unwrap() = true;
    *seat.fake_input.lock().unwrap() = Some(Vec::new());
    *seat.host_text.lock().unwrap() = Some(Vec::new());
    let cfg = InputConfig {
        is_wayland: true,
        physical_keys: true,
        ..Default::default()
    };
    let (h, _) = dispatcher(cfg, Some(seat.clone() as Arc<dyn WaylandSeat>));
    set_topology(&h, true);
    h.start_tasks();
    send(&h, &["co,end,äé"], A).await;
    until(|| {
        seat.fake_input
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    })
    .await;
    assert_eq!(
        *seat.fake_input.lock().unwrap(),
        Some(vec![vec![0xE4, 0xE9]]),
        "the text went the other ways"
    );
    assert_eq!(*seat.host_text.lock().unwrap(), Some(Vec::new()));
    h.disconnect().await;
}

/// Without the virtual keyboard, text the seat cannot place rides KWin's fake-input keysyms
/// where the compositor offers them, spelled from its keymap where it can be, with the held
/// Shift released around them, and the clipboard paste only for what that keymap cannot spell,
/// or for all of it where the fake input is missing.
#[tokio::test]
async fn text_without_the_virtual_keyboard_rides_fake_input_before_the_paste() {
    /// Each pasted text, with how many batches the fake input had typed by then.
    struct PasteSink(Arc<std::sync::Mutex<Vec<(String, usize)>>>, Arc<FakeSeat>);
    #[async_trait::async_trait]
    impl super::ClipboardSink for PasteSink {
        async fn handle(&self, _conn: ConnId, _msg: &str) {}
        async fn paste_hold(&self, _keysym: u32) {}
        async fn paste_text(&self, text: &str, _keys: &dyn crate::clipboard::PasteKeys) -> Pasted {
            let typed = self
                .1
                .fake_input
                .lock()
                .unwrap()
                .as_ref()
                .map_or(0, Vec::len);
            self.0.lock().unwrap().push((text.to_string(), typed));
            if text == "無" {
                Pasted::Ignored
            } else {
                Pasted::Sent
            }
        }
        fn notify_app_compositor(&self) {}
    }

    let ch = keymap_text("ch");
    assert!(!ch.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&ch));
    *seat.typer_unavailable.lock().unwrap() = true;
    *seat.fake_input.lock().unwrap() = Some(Vec::new());
    let (h, _) = wayland(seat.clone(), true);
    let pasted = Arc::new(std::sync::Mutex::new(Vec::new()));
    h.set_clipboard(Arc::new(PasteSink(pasted.clone(), seat.clone())));
    h.start_tasks();
    send(&h, &["co,end,äé"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    send(&h, &["co,end,ł€"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(pasted.lock().unwrap().is_empty(), "nothing is pasted");
    for text in ["無", "漢"] {
        send(&h, &[&format!("co,end,{text}")], A).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert_eq!(
        *seat.fake_input.lock().unwrap(),
        Some(vec![
            vec![0xE4, 0xE9],
            vec![0x01B3, 0x20AC],
            vec![0x0100_7121]
        ]),
        "keysyms the keymap carries, as their legacy keysyms where one names them, and a lone \
         one it lacks where no app took its paste"
    );
    assert_eq!(
        *pasted.lock().unwrap(),
        [("無".to_string(), 2), ("漢".to_string(), 3)]
    );
    pasted.lock().unwrap().clear();

    send(&h, &["co,end,ł漢字ä"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    send(&h, &["co,end,漢ö"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        seat.fake_input
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t[3..].to_vec()),
        Some(vec![vec![0x01B3], vec![0xE4], vec![0xF6]]),
        "among several keysyms, the ones the keymap spells are typed"
    );
    assert_eq!(
        *pasted.lock().unwrap(),
        [("漢字".to_string(), 4), ("漢".to_string(), 5)],
        "and only the ones it cannot spell are pasted, each in its place"
    );
    pasted.lock().unwrap().clear();

    for text in ["ê", "^", "aÊ~漢"] {
        send(&h, &[&format!("co,end,{text}")], A).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert_eq!(
        seat.fake_input
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t[6..].to_vec()),
        Some(vec![
            vec![0xFE52, 0x65],
            vec![0xFE52, 0x20],
            vec![0x61, 0xFE52, 0x45, 0xFE53, 0x20]
        ]),
        "a character the keymap has a dead key for is typed with it"
    );
    assert_eq!(*pasted.lock().unwrap(), [("漢".to_string(), 9)]);
    pasted.lock().unwrap().clear();

    send(&h, &["co,end,´"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        seat.fake_input.lock().unwrap().as_ref().map(Vec::len),
        Some(9),
        "a spacing accent the keymap has only as a dead key goes through no fake input"
    );
    assert_eq!(
        pasted
            .lock()
            .unwrap()
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>(),
        ["´"],
        "it is pasted"
    );
    pasted.lock().unwrap().clear();

    let shift = seat.pressed();
    send(&h, &["kd,65505"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let held = seat.pressed();
    assert!(held.len() > shift.len(), "Shift is held on the seat");
    send(&h, &["co,end,Äö"], A).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        seat.fake_input
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|t| t.last().cloned()),
        Some(vec![0xFFE5, 0xE4, 0xFFE5, 0xF6]),
        "a capital the keymap carries in lower case alone is its lower case under Caps Lock"
    );
    assert_eq!(
        seat.fake_input_held.lock().unwrap().last(),
        Some(&shift),
        "with the held Shift released while KWin types it"
    );
    assert_eq!(seat.pressed(), held, "and pressed again after");
    send(&h, &["ku,65505"], A).await;

    *seat.fake_input.lock().unwrap() = None;
    for text in ["ö", "ä漢", "漢ä"] {
        send(&h, &[&format!("co,end,{text}")], A).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert_eq!(
        *pasted.lock().unwrap(),
        [
            ("ö".to_string(), 0),
            ("ä漢".to_string(), 0),
            ("漢ä".to_string(), 0)
        ],
        "a compositor without it gets each batch as one paste"
    );
    h.disconnect().await;
}

/// The Wayland reset releases what is held, on the worker, behind the keys queued before it.
#[tokio::test]
async fn wayland_reset_rides_the_worker() {
    let us = keymap_text("us");
    assert!(!us.is_empty(), "the xkb data files are in the sandbox");
    let seat = Arc::new(FakeSeat::new(&us));
    let (h, _) = wayland(seat.clone(), false);
    h.start_tasks();
    h.on_message("kd,97", "primary", A).await;
    h.on_message(&format!("kd,{SHIFT_L}"), "primary", A).await;
    h.reset_keyboard().await;
    assert!(
        seat.pressed().is_empty(),
        "the seat has nothing left pressed: {:?}",
        seat.pressed()
    );
    {
        let st = h.state.lock();
        assert!(
            st.pressed_keys.is_empty() && st.active_modifiers.is_empty(),
            "and the sweep has nothing to release"
        );
    }
    h.disconnect().await;
}

/// A chord the mouse's back button synthesizes is one queue entry on Wayland.
#[tokio::test]
async fn back_button_is_one_chord_on_the_queue() {
    let seat = Arc::new(FakeSeat::new(""));
    let (h, _) = wayland(seat.clone(), false);
    h.on_message("m,1,1,8,0", "primary", A).await;
    assert_eq!(h.state.lock().wl_queue.len(), 1);
    assert!(
        matches!(h.state.lock().wl_queue.front(), Some(KeyItem::Chord(keys)) if keys.len() == 4)
    );
    h.on_message("m,1,1,8,3", "primary", A).await;
    h.on_message("m,1,1,0,3", "primary", A).await;
    h.on_message("m,1,1,16,3", "primary", A).await;
    assert_eq!(
        *seat.scrolls.lock().unwrap(),
        Vec::<(f64, f64)>::new(),
        "wheel clicks wait behind the queued chord"
    );
    assert_eq!(h.state.lock().wl_queue.len(), 2);
    h.on_message("m,1,1,32,0", "primary", A).await;
    assert!(
        matches!(
            h.state.lock().wl_queue.back(),
            Some(KeyItem::Button(_, 272, 1))
        ),
        "the eraser clicks like the pen tip, behind the chord"
    );
}

/// Against a real X server: XTEST reaches the server, an overlay bind lands, and the pointer and
/// the keymap read back. Mutates the keymap, so it wants a server of its own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a private X server on DISPLAY: it rebinds keys and switches layouts"]
async fn real_x_server_round_trip() {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    let (h, rec) = dispatcher(InputConfig::default(), None);
    h.connect().await;
    assert!(h.x().is_some(), "the handler connects");
    *rec.layouts.lock().unwrap() = layouts(&[("primary", 0, 0, 1024, 768)]);

    // A second client sees what the injection did.
    let (probe, screen) = x11rb::rust_connection::RustConnection::connect(None).unwrap();
    let root = probe.setup().roots[screen].root;
    let pointer = || {
        let p = probe.query_pointer(root).unwrap().reply().unwrap();
        (p.root_x, p.root_y)
    };
    let key_down = |kc: u8| {
        let keys = probe.query_keymap().unwrap().reply().unwrap().keys;
        keys[kc as usize / 8] & (1 << (kc % 8)) != 0
    };

    send(&h, &["m,123,234,0,0"], A).await;
    assert_eq!(
        pointer(),
        (123, 234),
        "an absolute move warps the server's pointer"
    );
    send(&h, &["m2,7,-4,0,0"], A).await;
    assert_eq!(pointer(), (130, 230), "a delta moves it by the delta");

    send(&h, &["kd,97"], A).await;
    let a = h
        .x()
        .unwrap()
        .call(|s| s.link().keysym_to_keycode(0x61))
        .await
        .unwrap();
    assert!(a != 0 && key_down(a), "a key goes down on the server");
    send(&h, &["ku,97"], A).await;
    assert!(!key_down(a), "and up");

    let hangul = 0x0100_D55Cu32;
    send(&h, &[&format!("kd,{hangul}")], A).await;
    let (kc, value) = h
        .x()
        .unwrap()
        .call(move |s| {
            let kc = s.keyboard.overlay_binding(hangul).unwrap_or(0);
            let rows = s.link().keyboard_mapping(kc, 1).unwrap();
            (kc, rows[0][0])
        })
        .await
        .unwrap();
    assert!(
        kc != 0 && value == hangul,
        "an overlay bind lands in the server's map: {kc} {value:#x}"
    );
    assert!(key_down(kc), "and its key goes down");
    send(&h, &[&format!("ku,{hangul}")], A).await;
    assert!(!key_down(kc));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let bound = h
        .x()
        .unwrap()
        .call(move |s| s.keyboard.overlay_binding(hangul))
        .await
        .unwrap();
    assert_eq!(
        bound,
        Some(kc),
        "the shim's own notify leaves the overlay alone"
    );

    send(&h, &["_pointer_echo,1"], A).await;
    assert_eq!(
        rec.echoes_to(A),
        ["pointer,primary,130.0,230.0,1,0"],
        "the pointer reader answers from the server"
    );
    h.release_conn(1);

    // A layout with a second group: the group is locked around the key and put back.
    let set = tokio::process::Command::new("setxkbmap")
        .args(["us,ru"])
        .status()
        .await
        .unwrap();
    assert!(set.success());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cyrillic_ef = 0x06C6u32;
    send(&h, &[&format!("kd,{cyrillic_ef}")], A).await;
    let (locked, carried, placed) = h
        .x()
        .unwrap()
        .call(move |s| {
            s.link().sync().unwrap();
            let placed = s.keyboard.resolve(cyrillic_ef).unwrap();
            (
                s.link().xkb_locked_group().unwrap(),
                s.keyboard.layout_carries(cyrillic_ef),
                placed,
            )
        })
        .await
        .unwrap();
    assert!(
        carried,
        "the new layout's keysyms are placed after its notify"
    );
    assert_eq!(placed.2, Some(1), "the keysym sits in the second group");
    assert_eq!(locked, 1, "its group is locked around the key");
    assert_eq!(
        placed.0, a,
        "on the same physical key as the first group's 'a'"
    );
    assert!(key_down(a));
    send(&h, &[&format!("ku,{cyrillic_ef}")], A).await;
    assert!(!key_down(a));
    tokio::time::sleep(super::x11_keyboard::GROUP_LINGER + Duration::from_millis(200)).await;
    let locked = h
        .x()
        .unwrap()
        .call(|s| s.link().xkb_locked_group().unwrap())
        .await
        .unwrap();
    assert_eq!(locked, 0, "the lock goes back once its linger ends");
    let set = tokio::process::Command::new("setxkbmap")
        .args(["us"])
        .status()
        .await
        .unwrap();
    assert!(set.success());

    assert!(
        h.current_cursor().await.is_some(),
        "the current cursor is fetched through XFixes"
    );
    assert!(
        !h.display_reads_kernel_input().await,
        "Xvfb lists no device nodes"
    );

    // A broken connection is noticed and replaced.
    let old = h.x().unwrap();
    old.abandon();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(old.broken(), "the shut socket reads as broken");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        h.x().is_some_and(|x| !x.broken()),
        "and the health tick reconnects"
    );
    send(&h, &["m,5,6,0,0"], A).await;
    assert_eq!(pointer(), (5, 6), "input flows on the new connection");
    h.disconnect().await;
}

// --- The session the applications run in ---------------------------------------------------------

/// Lay `names` out as live sockets in a fresh directory beside their lock files.
fn live_sockets(names: &[&str]) -> (Scratch, Vec<std::os::unix::net::UnixListener>) {
    let runtime = Scratch::new("appsock");
    let listeners = names
        .iter()
        .map(|name| {
            std::fs::write(runtime.path(&format!("{name}.lock")), b"").expect("lock file");
            std::os::unix::net::UnixListener::bind(runtime.path(name)).expect("bind")
        })
        .collect();
    (runtime, listeners)
}

#[test]
fn which_socket_input_and_clipboard_are_aimed_at() {
    let detect = |names: &[&str]| {
        let (runtime, _listeners) = live_sockets(names);
        detect_app_compositor_in(&runtime.text(), "wayland-1")
    };
    assert_eq!(
        detect(&["wayland-1"]),
        None,
        "a plain session keeps input on the capture compositor"
    );
    assert_eq!(
        detect(&["wayland-1", "wayland-0"]).as_deref(),
        Some("wayland-0"),
        "a nested compositor is adopted"
    );
    assert_eq!(
        detect(&["wayland-1", "wayland-0", "wayland-wm"]).as_deref(),
        Some("wayland-0"),
        "a relay socket beside a nested compositor does not hide it"
    );
    assert_eq!(
        detect(&["wayland-1", "wayland-0", "wayland-2"]),
        None,
        "two nested compositors stay ambiguous"
    );

    let (runtime, listeners) = live_sockets(&["wayland-1", "wayland-0"]);
    drop(listeners);
    assert!(runtime.path("wayland-0").exists());
    assert_eq!(
        detect_app_compositor_in(&runtime.text(), "wayland-1"),
        None,
        "a stale socket file is not adopted: a compositor that died must not take input with it"
    );
}

#[tokio::test]
async fn a_session_without_a_nested_compositor_leaves_the_users_desktop_alone() {
    let (runtime, _listeners) = live_sockets(&["wayland-1", "wayland-0"]);
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let cfg = InputConfig {
        is_wayland: true,
        wayland_socket: Some("wayland-1".into()),
        app_wayland_display: "none".into(),
        ..Default::default()
    };
    let (h, _rec) = dispatcher(cfg, Some(seat as Arc<dyn WaylandSeat>));
    assert_eq!(h.app_wayland_display_in(&runtime.text()), "wayland-1");
    assert!(!h.state.lock().app_wl_is_separate);
}

#[tokio::test]
async fn a_nested_compositor_appearing_after_startup_is_adopted_within_backoff() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct NotifySink(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl super::ClipboardSink for NotifySink {
        async fn handle(&self, _conn: ConnId, _msg: &str) {}
        async fn paste_hold(&self, _keysym: u32) {}
        async fn paste_text(&self, _text: &str, _keys: &dyn crate::clipboard::PasteKeys) -> Pasted {
            Pasted::Failed
        }
        fn notify_app_compositor(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let (runtime, mut listeners) = live_sockets(&["wayland-1"]);
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let cfg = InputConfig {
        is_wayland: true,
        wayland_socket: Some("wayland-1".into()),
        ..Default::default()
    };
    let (h, rec) = dispatcher(cfg, Some(seat as Arc<dyn WaylandSeat>));
    let notified = Arc::new(AtomicUsize::new(0));
    h.set_clipboard(Arc::new(NotifySink(notified.clone())));

    assert_eq!(h.app_wayland_display_in(&runtime.text()), "wayland-1");
    assert_eq!(
        h.state.lock().app_wl_negcache_ttl,
        Duration::from_millis(100)
    );

    // A nested compositor starts right after the first probe.
    listeners.push(
        std::os::unix::net::UnixListener::bind(runtime.path("wayland-0")).expect("bind nested"),
    );
    {
        let mut st = h.state.lock();
        st.app_wl_negcache_at = Some(Instant::now());
        st.app_wl_negcache_ttl = Duration::from_secs(10);
    }
    assert_eq!(
        h.app_wayland_display_in(&runtime.text()),
        "wayland-1",
        "an active negative cache shields back-to-back calls"
    );
    {
        let mut st = h.state.lock();
        st.app_wl_negcache_ttl = Duration::from_millis(100);
        st.app_wl_negcache_at = Some(Instant::now());
    }

    tokio::time::sleep(Duration::from_millis(130)).await;
    assert_eq!(
        h.app_wayland_display_in(&runtime.text()),
        "wayland-0",
        "the nested compositor is adopted after the initial 100 ms backoff, not 2 s later"
    );
    assert!(h.has_separate_app_compositor());
    assert_eq!(
        notified.load(Ordering::Relaxed),
        1,
        "adopting the nested compositor wakes the clipboard monitor"
    );
    assert!(
        rec.calls().contains(&"adopted wayland-0".to_string()),
        "the transport hears: {:?}",
        rec.calls()
    );

    // Repeated misses on a plain session double the negative cache up to 2 s.
    let (plain, _plain_listeners) = live_sockets(&["wayland-1"]);
    let seat2 = Arc::new(FakeSeat::new(&keymap_text("us")));
    let (h2, _) = dispatcher(
        InputConfig {
            is_wayland: true,
            wayland_socket: Some("wayland-1".into()),
            ..Default::default()
        },
        Some(seat2 as Arc<dyn WaylandSeat>),
    );
    let expected = [100, 200, 400, 800, 1600, 2000, 2000];
    for want_ms in expected {
        h2.state.lock().app_wl_negcache_at = None;
        assert_eq!(h2.app_wayland_display_in(&plain.text()), "wayland-1");
        assert_eq!(
            h2.state.lock().app_wl_negcache_ttl,
            Duration::from_millis(want_ms)
        );
    }

    // An explicitly configured display that is not live yet reports dead to the clipboard
    // monitor without dropping and repeatedly re-adopting the cached configuration.
    let seat3 = Arc::new(FakeSeat::new(&keymap_text("us")));
    let (h3, rec3) = dispatcher(
        InputConfig {
            is_wayland: true,
            app_wayland_display: plain.path("missing-wayland-0").display().to_string(),
            wayland_socket: Some("wayland-1".into()),
            ..Default::default()
        },
        Some(seat3 as Arc<dyn WaylandSeat>),
    );
    let configured = h3.app_wayland_display_in(&plain.text());
    assert!(crate::clipboard::Session::invalidate_app_display_if_dead(
        &*h3,
        &configured
    ));
    assert_eq!(h3.app_wayland_display_in(&plain.text()), configured);
    assert_eq!(
        rec3.calls()
            .iter()
            .filter(|c| c.starts_with("adopted "))
            .count(),
        1,
        "explicitly configured display is adopted once, not re-adopted on every dead check"
    );
    drop(listeners);
}

#[tokio::test]
async fn the_configured_socket_wins_and_the_session_hears() {
    let seat = Arc::new(FakeSeat::new(&keymap_text("us")));
    let cfg = InputConfig {
        is_wayland: true,
        app_wayland_display: "wayland-2".into(),
        wayland_socket: Some("wayland-1".into()),
        ..Default::default()
    };
    let (h, rec) = dispatcher(cfg, Some(seat as Arc<dyn WaylandSeat>));
    assert_eq!(h.app_wayland_display(), "wayland-2");
    assert!(h.has_separate_app_compositor());
    assert!(
        rec.calls().contains(&"adopted wayland-2".to_string()),
        "the transport hears: {:?}",
        rec.calls()
    );
}

#[test]
fn a_synced_dpi_scales_the_cursor_cap() {
    let cfg = InputConfig {
        max_cursor_size: 32,
        ..Default::default()
    };
    let (h, _) = dispatcher(cfg, None);
    assert_eq!(h.cursor_metrics(), (96.0, 32));
    h.set_system_dpi(192.0);
    assert_eq!(h.cursor_metrics(), (192.0, 64));
    assert_eq!(AppCompositor::system_dpi(&*h), 192.0);
    h.set_system_dpi(95.25);
    assert_eq!(
        h.cursor_metrics(),
        (95.25, 32),
        "a fractional host DPI does not shrink the cap"
    );
    h.set_system_dpi(96.0);
    assert_eq!(h.cursor_metrics(), (96.0, 32), "and comes back");
}

#[test]
fn display_names_resolve_to_sockets() {
    use crate::clipboard::x11::display_live;
    use crate::input::x11_link::x_display_socket;
    for (name, want) in [
        (":0", "/tmp/.X11-unix/X0"),
        (":12.1", "/tmp/.X11-unix/X12"),
        ("unix:3", "/tmp/.X11-unix/X3"),
        ("unix:3.0", "/tmp/.X11-unix/X3"),
        (" :4 ", "/tmp/.X11-unix/X4"),
    ] {
        assert_eq!(x_display_socket(name).as_deref(), Some(want), "{name:?}");
    }
    for name in [
        "host:0",
        "192.168.0.2:0",
        "localhost:10.0",
        "tcp/host:0",
        "::1:0",
        "",
        ":",
        ":abc",
        ":0.",
    ] {
        assert_eq!(x_display_socket(name), None, "{name:?}");
    }
    assert!(
        !display_live("host:0"),
        "a remote display is reported dead rather than connected to"
    );
}

#[test]
fn where_the_applications_run() {
    let (h, _) = dispatcher(InputConfig::default(), None);
    assert_eq!(
        h.app_session_on(Some(":7".into())),
        AppSession {
            x11_display: Some(":7".into()),
            wayland_display: None,
            kind: "x11"
        },
        "x11 backend: apps on the server's DISPLAY"
    );

    let (h, _) = wayland(Arc::new(FakeSeat::new(&keymap_text("us"))), false);
    assert_eq!(
        h.app_session_on(None),
        AppSession {
            x11_display: None,
            wayland_display: Some("wayland-capture".into()),
            kind: "wayland"
        },
        "plain Wayland session: capture compositor socket"
    );

    let (h, _) = wayland(Arc::new(FakeSeat::new(&keymap_text("us"))), true);
    let session = h.app_session_on(Some(":selkies-none".into()));
    assert_eq!(session.wayland_display.as_deref(), Some("wayland-nested"));
    assert_eq!(session.kind, "wayland");
    assert_eq!(
        session.x11_display,
        live_x_displays().first().cloned(),
        "nested compositor: its socket and its Xwayland"
    );
    assert!(
        !crate::clipboard::x11::display_is_xwayland(""),
        "empty display name is rejected"
    );
}

/// A Wayland handler reading its own DISPLAY, in a process of its own.
#[tokio::test]
#[ignore = "run by a_rootful_xwayland_is_adopted_only_when_it_really_is_one, in a process of its own"]
async fn a_rootful_xwayland_is_read_in_its_process() {
    if !isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
    let display = std::env::var("DISPLAY").expect("a server");
    let want_xwayland = std::env::var("EXPECT_XWAYLAND").is_ok_and(|v| v == "1");
    let (h, rec) = wayland(Arc::new(FakeSeat::new(&keymap_text("us"))), false);
    let screens = SessionScreens::new(None, true, None);
    screens.attach(&h);
    assert!(crate::clipboard::x11::display_live(&display));
    assert_eq!(
        crate::clipboard::x11::display_is_xwayland(&display),
        want_xwayland
    );
    let session = h.app_session();
    let (offered, why) = screens.capability();
    if want_xwayland {
        assert_eq!(Session::x11_session_display(&*h), Some(display.clone()));
        assert_eq!(
            session,
            AppSession {
                x11_display: Some(display),
                wayland_display: None,
                kind: "x11"
            },
            "app_session adopts the rootful Xwayland as an X session"
        );
        assert!(
            !offered && why.contains("rootful Xwayland"),
            "and offers it no second display: {why}"
        );
        Session::x11_session_adopted(&*h);
        assert!(
            rec.calls().contains(&"screens".to_string()),
            "its monitor coming up tells the transport"
        );
    } else {
        assert_eq!(Session::x11_session_display(&*h), None);
        assert_eq!(
            session,
            AppSession {
                x11_display: None,
                wayland_display: Some("wayland-capture".into()),
                kind: "wayland"
            },
            "app_session ignores a non-Xwayland server, apps stay Wayland"
        );
        assert!(offered, "Wayland clients are offered a second display");
    }
    let (nested, _) = wayland(Arc::new(FakeSeat::new(&keymap_text("us"))), true);
    assert_eq!(
        Session::x11_session_display(&*nested),
        None,
        "nested session: its XWM bridges its Xwayland, so no unbridged X monitor"
    );
}

#[test]
#[ignore = "needs labwc, Xwayland, and Xvfb"]
fn a_rootful_xwayland_is_adopted_only_when_it_really_is_one() {
    let inner = "input::tests::a_rootful_xwayland_is_read_in_its_process";
    let (_xvfb, xvfb_display) = private_x_server(320, 240);
    run_isolated(
        inner,
        &[("DISPLAY", &xvfb_display), ("EXPECT_XWAYLAND", "0")],
    );

    let labwc = PrivateLabwc::start(1);
    let number = 3000 + std::process::id() % 5000;
    let display = format!(":{number}");
    let _xwayland = Owned::spawn(
        std::process::Command::new("Xwayland")
            .arg(&display)
            .env("XDG_RUNTIME_DIR", &labwc.runtime.0)
            .env("WAYLAND_DISPLAY", "wayland-0"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !crate::clipboard::x11::display_live(&display) {
        assert!(Instant::now() < deadline, "Xwayland never listened");
        std::thread::sleep(Duration::from_millis(20));
    }
    run_isolated(inner, &[("DISPLAY", &display), ("EXPECT_XWAYLAND", "1")]);
}

/// A message reaches the dispatcher's handlers only through its gate, whatever handed it over:
/// a transport that forgot its own check, or one replaying a held message, still meets the
/// table, so a viewer's `cmd` runs nothing even with commands enabled.
#[tokio::test]
async fn a_message_without_a_transport_gate_is_held_to_the_table() {
    let pads = Arc::new(Pads::default());
    let rec = Arc::new(Rec::default());
    let cfg = InputConfig {
        command_enabled: true,
        secure: true,
        ..Default::default()
    };
    let h = Dispatcher::new(
        cfg,
        rec.clone(),
        pads,
        rec.clone(),
        None,
        None,
        Arc::new(crate::session_screens::AppsRunner::default()),
    );
    let cases = [
        (
            Sender {
                role: Some(Role::Viewer),
                ..Default::default()
            },
            Admission::UnauthorizedViewer,
        ),
        (Sender::default(), Admission::UnauthorizedViewer),
        (
            Sender {
                role: Some(Role::Controller),
                ..Default::default()
            },
            Admission::UnauthorizedSecure,
        ),
    ];
    for (sender, refusal) in cases {
        *rec.sender.lock().unwrap() = sender;
        for msg in ["cmd,true", "apps,install,x", "kd,97"] {
            assert_eq!(h.on_message(msg, "primary", A).await, refusal, "{msg}");
        }
        assert_eq!(
            h.on_message("shell,true", "primary", A).await,
            Admission::UnknownVerb
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        rec.sent.lock().unwrap().is_empty(),
        "no command ran or answered"
    );
    assert!(h.state.lock().pressed_keys.is_empty(), "no key was pressed");
}

/// Whoever copies hears that a virtual machine without an agent does not get it.
#[tokio::test]
async fn a_copy_into_a_machine_without_an_agent_is_answered() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LACKS: AtomicBool = AtomicBool::new(false);
    crate::machine::watch_agent(|| LACKS.load(Ordering::Relaxed));
    let (h, rec) = dispatcher(InputConfig::default(), None);
    send(&h, &["cw,Y29weQ=="], A).await;
    assert!(rec.answers.lock().unwrap().is_empty(), "it has one");
    LACKS.store(true, Ordering::Relaxed);
    send(&h, &["cws,1,4", "cwd,1,Y29weQ==", "cr"], A).await;
    assert!(rec.answers.lock().unwrap().is_empty(), "no copy yet");
    send(&h, &["cwe,1"], A).await;
    LACKS.store(false, Ordering::Relaxed);
    let told = (1, crate::machine::NO_AGENT_ACTION.to_string());
    assert_eq!(*rec.answers.lock().unwrap(), [told]);
}

/// The MIDI verbs reach the session's inputs from a controller alone, a page is told where an
/// input can be published nowhere, and a connection's end lets go of what its own inputs hold.
#[tokio::test]
async fn midi_inputs_follow_their_connection() {
    // "Keys" and, as the recording table names the input it refuses, "Nowhere".
    const KEYS: &str = "midi,c,0,S2V5cw==";
    const NOWHERE: &str = "midi,c,1,Tm93aGVyZQ==";
    let (h, rec) = dispatcher(InputConfig::default(), None);
    let (midi, calls) = crate::midi::testing::table();
    h.set_midi(Some(midi));

    let controller = std::mem::replace(
        &mut *rec.sender.lock().unwrap(),
        Sender {
            role: Some(Role::Viewer),
            ..Default::default()
        },
    );
    assert_ne!(
        h.on_message(KEYS, "primary", B).await,
        Admission::Allowed,
        "a viewer plays nothing"
    );
    assert!(calls.take().is_empty());
    *rec.sender.lock().unwrap() = controller;

    send(&h, &[KEYS, "midi,m,0,1000,903c64"], A).await;
    assert_eq!(calls.take(), ["open Keys", "[90, 3c, 64] Keys"]);
    assert!(rec.answers.lock().unwrap().is_empty());
    send(&h, &[NOWHERE], A).await;
    calls.fail();
    assert_eq!(
        *rec.answers.lock().unwrap(),
        [(1, "midi_unavailable".to_string())]
    );
    assert!(
        rec.sent.lock().unwrap().is_empty(),
        "no page but its own hears of it"
    );
    assert_eq!(calls.take(), ["open Nowhere", "gone Nowhere"]);

    h.release_conn(B.unwrap());
    assert!(calls.take().is_empty(), "another connection's end");
    h.release_conn(A.unwrap());
    assert_eq!(calls.take(), ["release Keys"]);
}

/// The virtual machine's buttons are the primary display's controller page's, and only where the
/// setting offers them.
#[tokio::test]
async fn the_machines_buttons_are_the_primary_pages_alone() {
    use crate::machine::{self, Button};
    let mut presses = machine::buttons().expect("no other test takes the buttons");
    assert!(machine::buttons().is_none(), "there is one machine");
    let rec = Arc::new(Rec::default());
    let page = |vm_controls| {
        let cfg = InputConfig {
            vm_controls,
            ..Default::default()
        };
        Dispatcher::new(
            cfg,
            rec.clone(),
            Arc::new(Pads::default()),
            rec.clone(),
            None,
            None,
            Arc::new(crate::session_screens::AppsRunner::default()),
        )
    };
    let sender = |role| Sender {
        role: Some(role),
        holds_mk_token: true,
        input_authorized: true,
        ..Default::default()
    };

    *rec.sender.lock().unwrap() = sender(Role::Viewer);
    let refused = page(true).on_message("vm,reset", "primary", A).await;
    assert_eq!(refused, Admission::UnauthorizedViewer);
    *rec.sender.lock().unwrap() = sender(Role::Controller);
    page(false).on_message("vm,reset", "primary", A).await;
    page(true).on_message("vm,reset", "display2", A).await;
    page(true).on_message("vm,quit", "primary", A).await;
    page(true).on_message("vm", "primary", A).await;
    assert!(presses.try_recv().is_err(), "none of these is a press");

    page(true).on_message("vm,power", "primary", A).await;
    page(true).on_message("vm,reset", "primary", A).await;
    assert_eq!(presses.try_recv(), Ok(Button::Power));
    assert_eq!(presses.try_recv(), Ok(Button::Reset));
}

/// A desktop of one window, where there is one.
struct OneWindow {
    is_there: bool,
    apart: Mutex<Vec<bool>>,
}

impl crate::seamless::Desktop for OneWindow {
    fn view(&self) -> Option<pixelflux::wm::DesktopView> {
        use pixelflux::wm::{DesktopView, OutputInfo, Rect, WindowView};
        self.is_there.then(|| DesktopView {
            outputs: vec![OutputInfo {
                rect: Rect::new(0, 0, 1280, 720),
                scale: 1.0,
                ..OutputInfo::default()
            }],
            windows: vec![WindowView {
                rect: Rect::new(0, 0, 100, 100),
                mapped: true,
                ..WindowView::default()
            }],
            ..DesktopView::default()
        })
    }

    fn apart(&self, on: bool) {
        self.apart.lock().unwrap().push(on);
    }
}

/// A client whose frames carry no masks is told so in place of a yes: it would show the opaque
/// picture over its user's whole desktop. Windows are then not shown apart either.
#[tokio::test]
async fn masks_are_promised_only_where_the_frames_carry_them() {
    let (_, rec) = dispatcher(InputConfig::default(), None);
    let desktop = Arc::new(OneWindow {
        is_there: true,
        apart: Mutex::default(),
    });
    let feed = crate::seamless::Feed::new(desktop.clone());
    let host: Arc<dyn InputHost> = rec.clone();
    let mut answers = Vec::new();
    for carries in [false, true] {
        rec.masks
            .store(carries, std::sync::atomic::Ordering::Relaxed);
        feed.handle(
            r#"{"action":"set_mode","data":"chop"}"#,
            "display2",
            A,
            &host,
        )
        .await
        .unwrap();
        answers.extend(std::mem::take(&mut *rec.sent.lock().unwrap()));
        // The window manager is told off the runtime's threads.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let apart = desktop.apart.lock().unwrap().last().copied();
        assert_eq!(apart.unwrap_or(false), carries);
    }
    assert_eq!(
        answers,
        [
            (
                A,
                r#"windows,{"kind":"unavailable","reason":"no_frame_masks"}"#.to_owned()
            ),
            (A, r#"windows,{"kind":"chop","available":true}"#.to_owned())
        ]
    );
    drop(feed);
    assert_eq!(rec.calls(), ["masks true display2", "masks false display2"]);
}

/// Seamless mode is the controller's to ask for, ends as it asks for another or goes, and is
/// refused where Selkies' own window manager does not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_controller_alone_has_masks_and_until_it_asks_no_more() {
    const CHOP: &str = r#"{"action":"set_mode","data":"chop"}"#;
    let ask = format!("wm,{CHOP}");
    let (h, rec) = dispatcher(InputConfig::default(), None);
    let told = || std::mem::take(&mut *rec.sent.lock().unwrap());
    h.on_message(&ask, "primary", A).await;
    let none = r#"windows,{"kind":"unavailable","reason":"no_window_manager"}"#;
    assert_eq!(told(), [(A, none.to_owned())]);

    rec.sender.lock().unwrap().role = Some(Role::Viewer);
    let refused = h.on_message(&ask, "primary", A).await;
    assert_eq!(refused, Admission::UnauthorizedViewer);
    rec.sender.lock().unwrap().role = Some(Role::Controller);

    let desktop = Arc::new(OneWindow {
        is_there: true,
        apart: Mutex::default(),
    });
    rec.masks.store(true, std::sync::atomic::Ordering::Relaxed);
    let feed = crate::seamless::Feed::new(desktop.clone());
    let host: Arc<dyn InputHost> = rec.clone();
    for (json, apart) in [
        (CHOP, true),
        (r#"{"action":"set_mode","data":"windowed"}"#, false),
        (CHOP, true),
    ] {
        feed.handle(json, "primary", A, &host).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(desktop.apart.lock().unwrap().last(), Some(&apart), "{json}");
    }
    let explode = r#"{"action":"explode","data":5}"#;
    assert!(feed.handle(explode, "primary", A, &host).await.is_err());
    feed.release(A.unwrap());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(desktop.apart.lock().unwrap().last(), Some(&false));
}

/// The input goes to another while the session is asked for its windows.
struct HandedOn(Arc<Rec>);

impl crate::seamless::Desktop for HandedOn {
    fn view(&self) -> Option<pixelflux::wm::DesktopView> {
        self.0.sender.lock().unwrap().role = Some(Role::Viewer);
        let there = OneWindow {
            is_there: true,
            apart: Mutex::default(),
        };
        there.view()
    }
}

/// Who loses the input loses the windows with it and is told, once, also where the loss comes
/// between the question and its answer.
#[tokio::test]
async fn who_loses_the_input_has_no_masks_any_more() {
    const NO_MORE: &str = r#"windows,{"kind":"unavailable","reason":"viewer"}"#;
    let (_, rec) = dispatcher(InputConfig::default(), None);
    rec.masks.store(true, std::sync::atomic::Ordering::Relaxed);
    let told = |rec: &Rec| {
        let sent = std::mem::take(&mut *rec.sent.lock().unwrap());
        sent.into_iter().map(|(_, what)| what).collect::<Vec<_>>()
    };
    let feed = crate::seamless::Feed::new(Arc::new(OneWindow {
        is_there: true,
        apart: Mutex::default(),
    }));
    let host: Arc<dyn InputHost> = rec.clone();
    let chop = r#"{"action":"set_mode","data":"chop"}"#;
    feed.handle(chop, "primary", A, &host).await.unwrap();
    told(&rec);
    for expected in [vec![NO_MORE.to_owned()], Vec::new()] {
        feed.withdraw(A.unwrap());
        assert_eq!(told(&rec), expected);
    }
    assert_eq!(rec.calls(), ["masks true primary", "masks false primary"]);

    let feed = crate::seamless::Feed::new(Arc::new(HandedOn(rec.clone())));
    feed.handle(chop, "primary", A, &host).await.unwrap();
    assert_eq!(told(&rec).last().map(String::as_str), Some(NO_MORE));
    assert_eq!(rec.calls().last().unwrap(), "masks false primary");
}

/// What a user typed is in no line of the log, at any level, when none of it arrives: a password
/// is typed like any other text, and its keys fail with the rest. Every way a key takes fails
/// here, on Wayland, on a captured host, and on X11, and so do messages no page of ours sends;
/// the log says what failed and names a key by its kind.
#[test]
fn the_log_names_nothing_typed_when_every_injection_fails() {
    const TYPED: &str = "huntÉ無Q";
    if crate::http::testing::rerun_alone(
        "input::tests::the_log_names_nothing_typed_when_every_injection_fails",
    ) {
        return;
    }
    let tools = tempfile::tempdir().unwrap();
    let xdotool = tools.path().join("xdotool");
    std::fs::write(&xdotool, "#!/bin/sh\nexit 1\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&xdotool, mode).unwrap();
    // SAFETY: the test has a process of its own, which has started no other thread yet.
    unsafe { std::env::set_var("PATH", tools.path()) };
    let log = crate::http::testing::Capture::install();
    log::set_max_level(log::LevelFilter::Trace);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let refusing = |seat: FakeSeat| {
            seat.refuses
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Arc::new(seat)
        };
        let full = (8u8..=255).map(|kc| (kc, vec![0xFFBE])).collect();
        let unwilling = FakeLink {
            refuses: true,
            ..FakeLink::new(HashMap::new(), Vec::new())
        };
        let sessions = [
            wayland(refusing(FakeSeat::new(&keymap_text("us"))), false),
            wayland(refusing(FakeSeat::new(&keymap_text("us"))), true),
            wayland(refusing(FakeSeat::host("de")), true),
            x11(Arc::new(FakeLink::new(full, Vec::new()))),
            x11(Arc::new(unwilling)),
        ];
        for (h, _) in &sessions {
            h.start_tasks();
            for ch in TYPED.chars() {
                for keysym in [
                    keysyms::character_to_layout_keysym(ch),
                    keysyms::universal_text_keysym(ch).unwrap(),
                ] {
                    let (down, up) = (format!("kd,{keysym}"), format!("ku,{keysym}"));
                    send(h, &[&down, &up], A).await;
                }
            }
            let (text, bad) = (format!("co,end,{TYPED}"), format!("kd,{TYPED}"));
            send(h, &[&text, &bad, TYPED, &format!("{TYPED},1")], A).await;
            h.dispatch(&format!("{TYPED},1"), "primary", A).await;
            // Held, with no heartbeat after it, until the server lets go of it.
            send(h, &["kd,65027", "ku,65027", "kd,104"], A).await;
        }
        for refused in [
            super::authority::Admission::UnauthorizedViewer,
            super::authority::Admission::UnauthorizedSecure,
        ] {
            refused.log_refusal("input", "a viewer", "kd,104");
        }
        tokio::time::sleep(super::handler::KEY_STALE_WINDOW * 2).await;
        for (h, _) in &sessions {
            h.disconnect().await;
        }
    });

    let lines = log.lines_for("input");
    let mut names = vec![TYPED.to_string()];
    for ch in TYPED.chars() {
        for keysym in [
            keysyms::character_to_layout_keysym(ch),
            keysyms::universal_text_keysym(ch).unwrap(),
        ] {
            names.extend([
                keysym.to_string(),
                format!("{keysym:#x}"),
                format!("{keysym:X}"),
            ]);
        }
    }
    for line in &lines {
        let words: Vec<&str> = line
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        for name in &names {
            assert!(!words.contains(&name.as_str()), "{name} is named: {line}");
        }
        assert!(!line.contains(TYPED), "{line}");
    }
    for failed in [
        "Wayland keymap injection failed for a character",
        "XTEST inject failed for a character",
        "xdotool keydown failed for a ",
        "overlay bind of a character failed",
        "Malformed client message (kd, ",
        "Unknown data channel message (no known verb, ",
        "Dropping unknown message",
        "DENIED unauthorized message",
        "Auto-releasing a character",
    ] {
        assert!(
            lines.iter().any(|line| line.contains(failed)),
            "no line says {failed}: {lines:#?}"
        );
    }
}
