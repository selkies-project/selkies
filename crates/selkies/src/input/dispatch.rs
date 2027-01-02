/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The wire protocol of the input channel (`on_message`): every verb parsed and acted on, the
//! pointer messages with their numbering and the backend they land on, and the trackpad pages'
//! pointer echo.
//!
//! Motion may travel a channel that keeps no order, so pointer messages are numbered: an
//! absolute position older than the last message applied for its connection is stale, not a
//! move back; a delta still counts, in whatever order it lands. Every message carries the
//! buttons held when it was sent, so a late one's are older than those applied since and are
//! not applied again; only a wheel pulse's scroll bits, a click rather than a state, still land.
//!
//! A trackpad page draws the pointer where the server echoes it (`_pointer_echo`), moved on by
//! its own deltas, so an echo goes out where the pointer is not where the page draws it, at most
//! once per `POINTER_ECHO_MIN`, with a trailing echo for the end of the motion. A resting
//! pointer is read again every `POINTER_ECHO_POLL`, for a move no page sent (an application's
//! warp); X11 asks the server on a worker thread, Wayland reads the compositor's position.
//!
//! Another machine tells of such a move itself. A page that draws a pointer then draws it there
//! until it moves its own (`machine_pointer`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};

use super::ConnId;
use super::authority::{Admission, Sender, admit, message_kind, page_put_to_use};
use super::handler::{Dispatcher, KeyItem, MAX_PRESSED_KEYS, xdotool_type_args};
use super::keysyms::{
    KEYSYM_ALT_L, KEYSYM_LEFT_ARROW, KEYSYM_RIGHT_ARROW, is_modifier, is_printable,
    printable_codepoint,
};
use crate::clipboard::PASTE_CHORDS;
use pixelflux::PenSample;

use super::pointer::{
    MOUSE_MASK_BIT_ERASER, MOUSE_MASK_BIT_PRIMARY, MOUSE_MASK_SCROLL_BITS, PointerEcho, display_at,
    echo_message, g_rounded, one_decimal,
};
use super::touch::{CONTACTS, TouchSample};
use super::x11_link::XPointerReader;
use super::x11_worker::XState;
use crate::core::Role;
use crate::core::{DisplayId, PRIMARY_DISPLAY};

/// The least time between two pointer echoes.
pub const POINTER_ECHO_MIN: Duration = Duration::from_millis(8);
/// How often a resting pointer is read again while a trackpad page watches it.
pub const POINTER_ECHO_POLL: Duration = Duration::from_millis(25);
/// The largest finger scroll one `sf` message moves, in pixels each way.
pub const FINGER_SCROLL_MAX_PX: f64 = 4096.0;
/// The rate control modes a client may name, the `rate_control_mode` setting's.
const RATE_CONTROL_MODES: &[&str] = &["cbr", "crf"];

/// X core pointer buttons for XTEST.
const XBUTTON_LEFT: u8 = 1;
const XBUTTON_MIDDLE: u8 = 2;
const XBUTTON_RIGHT: u8 = 3;
/// evdev codes for the published pointer and the uinput helper.
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
/// evdev button codes the Wayland seat takes.
const WL_BTN_LEFT: u32 = 272;
const WL_BTN_RIGHT: u32 = 273;
const WL_BTN_MIDDLE: u32 = 274;

/// One pointer action on the X11 backend, as `send_mouse` routes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MouseAction {
    Warp(i32, i32),
    Move(i32, i32),
    /// Vertical wheel: positive scrolls up (X button 4), negative down (button 5).
    ScrollY(i32),
    /// Horizontal wheel: positive scrolls right (button 7), negative left (button 6).
    ScrollX(i32),
    Button {
        x_button: u8,
        evdev: u16,
        down: bool,
    },
}

/// Where the pointer is: desktop position, the physical pixels a relative pixel moves it, and
/// the compositor's move number (None on X11).
type PointerAt = (f64, f64, f64, Option<u64>);

/// The X server's pointer, read off the runtime; a trait so the suites stand in a server.
pub trait PointerReader: Send + Sync {
    /// Blocking. The root position, or None when the server cannot be asked.
    fn read(&self) -> Option<(i16, i16)>;
    /// Drop the connection.
    fn close(&self);
}

impl PointerReader for XPointerReader {
    fn read(&self) -> Option<(i16, i16)> {
        XPointerReader::read(self)
    }

    fn close(&self) {
        XPointerReader::close(self)
    }
}

/// A distance in stream pixels as desktop pixels, held to what the pointer logic computes in.
fn scaled(pixels: i32, by: f64) -> i32 {
    saturate_i32((f64::from(pixels) * by).round() as i64)
}

/// A coordinate a peer named, held to what the pointer logic computes in.
fn saturate_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

impl Dispatcher {
    /// Admit or refuse a message by its sender, with the process's authority settings.
    pub fn admit(&self, msg: &str, sender: &Sender) -> Admission {
        admit(msg, sender, self.cfg.secure, self.cfg.enable_collab)
    }

    /// Both transports' entry point for one client message: the gates, then the handler. The
    /// sender is asked of the host per message, so a revoked or re-slotted token lands on the
    /// next one, and a message a transport passes on without its own gate, or holds and replays
    /// later, is held to the same rule. A viewer's `SETTINGS` is admitted for the transport's own
    /// per-viewer reading but never reaches the display's settings, which stay controller-only.
    pub async fn on_message(
        self: &Arc<Self>,
        msg: &str,
        display_id: &str,
        conn: Option<ConnId>,
    ) -> Admission {
        let sender = self.host.sender(conn);
        let decision = self.admit(msg, &sender);
        match decision {
            Admission::Allowed => {
                if sender.role.unwrap_or(Role::Viewer) == Role::Viewer
                    && msg.starts_with("SETTINGS,")
                {
                    debug!(target: "input", "Ignoring SETTINGS payload from a viewer (display '{display_id}')");
                } else if self.pressed_attention(msg, &sender, conn) {
                    // Windows takes it from no keys a program sends.
                } else {
                    if page_put_to_use(msg) {
                        crate::pelorus::presence::person_acted();
                    }
                    self.dispatch(msg, display_id, conn).await;
                }
            }
            refused => refused.log_refusal("input", &format!("connection {conn:?}"), msg),
        }
        decision
    }

