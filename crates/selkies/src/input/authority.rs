/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Input authority: who may send each verb of the message dialect. Both transports apply it to
//! every message they act on, and the dispatcher applies it again to every message it is handed,
//! so a modified client cannot inject input a controller did not grant, whichever path carries
//! its message.
//!
//! [`VERBS`] names every verb a page may send and the least its sender needs: any page, a
//! collaborator (a controller, or a viewer holding the active mk token while `enable_collab` is
//! on, which adds the keyboard, mouse, and clipboard set, `co` included because IME commits and
//! atomic typing arrive that way), or a controller. A verb it does not name is refused from
//! everyone, so a verb a handler learns does nothing until its entry says who may send it. In
//! secure mode (a master token is set) the verbs that drive the session are further held to the
//! token check for input: the active mk-token holder, or a controller-role token while no mk
//! token is provisioned. A read-only viewer's blur reset and a trackpad page's pointer echo
//! request are normal operation and are dropped without a warning. A `js,` message names its own
//! gamepad index, so `gamepad::slot_denied` decides separately whether its sender holds that
//! slot.

use serde_json::Value as Json;

use crate::core::Role;
use crate::gamepad::slot_denied;

/// The least a sender needs to send a verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Any page of the session, a read-only viewer's included.
    Viewer,
    /// A controller, or a viewer holding the active mk token while `enable_collab` is on.
    Collaborator,
    /// A controller.
    Controller,
}

/// One verb of the dialect: who may send it, whether secure mode also holds it to the token
/// check for input, and whether a read-only viewer's copy is dropped without a warning.
#[derive(Clone, Copy, Debug)]
pub struct Verb {
    pub name: &'static str,
    pub need: Need,
    pub drives_session: bool,
    pub viewer_noise: bool,
}

const fn verb(name: &'static str, need: Need) -> Verb {
    Verb {
        name,
        need,
        drives_session: false,
        viewer_noise: false,
    }
}

const fn drives(name: &'static str, need: Need) -> Verb {
    Verb {
        name,
        need,
        drives_session: true,
        viewer_noise: false,
    }
}

const fn noise(name: &'static str) -> Verb {
    Verb {
        name,
        need: Need::Collaborator,
        drives_session: true,
        viewer_noise: true,
    }
}

/// Every verb a page may send, whichever transport carries it.
pub const VERBS: &[Verb] = &[
    verb("SETTINGS", Need::Viewer),
    verb("START_VIDEO", Need::Viewer),
    // A viewer must pause its own feed on tab hide, or a broadcast pause can never trigger.
    verb("STOP_VIDEO", Need::Viewer),
    verb("REQUEST_KEYFRAME", Need::Viewer),
    verb("js", Need::Viewer),
    drives("kd", Need::Collaborator),
    drives("ku", Need::Collaborator),
    drives("kh", Need::Collaborator),
    noise("kr"),
    drives("m", Need::Collaborator),
    drives("m2", Need::Collaborator),
    drives("pn", Need::Collaborator),
    drives("tc", Need::Collaborator),
    drives("sf", Need::Collaborator),
    drives("sfe", Need::Collaborator),
    drives("co", Need::Collaborator),
    noise("_pointer_echo"),
    drives("cws", Need::Collaborator),
    drives("cbs", Need::Collaborator),
    drives("cwd", Need::Collaborator),
    drives("cbd", Need::Collaborator),
    drives("cwe", Need::Collaborator),
    drives("cbe", Need::Collaborator),
    drives("clipboard_secret", Need::Collaborator),
    drives("cw", Need::Collaborator),
    drives("cb", Need::Collaborator),
    noise("cr"),
    drives("REQUEST_CLIPBOARD", Need::Collaborator),
    drives("cmd", Need::Controller),
    drives("apps", Need::Controller),
    drives("media", Need::Controller),
    drives("agent", Need::Controller),
    drives("midi", Need::Controller),
    drives("vm", Need::Controller),
    drives("wm", Need::Controller),
    drives("vnc", Need::Controller),
    verb("_ebc", Need::Controller),
    verb("p", Need::Controller),
    verb("SET_NATIVE_CURSOR_RENDERING", Need::Controller),
    verb("vp", Need::Controller),
    verb("r", Need::Controller),
    verb("s", Need::Controller),
    verb("vb", Need::Controller),
    verb("ab", Need::Controller),
    verb("_arg_fps", Need::Controller),
    verb("_f", Need::Controller),
    verb("_l", Need::Controller),
    verb("_rc", Need::Controller),
    verb("_crf", Need::Controller),
    verb("_stats", Need::Controller),
    verb("_stats_video", Need::Controller),
    verb("_stats_audio", Need::Controller),
    verb("pong", Need::Controller),
    verb("CLIENT_FRAME_ACK", Need::Controller),
    verb("DECODE_PACE", Need::Controller),
    verb("LOST_FRAME", Need::Controller),
    verb("PAGE_HIDDEN", Need::Controller),
    verb("PAGE_SHOWN", Need::Controller),
    verb("START_AUDIO", Need::Controller),
    verb("STOP_AUDIO", Need::Controller),
];