    /// Whether `msg` is a controller's Ctrl+Alt+Del that the service's helper is to press, which it
    /// is then asked for, one that comes too soon after another ([`Turn`](crate::secure_desktop::Turn))
    /// left out. Anyone else's stays the keys it is made of, which Windows makes nothing of.
    #[cfg(windows)]
    fn pressed_attention(&self, msg: &str, sender: &Sender, conn: Option<ConnId>) -> bool {
        use crate::secure_desktop::{Turn, client, is_attention};
        static TURN: Turn = Turn::new();
        let held = |keysym| self.state.lock().pressed_keys.contains_key(&keysym);
        if sender.role != Some(Role::Controller)
            || self.cfg.remote.is_some()
            || !crate::settings::settings().secure_desktop().on
            || !is_attention(msg, held)
        {
            return false;
        }
        if !TURN.take(Instant::now()) {
            return true;
        }
        // The answer waits for the service.
        tokio::task::spawn_blocking(move || {
            let pressed = client::attention();
            TURN.give_back();
            match pressed {
                Ok(()) => {
                    info!(target: "input", "Ctrl+Alt+Del was pressed for connection {conn:?}.");
                }
                Err(error) => {
                    warn!(target: "input", "Ctrl+Alt+Del of connection {conn:?} was not pressed: {error}.");
                }
            }
        });
        true
    }

    /// Nothing but Windows keeps Ctrl+Alt+Del for itself.
    #[cfg(not(windows))]
    fn pressed_attention(&self, _msg: &str, _sender: &Sender, _conn: Option<ConnId>) -> bool {
        false
    }

    /// Act on one message already admitted, or one the server originates itself. A malformed
    /// message never tears down the connection: parse errors are logged and swallowed here.
    ///
    /// Args:
    ///   msg: Raw comma-delimited message.
    ///   display_id: Transport-level id of the display whose channel delivered the message (not a
    ///     spoofable payload field).
    ///   conn: Transport connection identity, for per-connection state.
    pub(super) async fn dispatch(
        self: &Arc<Self>,
        msg: &str,
        display_id: &str,
        conn: Option<ConnId>,
    ) {
        if let Err(e) = self.dispatch_message(msg, display_id, conn).await {
            warn!(target: "input", "Malformed client message ({}): {e}", message_kind(msg));
        }
    }

    /// Parse and act on one client message (the whole wire protocol lives here).
    async fn dispatch_message(
        self: &Arc<Self>,
        msg: &str,
        display_id: &str,
        conn: Option<ConnId>,
    ) -> Result<(), String> {
        let toks: Vec<&str> = msg.split(',').collect();
        let display: DisplayId = if display_id.is_empty() {
            PRIMARY_DISPLAY.to_string()
        } else {
            display_id.to_string()
        };
        let int = |i: usize| -> Result<i64, String> {
            toks.get(i)
                .ok_or_else(|| format!("field {i} missing"))?
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("field {i}: {e}"))
        };
        match toks[0] {
            "pong" => {
                let start = self.state.lock().ping_start;
                match start {
                    // A straggler from the other mode's client after a transport flip.
                    None => debug!(target: "input", "received pong before ping; ignoring"),
                    Some(start) => {
                        let ms = start.elapsed().as_secs_f64() / 2.0 * 1000.0;
                        self.host.ping_response((ms * 1000.0).round() / 1000.0);
                    }
                }
            }
            "kd" => {
                let keysym = u32::try_from(int(1)?).map_err(|_| "keysym out of range")?;
                let chord_held = {
                    let st = self.state.lock();
                    PASTE_CHORDS.iter().any(|(k, mods)| {
                        *k == keysym && mods.iter().any(|m| st.pressed_keys.contains_key(m))
                    })
                };
                if chord_held {
                    self.clipboard().paste_hold(keysym).await;
                }
                let (atomic, inject_now) = {
                    let mut st = self.state.lock();
                    st.key_suspended.remove(&keysym);
                    let now = Instant::now();
                    if !st.pressed_keys.contains_key(&keysym)
                        && st.pressed_keys.len() >= MAX_PRESSED_KEYS
                    {
                        // At the cap the oldest entry goes, not the new one: the key is injected
                        // below regardless, and untracked it would never auto-release.
                        if let Some(oldest) = st
                            .pressed_keys
                            .iter()
                            .min_by_key(|(_, t)| **t)
                            .map(|(k, _)| *k)
                        {
                            st.pressed_keys.remove(&oldest);
                        }
                    }
                    st.pressed_keys.insert(keysym, now);
                    st.reaped_atomic_keys.remove(&keysym);
                    if self.cfg.is_wayland {
                        (false, false)
                    } else {
                        if is_modifier(keysym) {
                            st.active_modifiers.insert(keysym);
                        }
                        let atomic = is_printable(keysym)
                            && st.active_modifiers.is_empty()
                            && char::from_u32(printable_codepoint(keysym))
                                .is_some_and(|c| !c.is_alphabetic() && c != ' ')
                            && !st.x.as_ref().is_some_and(|x| x.holds_sign(keysym));
                        (atomic, true)
                    }
                };
                if !inject_now {
                    self.enqueue(KeyItem::Kd(keysym));
                    return Ok(());
                }
                if atomic {
                    if let Some(ch) = char::from_u32(printable_codepoint(keysym)) {
                        Box::pin(self.dispatch(&format!("co,end,{ch}"), &display, conn)).await;
                        self.state.lock().atomically_typed_keys.insert(keysym);
                    }
                } else {
                    self.send_keypress(keysym, true, None).await;
                }
                let mut st = self.state.lock();
                // Arm auto-repeat: the key moves to the end (only the newest repeats);
                // modifiers never; atomic keys are armed too.
                if st.key_repeat_enabled && !is_modifier(keysym) {
                    let at = Instant::now() + st.key_repeat_delay;
                    st.arm_repeat(keysym, at);
                } else {
                    st.disarm_repeat(keysym);
                }
            }
            "ku" => {
                let keysym = u32::try_from(int(1)?).map_err(|_| "keysym out of range")?;
                let release = {
                    let mut st = self.state.lock();
                    st.pressed_keys.remove(&keysym);
                    st.disarm_repeat(keysym);
                    if st.key_suspended.remove(&keysym).is_some() {
                        // Let go when its heartbeats stopped.
                        None
                    } else if self.cfg.is_wayland {
                        Some(false)
                    } else {
                        if is_modifier(keysym) {
                            st.active_modifiers.remove(&keysym);
                        }
                        if st.reaped_atomic_keys.remove(&keysym) {
                            // Already reaped by the sweep; a keyup now would be spurious.
                            None
                        } else if st.atomically_typed_keys.remove(&keysym) {
                            // Never physically held on X11; nothing to release.
                            None
                        } else {
                            Some(true)
                        }
                    }
                };
                match release {
                    Some(false) => self.enqueue(KeyItem::Ku(keysym)),
                    Some(true) => self.send_keypress(keysym, false, None).await,
                    None => {}
                }
            }
            "kr" => {
                if self.cfg.is_wayland {
                    self.enqueue(KeyItem::Kr(None));
                } else {
                    self.reset_keyboard().await;
                }
            }
            "kh" => {
                // Refresh only, no injection. Atomic keys are refreshed like any other: the
                // repeat loop pauses on a stale heartbeat, so skipping them would kill their
                // auto-repeat before the first repeat is due. Bounded: a client could otherwise
                // pack one frame with tens of thousands of tokens.
                let now = Instant::now();
                let mut st = self.state.lock();
                for tok in toks.iter().skip(1).take(MAX_PRESSED_KEYS) {
                    let Ok(keysym) = tok.trim().parse::<u32>() else {
                        continue;
                    };
                    if let Some(seen) = st.pressed_keys.get_mut(&keysym) {
                        *seen = now;
                        if let Some((beat, live)) = st.key_suspended.get_mut(&keysym) {
                            if beat.is_some_and(|b| {
                                now.duration_since(b) <= super::handler::KEY_REPEAT_HEARTBEAT_GRACE
                            }) && live.is_none()
                            {
                                *live = Some(now);
                            }
                            *beat = Some(now);
                        }
                    }
                }
            }
            "m" | "m2" => {
                let relative = toks[0] == "m2";
                // Dropped rather than defaulted: a default would warp to the origin.
                let (Ok(x), Ok(y), Ok(mask), Ok(magnitude)) = (int(1), int(2), int(3), int(4))
                else {
                    return Ok(());
                };
                let (x, y) = (saturate_i32(x), saturate_i32(y));
                let mut button_mask = u32::try_from(mask).unwrap_or(0);
                let mut seq = None;
                if toks.len() > 5 {
                    let Ok(number) = toks[5].trim().parse::<u64>() else {
                        return Ok(());
                    };
                    seq = Some(number);
                    let mut st = self.state.lock();
                    let last = st
                        .pointer_seq
                        .get(&conn.unwrap_or_default())
                        .copied()
                        .unwrap_or(0);
                    if number <= last && !relative {
                        return Ok(());
                    }
                    if number > last {
                        st.pointer_seq.insert(conn.unwrap_or_default(), number);
                    } else {
                        let pulse = if magnitude > 0 {
                            MOUSE_MASK_SCROLL_BITS
                        } else {
                            0
                        };
                        button_mask = (st.pointer.button_mask & !pulse) | (button_mask & pulse);
                    }
                }
                self.send_mouse(x, y, button_mask, magnitude, relative, &display)
                    .await;
                if !self.state.lock().pointer_echoes.is_empty() {
                    let (dx, dy) = if relative { (x, y) } else { (0, 0) };
                    self.pointer_moved(conn, seq, dx, dy);
                }
            }
            "pn" => {
                // A pen's sample: its stream position, pressure (0 to 1), tilt and twist in
                // degrees, flags (1 contact, 2 eraser, 4 out of range), barrel buttons and the
                // pointer messages' number, which drops a sample overtaken on an unordered channel.
                let (Ok(x), Ok(y)) = (int(1), int(2)) else {
                    return Ok(());
                };
                if let Some(number) = toks.get(9).and_then(|t| t.trim().parse::<u64>().ok()) {
                    let mut st = self.state.lock();
                    let last = st.pointer_seq.entry(conn.unwrap_or_default()).or_default();
                    if number <= *last {
                        return Ok(());
                    }
                    *last = number;
                }
                let num = |i: usize| {
                    toks.get(i)
                        .and_then(|t| t.trim().parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                        .unwrap_or(0.0)
                };
                let flags = int(7).unwrap_or(0);
                let sample = PenSample {
                    pressure: num(3).clamp(0.0, 1.0),
                    tilt: (num(4).clamp(-90.0, 90.0), num(5).clamp(-90.0, 90.0)),
                    twist: num(6).rem_euclid(360.0),
                    contact: flags & 1 != 0,
                    eraser: flags & 2 != 0,
                    out: flags & 4 != 0,
                    barrel: u8::try_from(int(8).unwrap_or(0) & 3).unwrap_or(0),
                    pen: conn.unwrap_or_default(),
                    ..PenSample::default()
                };
                self.state.lock().pens.insert(sample.pen, !sample.out);
                self.send_pen(saturate_i32(x), saturate_i32(y), sample, &display)
                    .await;
            }
            "tc" => {
                // Every finger of the page: flags (1 the fingers gone since were canceled), the
                // number and stream position of each, and the pointer messages' number. A message
                // that is not whole says nothing sure about any finger.
                let number = toks.last().and_then(|t| t.trim().parse::<u64>().ok());
                let values: Option<Vec<i64>> = toks[1..toks.len().max(2) - 1]
                    .iter()
                    .map(|t| t.trim().parse().ok())
                    .collect();
                let (Some(number), Some(values)) = (number, values) else {
                    return Ok(());
                };
                let Some((flags, fingers)) = values.split_first() else {
                    return Ok(());
                };
                let (fingers, []) = fingers.as_chunks::<3>() else {
                    return Ok(());
                };
                {
                    let mut st = self.state.lock();
                    let last = st.pointer_seq.entry(conn.unwrap_or_default()).or_default();
                    if number <= *last {
                        return Ok(());
                    }
                    *last = number;
                }
                self.send_touch(conn, flags & 1 != 0, fingers, &display);
            }
            "sf" | "sfe" => {
                // A touchpad's scroll in stream pixels and the finger's lift, sent only where
                // `finger_scroll_available`.
                if !self.finger_scroll_available() {
                    return Ok(());
                }
                if toks[0] == "sfe" {
                    self.finger_scroll(None);
                    return Ok(());
                }
                let (Some(dx), Some(dy)) = (
                    toks.get(1).and_then(|t| t.trim().parse::<f64>().ok()),
                    toks.get(2).and_then(|t| t.trim().parse::<f64>().ok()),
                ) else {
                    return Ok(());
                };
                if !(dx.is_finite() && dy.is_finite()) {
                    return Ok(());
                }
                self.finger_scroll(Some((
                    dx.clamp(-FINGER_SCROLL_MAX_PX, FINGER_SCROLL_MAX_PX),
                    dy.clamp(-FINGER_SCROLL_MAX_PX, FINGER_SCROLL_MAX_PX),
                )));
            }
            "_pointer_echo" => {
                let on = toks.get(1).is_some_and(|t| t.trim() == "1");
                self.set_pointer_echo(conn, on).await;
            }
            "p" => self.host.pointer_visible(conn, int(1)? != 0).await,
            "vp" => {
                let mut values = [0.0f64; 4];
                for (i, v) in values.iter_mut().enumerate() {
                    let Some(Ok(parsed)) = toks.get(i + 1).map(|t| t.trim().parse::<f64>()) else {
                        return Ok(());
                    };
                    *v = parsed;
                }
                self.host
                    .set_client_stream_box(&display, values[0], values[1], values[2], values[3])
                    .await;
            }
            "vb" => {
                let kbps = int(1)?;
                if kbps > 0 {
                    self.host.video_bitrate(kbps, &display).await;
                }
            }
            "ab" => {
                let kbps = int(1)?;
                if kbps > 0 {
                    self.host.audio_bitrate(kbps).await;
                }
            }
            // Enforced at the slots too, whatever the client's own UI state: the index is the
            // client's own claim, and nothing is driven while gamepads are off.
            "js" => {
                self.gamepads.handle(conn.unwrap_or_default(), msg);
            }
            "midi" => {
                if let Some(midi) = self.midi.get() {
                    let host = self.host.clone();
                    let conn = conn.unwrap_or_default();
                    midi.handle(conn, msg, move |action: &str| host.answer(conn, action))?;
                }
            }
            "cws" | "cbs" | "cwd" | "cbd" | "cwe" | "cbe" | "cw" | "cb" | "cr"
            | "clipboard_secret" | "REQUEST_CLIPBOARD" | "_ebc" => {
                let clipboard = self.clipboard();
                clipboard.handle(conn.unwrap_or_default(), msg).await;
                // A copy that is whole, which nothing takes on into the machine.
                if matches!(toks[0], "cwe" | "cbe" | "cw" | "cb")
                    && clipboard.takes_copies()
                    && crate::machine::lacks_agent()
                {
                    self.host
                        .answer(conn.unwrap_or_default(), crate::machine::NO_AGENT_ACTION);
                }
            }
            "r" => {
                let res = toks.get(1).copied().unwrap_or("");
                let valid = res.split_once('x').is_some_and(|(w, h)| {
                    !w.is_empty()
                        && !h.is_empty()
                        && w.chars().all(|c| c.is_ascii_digit())
                        && h.chars().all(|c| c.is_ascii_digit())
                });
                if valid {
                    // Passed through verbatim: even-dimension normalization is the display's.
                    self.host.resize(res, &display).await;
                } else {
                    warn!(target: "input", "Rejecting resolution change, invalid: {res}");
                }
            }
            "s" => {
                let scale = toks.get(1).copied().unwrap_or("");
                let valid = scale
                    .split_once('.')
                    .map(|(a, b)| {
                        !a.is_empty()
                            && !b.is_empty()
                            && a.chars().all(|c| c.is_ascii_digit())
                            && b.chars().all(|c| c.is_ascii_digit())
                    })
                    .unwrap_or(!scale.is_empty() && scale.chars().all(|c| c.is_ascii_digit()));
                if !valid {
                    warn!(target: "input", "Rejecting scaling change, invalid: {scale}");
                } else if display != PRIMARY_DISPLAY && !self.cfg.is_wayland {
                    // X11 has one DPI, the primary's; Wayland scales each screen.
                    info!(target: "input", "Ignoring DPI {scale} from '{display}': the desktop DPI follows the primary display.");
                } else if let Ok(value) = scale.parse::<f64>() {
                    self.host.scaling_ratio(value, &display).await;
                }
            }
            "cmd" => {
                if !self.cfg.command_enabled {
                    warn!(target: "input", "Received 'cmd' message, but command execution is disabled by server settings.");
                    return Ok(());
                }
                if toks.len() > 1 {
                    let command = toks[1..].join(",");
                    info!(target: "input", "Attempting to execute command: '{command}'");
                    self.launch_command(command, conn).await;
                } else {
                    warn!(target: "input", "Received 'cmd' message without a command string.");
                }
            }
            "apps" => {
                if !self.cfg.command_enabled {
                    warn!(target: "input", "Received an apps request, but command execution is disabled by server settings.");
                    return Ok(());
                }
                self.apps_request(msg.get(5..).unwrap_or(""), conn).await;
            }
            "media" => {
                let action = crate::media::Action::parse(&toks[1..]).ok_or("no media action")?;
                crate::media::press(action);
            }
            "agent" => {
                use crate::pelorus::presence::{Control, answer, control};
                match toks[1..] {
                    ["yes", id] => answer(id, true),
                    ["no", id] => answer(id, false),
                    _ => {
                        let asked = toks.get(1).and_then(|word| Control::parse(word));
                        control(asked.ok_or("no such control of the agents")?);
                    }
                }
            }
            "vm" => {
                let button = toks
                    .get(1)
                    .and_then(|name| crate::machine::Button::parse(name));
                let button = button.ok_or("no such button")?;
                if !self.cfg.vm_controls {
                    warn!(target: "input", "Received 'vm' message, but the machine's buttons are disabled by server settings.");
                } else if display != PRIMARY_DISPLAY {
                    warn!(target: "input", "Ignoring the machine's {button:?} button from '{display}': the primary display has it.");
                } else {
                    crate::machine::press(button);
                }
            }
            "wm" => {
                let json = msg.get(3..).unwrap_or("");
                self.windows
                    .handle(json, &display, conn, &self.host)
                    .await?;
            }
            "_arg_fps" => {
                let fps: f64 = toks
                    .get(1)
                    .ok_or("fps missing")?
                    .trim()
                    .parse()
                    .map_err(|e| format!("fps: {e}"))?;
                if fps > 0.0 && fps.is_finite() {
                    self.host.set_fps(fps, &display).await;
                }
            }
            "_f" => self.host.client_fps(int(1)?),
            "_l" => self.host.client_latency(int(1)?),
            "_stats_video" | "_stats_audio" => {
                self.host
                    .client_webrtc_stats(toks[0], &toks[1..].join(","))
                    .await
            }
            "co" if toks.get(1) == Some(&"end") => {
                let text = msg.get(7..).unwrap_or("");
                if self.cfg.is_wayland {
                    self.enqueue(KeyItem::CoEnd(text.to_string()));
                } else {
                    let neutralize = !self.state.lock().action_held();
                    if !self.type_text_xtest(text, neutralize).await {
                        let args = xdotool_type_args(text);
                        let args: Vec<&str> = args.iter().map(String::as_str).collect();
                        self.xdotool(&args, Duration::from_millis(500)).await;
                    }
                }
            }
            "_rc" => {
                let mode = toks.get(1).ok_or("mode missing")?.trim().to_lowercase();
                if RATE_CONTROL_MODES.contains(&mode.as_str()) {
                    self.host.rate_control_mode(&mode, &display).await;
                } else {
                    error!(target: "input", "Error updating rate control mode: {mode:?} is not a mode");
                }
            }
            "_crf" => {
                let crf = int(1)?;
                if !(0..=51).contains(&crf) {
                    warn!(target: "input", "CRF value out of range (0-51): {crf}");
                    return Ok(());
                }
                self.host.crf(crf, &display).await;
            }
            "SETTINGS" => {
                let payload = if toks.len() > 1 { &msg[9..] } else { "" };
                debug!(target: "input", "Received SETTINGS message: {payload}");
                match serde_json::from_str::<serde_json::Value>(payload) {
                    // Applied to the delivering channel's display (not a spoofable payload
                    // field) and inline, so a resize behind it sees this policy.
                    Ok(json) => self.host.update_settings(json, &display).await,
                    Err(e) => error!(target: "input", "Failed to parse SETTINGS data: {e}"),
                }
            }
            "SET_NATIVE_CURSOR_RENDERING" => {
                // WS-protocol alias of `p,N`; both map to the capture_cursor tunable.
                let on = toks
                    .get(1)
                    .map(|t| t.trim().to_lowercase())
                    .is_some_and(|t| t == "1" || t == "true");
                self.host.pointer_visible(conn, on).await;
            }
            "REQUEST_KEYFRAME" => self.host.request_keyframe(&display).await,
            "vnc" => self.host.connect_machine_again().await,
            _ => {
                warn!(target: "input", "Unknown data channel message ({})", message_kind(msg))
            }
        }
        Ok(())
    }