/// The entry of the verb `msg` opens with, its text up to the first comma or space.
pub fn verb_of(msg: &str) -> Option<&'static Verb> {
    let name = msg.split([',', ' ']).next().unwrap_or("");
    VERBS.iter().find(|v| v.name == name)
}

/// A person at work through a page: a key pressed, the pointer, a pen, or a finger moved or
/// pressed, a gamepad's button, an IME's text. Key releases, a blur's resets, a gamepad's axes,
/// which a drifting stick or trigger moves on its own, and what a page sends by itself (acks,
/// stats, sizes) are none of it.
pub const PAGE_USE_PREFIXES: &[&str] = &["kd,", "m,", "m2,", "pn,", "tc,", "js,b,", "co,"];

/// Whether `msg` starts with any of `prefixes`.
pub fn starts_with_any(msg: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| msg.starts_with(p))
}

/// Whether a page's message is its user acting through it (`PAGE_USE_PREFIXES`, or a key pressed
/// on a MIDI device), which hands a display to the page in use.
pub fn page_put_to_use(msg: &str) -> bool {
    starts_with_any(msg, PAGE_USE_PREFIXES) || presses_midi_key(msg)
}

/// Whether `msg` is a note on of a page's MIDI device, at a velocity, since one at 0 lets the key
/// go. The rest of what a device sends it also sends by itself, as a clock or a worn pedal does.
fn presses_midi_key(msg: &str) -> bool {
    let note = msg
        .strip_prefix("midi,m,")
        .and_then(|fields| fields.split(',').nth(2));
    note.is_some_and(|hex| hex.starts_with('9') && !hex.ends_with("00"))
}

/// What a transport knows about a message's sender, as the gates read it; each transport
/// answers it from its live token table whenever a message is admitted, so a revocation or a
/// re-slot lands on the next message.
#[derive(Clone, Debug, Default)]
pub struct Sender {
    /// The connection's role; unknown reads as a viewer, the fail-safe.
    pub role: Option<Role>,
    /// Whether the sender's token is the active mk token (the collaborator test, before
    /// `enable_collab` is consulted).
    pub holds_mk_token: bool,
    /// Secure mode's token-level input authority: the active mk-token holder, or a
    /// controller-role token while no mk token is provisioned.
    pub input_authorized: bool,
    /// The slot a `js,` message is held to, as `gamepad::token_slots` reads it; None when the
    /// sender holds none.
    pub slot: Option<Json>,
    /// Whether the connection shares a display it does not own: the display's owner sizes it
    /// and sets its density, so its `r,` and `s,` are dropped.
    pub co_controller: bool,
}

/// What the gates decided about a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The handler may act on it.
    Allowed,
    /// Refused as normal operation; nothing is logged.
    DroppedSilently,
    /// A viewer sent what its role may not.
    UnauthorizedViewer,
    /// Secure-mode input from a token without input authority.
    UnauthorizedSecure,
    /// A `js,` message for a slot the sender does not hold.
    GamepadSlot,
    /// A verb [`VERBS`] does not name.
    UnknownVerb,
}

/// What the log calls a client's message: its verb, where [`VERBS`] has it, and its length. The
/// rest may be what the user typed or copied, and so may be a word no verb is.
pub fn message_kind(msg: &str) -> String {
    let name = verb_of(msg).map_or("no known verb", |v| v.name);
    format!("{name}, {} bytes", msg.len())
}