    /// Disassociate every gamepad slot this transport connection associated, let go of what its
    /// MIDI inputs hold, tell it no more of the session's windows, forget its pointer message count
    /// and echo, and take its pen out of the tablet's range and its fingers off the touchscreen: the
    /// ungraceful path, since a tab that dies mid-press never sends `js,d` or a key's release, and
    /// only the transport knows the connection is gone.
    pub fn release_conn(&self, conn: ConnId) {
        self.state.lock().pointer_seq.remove(&conn);
        self.release_pen(Some(conn));
        self.release_touch(Some(conn));
        self.drop_pointer_echo(conn);
        self.gamepads.release_conn(conn);
        self.windows.release(conn);
        self.release_midi_for_conn(conn);
    }

    /// Let go of what the connection's MIDI inputs hold and leave them to the next page: a token
    /// table that takes the input from a connection refuses its keys' releases as well.
    pub fn release_midi_for_conn(&self, conn: ConnId) {
        if let Some(midi) = self.midi.get() {
            midi.release_conn(conn);
        }
    }

    /// Tell the connection no more of the session's windows, and that it is not told: it lost the
    /// input, or its place.
    pub fn withdraw_windows(&self, conn: ConnId) {
        self.windows.withdraw(conn);
    }

    /// Disassociate the one-based `slots` this connection's pads drive: a token table that
    /// takes a slot from a connection leaves its page no way to.
    pub fn release_gamepad_slots_for_conn(&self, conn: ConnId, slots: &[u8]) {
        self.gamepads.release_slots(conn, slots);
    }

    /// Take pens on the tablet out of range: `conn`'s, whose tools go with it, or every
    /// pen in range when None.
    pub(crate) fn release_pen(&self, conn: Option<ConnId>) {
        let pens: Vec<(ConnId, bool)> = {
            let mut st = self.state.lock();
            match conn {
                Some(conn) => st
                    .pens
                    .remove(&conn)
                    .map(|_| (conn, true))
                    .into_iter()
                    .collect(),
                None => st
                    .pens
                    .iter_mut()
                    .filter(|(_, near)| **near)
                    .map(|(&pen, near)| {
                        *near = false;
                        (pen, false)
                    })
                    .collect(),
            }
        };
        for (pen, gone) in pens {
            self.inject_pen(PenSample {
                out: true,
                pen,
                gone,
                ..PenSample::default()
            });
        }
    }

    /// Give the Wayland seat's tablet, or the X server's, a pen's sample.
    fn inject_pen(&self, sample: PenSample) {
        if let Some(seat) = &self.seat {
            if let Err(e) = seat.inject_pen(sample) {
                debug!(target: "input", "pen injection failed: {e}");
            }
        } else if let Some(x) = self.x().filter(|x| x.has_pen()) {
            x.send(move |s| s.pen_sample(&sample));
            // The pen moved the pointer, so the next position of the mouse warps it.
            self.state.lock().pointer.stale = true;
        }
    }

    /// A pen's sample on the session's tablet (`pen_available`); elsewhere the mouse it reached
    /// the session as before, its contact the left button.
    pub(crate) async fn send_pen(
        self: &Arc<Self>,
        x: i32,
        y: i32,
        mut sample: PenSample,
        display_id: &str,
    ) {
        if !self.pen_available() {
            if !sample.out {
                let mask = u32::from(sample.contact) * MOUSE_MASK_BIT_PRIMARY;
                self.send_mouse(x, y, mask, 0, false, display_id).await;
            }
            return;
        }
        let (x, y) = self.desktop_pixels(x, y, display_id);
        let Some((x, y)) =
            super::pointer::layout_point(x, y, display_id, &self.host.display_layouts())
        else {
            return;
        };
        (sample.x, sample.y) = (f64::from(x), f64::from(y));
        self.inject_pen(sample);
    }

    /// A page's fingers on the host's touchscreen (`touch_available`): each a number and a stream
    /// position, of which as many count as the screen has contacts.
    fn send_touch(
        &self,
        conn: Option<ConnId>,
        canceled: bool,
        fingers: &[[i64; 3]],
        display_id: &str,
    ) {
        let Some(x) = self.x().filter(|x| x.has_touch()) else {
            return;
        };
        let layouts = self.host.display_layouts();
        let mut sample = TouchSample {
            page: conn.unwrap_or_default(),
            canceled,
            ..TouchSample::default()
        };
        for finger in fingers.iter().take(CONTACTS) {
            let (x, y) = (saturate_i32(finger[1]), saturate_i32(finger[2]));
            let (x, y) = self.desktop_pixels(x, y, display_id);
            let Some(at) = super::pointer::layout_point(x, y, display_id, &layouts) else {
                return;
            };
            sample.fingers.push((finger[0], at));
        }
        x.send(move |s| s.touch_sample(&sample));
        // A finger moves the pointer, so the next position of the mouse warps it.
        self.state.lock().pointer.stale = true;
    }

    /// Take the fingers of `conn`, or of every page, off the touchscreen.
    pub(crate) fn release_touch(&self, conn: Option<ConnId>) {
        if let Some(x) = self.x().filter(|x| x.has_touch()) {
            x.send(move |s| s.cancel_touch(conn));
        }
    }