impl Admission {
    /// Log a refusal under `target`: a refused viewer and an unknown verb at WARN, a secure-mode
    /// refusal, which every move of a page whose token lacks input authority meets, at DEBUG.
    pub fn log_refusal(self, target: &str, from: &str, msg: &str) {
        let head = message_kind(msg);
        match self {
            Admission::Allowed | Admission::DroppedSilently => {}
            Admission::UnauthorizedViewer => {
                log::warn!(target: target, "DENIED unauthorized message from viewer {from}: {head}")
            }
            Admission::UnauthorizedSecure => {
                log::debug!(target: target, "Dropping secure-mode input from {from} without input authority: {head}")
            }
            Admission::GamepadSlot => {
                log::warn!(target: target, "DENIED gamepad input from {from}: {head} is not for a slot it holds")
            }
            Admission::UnknownVerb => {
                log::warn!(target: target, "Dropping unknown message from {from}: {head}")
            }
        }
    }
}

/// Whether `sender`'s role meets `need`.
pub fn permits(need: Need, sender: &Sender, collab_enabled: bool) -> bool {
    let controller = sender.role == Some(Role::Controller);
    match need {
        Need::Viewer => true,
        Need::Collaborator => controller || (collab_enabled && sender.holds_mk_token),
        Need::Controller => controller,
    }
}

/// Whether `sender` may feed the session's microphone: whoever may type may speak.
pub fn may_feed_microphone(sender: &Sender, collab_enabled: bool) -> bool {
    permits(Need::Collaborator, sender, collab_enabled)
}