    /// A point or a distance of a display's stream in the desktop's pixels, for a display whose
    /// capture scales what it streams. The display's origin, which is the desktop's already, is
    /// added after.
    fn desktop_pixels(&self, x: i32, y: i32, display_id: &str) -> (i32, i32) {
        match self.host.video_to_native_scale(display_id) {
            Some((by_x, by_y)) => (scaled(x, by_x), scaled(y, by_y)),
            None => (x, y),
        }
    }

    /// Apply one client pointer message on whichever backend this session uses: move the pointer
    /// (absolute coordinates offset into the named display's region of the combined layout), then
    /// diff `button_mask` against the held state bit by bit, emitting press and release, scroll
    /// clicks, or the Alt+Arrow back and forward chords. The eraser bit (button 5) folds into the
    /// primary button: neither the X core pointer nor `wl_pointer` has an eraser button, so the
    /// eraser clicks and drags like the pen tip, and OR-ing it keeps press and release balanced
    /// when the tip bit is set at the same time. `scroll_magnitude` is the wheel repeat count; 0
    /// marks bits 3 and 4 as back and forward buttons instead of wheel ticks.
    pub(crate) async fn send_mouse(
        self: &Arc<Self>,
        x: i32,
        y: i32,
        button_mask: u32,
        scroll_magnitude: i64,
        relative: bool,
        display_id: &str,
    ) {
        // Client-controlled; unbounded, the X11 scroll loop would stall the X thread.
        let scroll_magnitude = scroll_magnitude.clamp(0, 64) as i32;
        let button_mask = if button_mask & MOUSE_MASK_BIT_ERASER != 0 {
            (button_mask | MOUSE_MASK_BIT_PRIMARY) & !MOUSE_MASK_BIT_ERASER
        } else {
            button_mask
        };
        let layouts = self.host.display_layouts();
        let (x, y) = self.desktop_pixels(x, y, display_id);
        let (mv, previous_mask) = {
            let mut st = self.state.lock();
            let Some(mv) = st.pointer.resolve(x, y, relative, display_id, &layouts) else {
                return;
            };
            (mv, st.pointer.button_mask)
        };
        let changed_bits = (0..8u32)
            .map(|bit| 1u32 << bit)
            .filter(|bit| (previous_mask & bit) != (button_mask & bit));

        if let Some(seat) = self.seat.clone() {
            if !mv.static_relative {
                let motion = if mv.relative {
                    seat.inject_relative_mouse_move(f64::from(mv.x), f64::from(mv.y))
                } else {
                    seat.inject_mouse_move(f64::from(mv.x), f64::from(mv.y))
                };
                match motion {
                    Ok(Some(n)) => self.state.lock().wl_motion = Some(n),
                    Ok(None) => {}
                    Err(e) => debug!(target: "input", "pointer injection failed: {e}"),
                }
            }
            let mag = f64::from(scroll_magnitude.max(1));
            let at = (!mv.relative).then(|| (f64::from(mv.x), f64::from(mv.y)));
            for bit in changed_bits {
                let pressed = button_mask & bit != 0;
                match bit {
                    1 => self.wl_button(at, WL_BTN_LEFT, u32::from(pressed)),
                    2 => self.wl_button(at, WL_BTN_MIDDLE, u32::from(pressed)),
                    4 => self.wl_button(at, WL_BTN_RIGHT, u32::from(pressed)),
                    8 | 16 if !pressed => {}
                    8 if scroll_magnitude > 0 => self.wl_scroll(0.0, 10.0 * mag),
                    16 if scroll_magnitude > 0 => self.wl_scroll(0.0, -10.0 * mag),
                    // Queued behind pending keys like any key event: direct injection could
                    // land between a kd and its ku.
                    8 => self.enqueue_chord(vec![
                        (KEYSYM_ALT_L, true),
                        (KEYSYM_LEFT_ARROW, true),
                        (KEYSYM_LEFT_ARROW, false),
                        (KEYSYM_ALT_L, false),
                    ]),
                    16 => self.enqueue_chord(vec![
                        (KEYSYM_ALT_L, true),
                        (KEYSYM_RIGHT_ARROW, true),
                        (KEYSYM_RIGHT_ARROW, false),
                        (KEYSYM_ALT_L, false),
                    ]),
                    64 if scroll_magnitude > 0 && pressed => self.wl_scroll(-10.0 * mag, 0.0),
                    128 if scroll_magnitude > 0 && pressed => self.wl_scroll(10.0 * mag, 0.0),
                    _ => {}
                }
            }
            self.state.lock().pointer.button_mask = button_mask;
            return;
        }

        let mut actions: Vec<MouseAction> = Vec::new();
        if mv.relative {
            if !mv.static_relative {
                actions.push(MouseAction::Move(mv.x, mv.y));
            }
        } else if mv.position_changed || button_mask != previous_mask {
            // Button transitions warp unconditionally: an application may have moved the
            // pointer, and a press must land where the client aims.
            actions.push(MouseAction::Warp(mv.x, mv.y));
        }
        let mut chords: Vec<[(u32, bool); 4]> = Vec::new();
        for bit in changed_bits {
            let pressed = button_mask & bit != 0;
            match bit {
                1 => actions.push(MouseAction::Button {
                    x_button: XBUTTON_LEFT,
                    evdev: BTN_LEFT,
                    down: pressed,
                }),
                2 => actions.push(MouseAction::Button {
                    x_button: XBUTTON_MIDDLE,
                    evdev: BTN_MIDDLE,
                    down: pressed,
                }),
                4 => actions.push(MouseAction::Button {
                    x_button: XBUTTON_RIGHT,
                    evdev: BTN_RIGHT,
                    down: pressed,
                }),
                8 | 16 if !pressed => {}
                // MOUSE_SCROLL_UP is named for the client button, not the physical direction:
                // bit 3 is wheel-down (X button 5).
                8 if scroll_magnitude > 0 => actions.extend(std::iter::repeat_n(
                    MouseAction::ScrollY(-1),
                    scroll_magnitude.max(1) as usize,
                )),
                16 if scroll_magnitude > 0 => actions.extend(std::iter::repeat_n(
                    MouseAction::ScrollY(1),
                    scroll_magnitude.max(1) as usize,
                )),
                8 => chords.push([
                    (KEYSYM_ALT_L, true),
                    (KEYSYM_LEFT_ARROW, true),
                    (KEYSYM_LEFT_ARROW, false),
                    (KEYSYM_ALT_L, false),
                ]),
                16 => chords.push([
                    (KEYSYM_ALT_L, true),
                    (KEYSYM_RIGHT_ARROW, true),
                    (KEYSYM_RIGHT_ARROW, false),
                    (KEYSYM_ALT_L, false),
                ]),
                64 if scroll_magnitude > 0 && pressed => actions.extend(std::iter::repeat_n(
                    MouseAction::ScrollX(-1),
                    scroll_magnitude.max(1) as usize,
                )),
                128 if scroll_magnitude > 0 && pressed => actions.extend(std::iter::repeat_n(
                    MouseAction::ScrollX(1),
                    scroll_magnitude.max(1) as usize,
                )),
                _ => {}
            }
        }
        self.state.lock().pointer.button_mask = button_mask;
        self.run_mouse_actions(&actions, !mv.relative);
        for chord in chords {
            if self.x().is_some() {
                debug!(target: "input", "Sending Alt+Arrow for the mouse back/forward button");
                for (keysym, down) in chord {
                    self.send_keypress(keysym, down, None).await;
                }
            } else {
                warn!(target: "input", "Keyboard not available for Alt+Arrow.");
            }
        }
    }

    /// Route the X11 pointer actions to the published device, the uinput helper socket, or
    /// XTEST on the X thread; one job and, for an absolute message, one flush.
    fn run_mouse_actions(&self, actions: &[MouseAction], flush_after: bool) {
        for action in actions {
            if let Some(devices) = &self.devices {
                match *action {
                    MouseAction::Move(x, y) => {
                        if x != 0 {
                            devices.pointer(EV_REL, REL_X, x);
                        }
                        if y != 0 {
                            devices.pointer(EV_REL, REL_Y, y);
                        }
                    }
                    MouseAction::ScrollY(n) => devices.pointer(EV_REL, REL_WHEEL, n),
                    MouseAction::ScrollX(n) => devices.pointer(EV_REL, REL_HWHEEL, n),
                    MouseAction::Button { evdev, down, .. } => {
                        devices.pointer(EV_KEY, evdev, i32::from(down))
                    }
                    // Absolute positions are left out: the device declares relative axes.
                    MouseAction::Warp(..) => {}
                }
            }
        }
        // A warp stays on XTEST: the helper's device takes relative axes alone.
        let uinput = !self.cfg.uinput_mouse_socket.is_empty();
        let mut through_x = Vec::with_capacity(actions.len());
        for action in actions {
            if uinput && !matches!(action, MouseAction::Warp(..)) {
                self.uinput_mouse_emit(*action);
            } else {
                through_x.push(*action);
            }
        }
        let Some(x) = self.x() else { return };
        if through_x.is_empty() && !flush_after {
            return;
        }
        let actions = through_x;
        x.send(move |s: &mut XState| {
            let link = s.link();
            for action in &actions {
                match *action {
                    MouseAction::Warp(px, py) => link.fake_motion(
                        px.clamp(-32768, 32767) as i16,
                        py.clamp(-32768, 32767) as i16,
                        false,
                    ),
                    MouseAction::Move(dx, dy) => {
                        link.fake_motion(dx as i16, dy as i16, true);
                        // flush, not sync: XTEST needs no reply and a round trip per move would cost one.
                        link.flush();
                    }
                    MouseAction::ScrollY(n) => {
                        let button = if n > 0 { 4 } else { 5 };
                        for _ in 0..n.abs() {
                            link.fake_button(button, true);
                            link.fake_button(button, false);
                        }
                        link.flush();
                    }
                    MouseAction::ScrollX(n) => {
                        let button = if n > 0 { 7 } else { 6 };
                        for _ in 0..n.abs() {
                            link.fake_button(button, true);
                            link.fake_button(button, false);
                        }
                        link.flush();
                    }
                    MouseAction::Button { x_button, down, .. } => {
                        link.fake_button(x_button, down);
                        link.flush();
                    }
                }
            }
            if flush_after {
                link.flush();
            }
        });
    }

    /// Forward one pointer action to the uinput helper socket as the msgpack
    /// `{"args": [[type, code], value], "kwargs": {...}}` it reads.
    #[cfg(target_os = "linux")]
    fn uinput_mouse_emit(&self, action: MouseAction) {
        #[derive(serde::Serialize)]
        struct Cmd {
            args: ((u16, u16), i32),
            kwargs: std::collections::HashMap<&'static str, bool>,
        }
        let mut events: Vec<((u16, u16), i32, bool)> = Vec::new();
        match action {
            MouseAction::Warp(..) => return,
            MouseAction::Move(x, y) => {
                events.push(((EV_REL, REL_X), x, false));
                events.push(((EV_REL, REL_Y), y, true));
            }
            MouseAction::ScrollY(n) => events.push(((EV_REL, REL_WHEEL), n, true)),
            MouseAction::ScrollX(n) => events.push(((EV_REL, REL_HWHEEL), n, true)),
            MouseAction::Button { evdev, down, .. } => {
                events.push(((EV_KEY, evdev), i32::from(down), true))
            }
        }
        let Ok(socket) = std::os::unix::net::UnixDatagram::unbound() else {
            return;
        };
        for (code, value, syn) in events {
            let mut kwargs = std::collections::HashMap::new();
            if !syn {
                kwargs.insert("syn", false);
            }
            if let Ok(bytes) = rmp_serde::to_vec_named(&Cmd {
                args: (code, value),
                kwargs,
            }) && let Err(e) = socket.send_to(&bytes, &self.cfg.uinput_mouse_socket)
            {
                debug!(target: "input", "uinput mouse socket send failed: {e}");
            }
        }
    }

    /// No helper socket on Windows.
    #[cfg(windows)]
    fn uinput_mouse_emit(&self, _action: MouseAction) {}

    /// Start or stop echoing the pointer to a trackpad page, which draws it from the echo:
    /// `pointer,<display>,<x>,<y>,<scale>,<seq>`, the position in that display's server pixels,
    /// the physical pixels a relative pixel moves it there, and the last of the page's pointer
    /// messages it includes. A session that cannot say where its pointer is (host capture, no
    /// `pointer_location`) answers `pointer,none`, and the page has the cursor composited instead.
    async fn set_pointer_echo(self: &Arc<Self>, conn: Option<ConnId>, on: bool) {
        let Some(conn) = conn else { return };
        self.drop_pointer_echo(conn);
        if !on {
            return;
        }
        let Some(at) = self.pointer_at_rest().await else {
            self.pointer_sink.pointer_echo(conn, "pointer,none");
            return;
        };
        let start_poll = {
            let mut st = self.state.lock();
            let seq = st.pointer_seq.get(&conn).copied().unwrap_or(0);
            st.pointer_echoes.insert(conn, PointerEcho::new(seq));
            let start = !st.echo_poll_running;
            st.echo_poll_running = true;
            start
        };
        self.echo_pointer_to(conn, at);
        if start_poll {
            let me = self.clone();
            tokio::spawn(async move { me.poll_pointer_echoes().await });
        }
    }