/// Admit or refuse one client message by its verb's entry and the sender's role and tokens.
///
/// Args:
///   msg: The raw message.
///   sender: What the transport knows about the connection.
///   is_secure: Whether a master token is set.
///   collab_enabled: The `enable_collab` setting.
pub fn admit(msg: &str, sender: &Sender, is_secure: bool, collab_enabled: bool) -> Admission {
    let Some(verb) = verb_of(msg) else {
        return Admission::UnknownVerb;
    };
    let role = sender.role.unwrap_or(Role::Viewer);
    if !permits(verb.need, sender, collab_enabled) {
        return if verb.viewer_noise {
            Admission::DroppedSilently
        } else {
            Admission::UnauthorizedViewer
        };
    }
    if is_secure && !sender.input_authorized && verb.drives_session {
        return Admission::UnauthorizedSecure;
    }
    if slot_denied(msg, role, sender.slot.as_ref(), is_secure) {
        return Admission::GamepadSlot;
    }
    if sender.co_controller && (verb.name == "r" || verb.name == "s") {
        return Admission::DroppedSilently;
    }
    Admission::Allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_gates() {
        let viewer = Sender {
            role: Some(Role::Viewer),
            ..Default::default()
        };
        assert_eq!(
            admit("kd,97", &viewer, false, true),
            Admission::UnauthorizedViewer
        );
        assert_eq!(
            admit("kr", &viewer, false, true),
            Admission::DroppedSilently
        );
        assert_eq!(
            admit("cr", &viewer, false, true),
            Admission::DroppedSilently
        );
        assert_eq!(
            admit("_pointer_echo,1", &viewer, false, true),
            Admission::DroppedSilently,
            "a read-only viewer's request is dropped without a warning"
        );
        assert_eq!(
            admit("sf,1,1", &viewer, false, true),
            Admission::UnauthorizedViewer,
            "a read-only viewer may not send a finger's scroll"
        );
        assert_eq!(
            admit("STOP_VIDEO", &viewer, false, true),
            Admission::Allowed
        );
        assert_eq!(
            admit("cmd,ls", &Sender::default(), false, true),
            Admission::UnauthorizedViewer,
            "an unknown role reads as a viewer"
        );
        let collab = Sender {
            role: Some(Role::Viewer),
            holds_mk_token: true,
            input_authorized: true,
            ..Default::default()
        };
        assert_eq!(
            admit("_pointer_echo,1", &collab, false, true),
            Admission::Allowed,
            "a collaborator may ask for the echo"
        );
        assert_eq!(
            admit("sf,1,1", &collab, false, true),
            Admission::Allowed,
            "a collaborator may send a finger's scroll"
        );
        assert_eq!(admit("sfe", &collab, false, true), Admission::Allowed);
        assert_eq!(admit("co,end,x", &collab, false, true), Admission::Allowed);
        assert_eq!(
            admit("sf,1,1", &collab, false, false),
            Admission::UnauthorizedViewer,
            "the extras need enable_collab on"
        );
        assert_eq!(
            admit("cmd,ls", &collab, false, true),
            Admission::UnauthorizedViewer,
            "cmd stays controller-only"
        );
    }

    #[test]
    fn secure_gamepad_and_owner_gates() {
        let controller = Sender {
            role: Some(Role::Controller),
            ..Default::default()
        };
        assert_eq!(
            admit("kd,97", &controller, true, true),
            Admission::UnauthorizedSecure
        );
        assert_eq!(
            admit("cmd,ls", &controller, true, true),
            Admission::UnauthorizedSecure
        );
        assert_eq!(admit("kd,97", &controller, false, true), Admission::Allowed);
        assert_eq!(
            admit("js,b,0,1,1", &controller, false, true),
            Admission::Allowed,
            "a legacy controller is left unrestricted"
        );
        assert_eq!(
            admit("js,b,0,1,1", &controller, true, true),
            Admission::GamepadSlot
        );
        let player = Sender {
            role: Some(Role::Viewer),
            slot: Some(serde_json::json!(2)),
            ..Default::default()
        };
        assert_eq!(admit("js,b,1,1,1", &player, true, true), Admission::Allowed);
        assert_eq!(
            admit("js,b,0,1,1", &player, true, true),
            Admission::GamepadSlot
        );
        let shared = Sender {
            role: Some(Role::Controller),
            co_controller: true,
            ..Default::default()
        };
        assert_eq!(
            admit("r,1920x1080", &shared, false, true),
            Admission::DroppedSilently
        );
        assert_eq!(
            admit("s,1.5", &shared, false, true),
            Admission::DroppedSilently
        );
        assert_eq!(admit("kd,97", &shared, false, true), Admission::Allowed);
        assert!(page_put_to_use("kd,97") && !page_put_to_use("ku,97"));
    }

    /// A pen's moves go out as `pn` where a mouse's go out as `m`, so a page drawn on with one is
    /// as much in use as a page a mouse moves over.
    #[test]
    fn a_pen_puts_its_page_to_use() {
        assert!(page_put_to_use("pn,100,50,0.5,30,-20,370,1,0"));
        assert!(page_put_to_use("tc,0,1,100,50,7"), "as one touched is");
    }

    /// Someone who plays on a page's MIDI device is at work through the page. A key let go of, as
    /// a note off or a note on without velocity, says as little of it as a key's release, and a
    /// pedal, a fader, a clock and the device's coming and going say nothing.
    #[test]
    fn a_midi_key_puts_its_page_to_use() {
        assert!(page_put_to_use("midi,m,3,1250000,903c40"));
        for other in [
            "midi,m,3,1250000,803c40",
            "midi,m,3,1250000,903c00",
            "midi,m,3,1250000,b04040",
            "midi,m,3,1250000,f8",
            "midi,m,9",
            "midi,c,9,UGlhbm8=,9",
            "midi,d,9",
        ] {
            assert!(!page_put_to_use(other), "{other}");
        }
    }

    fn names(filter: impl Fn(&Verb) -> bool) -> Vec<&'static str> {
        let mut out: Vec<&str> = VERBS.iter().filter(|v| filter(v)).map(|v| v.name).collect();
        out.sort_unstable();
        out
    }

    /// What a read-only viewer and a collaborator may send is the threat model's rule: widening
    /// either is a maintainer's call, so it has to change here as well as in the table.
    #[test]
    fn the_viewer_and_collaborator_sets_are_pinned() {
        assert_eq!(
            names(|v| v.need == Need::Viewer),
            [
                "REQUEST_KEYFRAME",
                "SETTINGS",
                "START_VIDEO",
                "STOP_VIDEO",
                "js"
            ]
        );
        assert_eq!(
            names(|v| v.need == Need::Collaborator),
            [
                "REQUEST_CLIPBOARD",
                "_pointer_echo",
                "cb",
                "cbd",
                "cbe",
                "cbs",
                "clipboard_secret",
                "co",
                "cr",
                "cw",
                "cwd",
                "cwe",
                "cws",
                "kd",
                "kh",
                "kr",
                "ku",
                "m",
                "m2",
                "pn",
                "sf",
                "sfe",
                "tc"
            ]
        );
        assert_eq!(
            names(|v| v.need == Need::Controller && v.drives_session),
            ["agent", "apps", "cmd", "media", "midi", "vm", "vnc", "wm"]
        );
        let mut seen = std::collections::HashSet::new();
        assert!(
            VERBS.iter().all(|v| seen.insert(v.name)),
            "each verb has one entry"
        );
    }

    #[test]
    fn every_entry_is_enforced_for_every_sender() {
        let viewer = Sender {
            role: Some(Role::Viewer),
            ..Default::default()
        };
        let collaborator = Sender {
            role: Some(Role::Viewer),
            holds_mk_token: true,
            input_authorized: true,
            ..Default::default()
        };
        let controller = Sender {
            role: Some(Role::Controller),
            input_authorized: true,
            ..Default::default()
        };
        let unauthorized = Sender {
            role: Some(Role::Controller),
            ..Default::default()
        };
        for v in VERBS.iter().filter(|v| v.name != "js") {
            let msg = format!("{},1", v.name);
            let viewer_ok = admit(&msg, &viewer, false, true) == Admission::Allowed;
            assert_eq!(viewer_ok, v.need == Need::Viewer, "a viewer's {msg}");
            assert_eq!(
                admit(&msg, &Sender::default(), false, true) == Admission::Allowed,
                viewer_ok,
                "an unknown role is a viewer: {msg}"
            );
            assert_eq!(
                admit(&msg, &collaborator, false, true) == Admission::Allowed,
                v.need != Need::Controller,
                "a collaborator's {msg}"
            );
            assert_eq!(
                admit(&msg, &collaborator, false, false) == Admission::Allowed,
                viewer_ok,
                "a collaborator without enable_collab is a viewer: {msg}"
            );
            assert_eq!(
                admit(&msg, &controller, true, true),
                Admission::Allowed,
                "a controller with input authority: {msg}"
            );
            assert_eq!(
                admit(&msg, &unauthorized, true, true) == Admission::UnauthorizedSecure,
                v.drives_session,
                "secure mode without input authority: {msg}"
            );
            assert_eq!(admit(&msg, &unauthorized, false, true), Admission::Allowed);
        }
    }

    #[test]
    fn an_unnamed_verb_is_refused_from_everyone() {
        let controller = Sender {
            role: Some(Role::Controller),
            input_authorized: true,
            ..Default::default()
        };
        for msg in [
            "shell,id",
            "cmdx,id",
            "",
            ",kd",
            "KD,97",
            "kd97",
            "START_VIDEOS",
        ] {
            assert_eq!(
                admit(msg, &controller, false, true),
                Admission::UnknownVerb,
                "{msg:?}"
            );
        }
        assert_eq!(verb_of("co,end,x").map(|v| v.name), Some("co"));
        assert_eq!(verb_of("LOST_FRAME 7").map(|v| v.name), Some("LOST_FRAME"));
    }

    /// Every verb the dispatcher acts on has an entry: one it learned without one is refused
    /// before it is reached, so this is what says which entry it lacks.
    #[test]
    fn every_dispatched_verb_has_an_entry() {
        let source = include_str!("dispatch.rs");
        let start = source
            .find("async fn dispatch_message")
            .expect("the dispatcher");
        let body = &source[start..];
        let end = body.find("\n    }\n").expect("its end");
        let mut found = Vec::new();
        for line in body[..end].lines() {
            let arm_indent = line.len() - line.trim_start().len() == 12;
            let line = line.trim_start();
            if !arm_indent || !(line.starts_with('"') || line.starts_with("| \"")) {
                continue;
            }
            let arm = line.split(" if ").next().unwrap_or(line);
            let arm = arm.split("=>").next().unwrap_or(arm);
            for (i, part) in arm.split('"').enumerate() {
                if i % 2 == 1 {
                    found.push(part.to_string());
                }
            }
        }
        assert!(found.len() > 30, "the scan reads the arms: {found:?}");
        let missing: Vec<&String> = found.iter().filter(|n| verb_of(n).is_none()).collect();
        assert!(missing.is_empty(), "no entry in VERBS for {missing:?}");
    }
}