    pub(crate) fn drop_pointer_echo(&self, conn: ConnId) {
        let mut st = self.state.lock();
        st.pointer_echoes.remove(&conn);
        if st.pointer_echoes.is_empty() {
            st.echo_trailing_scheduled = false;
        }
    }

    /// Echo a pointer message's move to every trackpad page whose drawn pointer it leaves
    /// behind: at once unless an echo went out under `POINTER_ECHO_MIN` ago, else when that
    /// interval ends.
    fn pointer_moved(self: &Arc<Self>, conn: Option<ConnId>, seq: Option<u64>, dx: i32, dy: i32) {
        let now = Instant::now();
        let due = {
            let mut st = self.state.lock();
            let motion = if self.cfg.is_wayland {
                st.wl_motion
            } else {
                None
            };
            if let (Some(conn), Some(seq)) = (conn, seq)
                && let Some(echo) = st.pointer_echoes.get_mut(&conn)
            {
                echo.applied(motion, seq, f64::from(dx), f64::from(dy));
            }
            st.pointer_moved_at = Some(now);
            st.pointer_echo_at.map(|at| at + POINTER_ECHO_MIN)
        };
        match due {
            Some(due) if now < due => {
                let schedule = {
                    let mut st = self.state.lock();
                    let schedule = !st.echo_trailing_scheduled;
                    st.echo_trailing_scheduled = true;
                    schedule
                };
                if schedule {
                    let me = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep_until(due.into()).await;
                        me.state.lock().echo_trailing_scheduled = false;
                        let at = me.pointer_at();
                        me.echo_pointer(at);
                    });
                }
            }
            _ => {
                let at = self.pointer_at();
                self.echo_pointer(at);
            }
        }
    }

    /// Read a resting pointer again while a trackpad page watches it, so a move no page sent
    /// reaches them too.
    async fn poll_pointer_echoes(self: &Arc<Self>) {
        loop {
            tokio::time::sleep(POINTER_ECHO_POLL).await;
            let (watched, resting) = {
                let st = self.state.lock();
                (
                    !st.pointer_echoes.is_empty(),
                    st.pointer_moved_at
                        .is_none_or(|t| t.elapsed() >= POINTER_ECHO_POLL),
                )
            };
            if !watched {
                break;
            }
            if resting {
                let at = self.pointer_at_rest().await;
                self.echo_pointer(at);
            }
        }
        let reader = {
            let mut st = self.state.lock();
            st.echo_poll_running = false;
            st.pointer_reader.take()
        };
        if let Some(reader) = reader {
            let _ = tokio::task::spawn_blocking(move || reader.close()).await;
        }
    }

    /// Tell every page where the machine moved its pointer itself, `machine_pointer,<x>,<y>` in the
    /// picture's pixels, and `machine_pointer,none` once a page moved it again.
    pub(crate) fn follow_machine_pointer(&self) {
        let Some(machine) = &self.cfg.remote else {
            return;
        };
        let at = machine.moved_pointer();
        {
            let mut st = self.state.lock();
            if st.machine_pointer == at {
                return;
            }
            st.machine_pointer = at;
            // So that a page's move back to where it had the pointer is a move.
            if let Some(at) = at {
                (st.pointer.last_x, st.pointer.last_y) = at;
            }
        }
        let at = at.map_or("none".to_string(), |(x, y)| format!("{x},{y}"));
        self.host
            .send_system_action(None, &format!("machine_pointer,{at}"));
    }

    fn echo_pointer(&self, at: Option<PointerAt>) {
        self.state.lock().pointer_echo_at = Some(Instant::now());
        let Some(at) = at else { return };
        let conns: Vec<ConnId> = self.state.lock().pointer_echoes.keys().copied().collect();
        for conn in conns {
            self.echo_pointer_to(conn, at);
        }
    }

    fn echo_pointer_to(&self, conn: ConnId, at: PointerAt) {
        let (x, y, scale, motion) = at;
        let layouts = self.host.display_layouts();
        let point = display_at(&layouts, x, y);
        let mut st = self.state.lock();
        let Some(echo) = st.pointer_echoes.get_mut(&conn) else {
            return;
        };
        let seq = echo.through(motion);
        // As the page reads them back.
        let (lx, ly, scale) = (one_decimal(point.x), one_decimal(point.y), g_rounded(scale));
        if echo.drawn_at(&point.display, lx, ly) {
            return;
        }
        echo.echoed(&point.display, lx, ly, scale, point.w, point.h);
        let message = echo_message(&point.display, lx, ly, scale, seq);
        drop(st);
        self.pointer_sink.pointer_echo(conn, &message);
    }

    /// Where the pointer is on the desktop while it moves, waiting on nothing: Wayland's
    /// compositor position, X11's tracked one.
    fn pointer_at(&self) -> Option<PointerAt> {
        if self.cfg.is_wayland {
            let (x, y, scale, motion) = self.seat.as_ref()?.pointer_location()?;
            return Some((x, y, scale, Some(motion)));
        }
        let st = self.state.lock();
        Some((
            f64::from(st.pointer.last_x),
            f64::from(st.pointer.last_y),
            1.0,
            None,
        ))
    }

    /// `pointer_at` for a pointer at rest, which on X11 asks the server on a worker thread, so a
    /// warp of an application's own shows; the answer comes after every move sent before it, and
    /// the tracking goes on from it unless the pointer moved while it was asked. None where the
    /// session cannot say where its pointer is. Another machine's is where it was moved last, by a
    /// page or by the machine itself (`follow_machine_pointer`).
    async fn pointer_at_rest(&self) -> Option<PointerAt> {
        if self.cfg.is_wayland || self.cfg.remote.is_some() {
            return self.pointer_at();
        }
        self.x()?;
        let (reader, asked) = {
            let mut st = self.state.lock();
            let reader = st
                .pointer_reader
                .get_or_insert_with(|| {
                    Arc::new(XPointerReader::new(self.cfg.x_display.clone()))
                        as Arc<dyn PointerReader>
                })
                .clone();
            (reader, st.pointer_moved_at)
        };
        let xy = tokio::task::spawn_blocking(move || reader.read())
            .await
            .ok()
            .flatten()?;
        let mut st = self.state.lock();
        if st.pointer_moved_at != asked {
            drop(st);
            return self.pointer_at();
        }
        st.pointer.last_x = i32::from(xy.0);
        st.pointer.last_y = i32::from(xy.1);
        Some((f64::from(xy.0), f64::from(xy.1), 1.0, None))
    }
}
