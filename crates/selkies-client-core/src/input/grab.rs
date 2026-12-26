/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Configurable VM/DOSBox-style keyboard grab/ungrab and fullscreen-release shortcut engine.
//!
//! Native desktop clients need an unambiguous, user-rebindable escape chord that releases
//! keyboard/pointer capture and exits fullscreen without leaking stuck modifier keys (such as
//! `Ctrl` or `Alt`) to the remote desktop. The default preset is [`GrabPreset::CtrlAltG`]
//! because MacBook keyboards lack a physical Right Control key, while power users can switch to
//! [`GrabPreset::RightCtrl`], [`GrabPreset::CtrlShiftAlt`], [`GrabPreset::ScrollLock`], or any
//! [`GrabShortcut::Custom`] chord in UI settings.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::encoder::{key_down, key_release_all, key_up};

/// Modifier key state accompanying a native keyboard event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModifierMask {
    /// Either left or right Control is held.
    pub ctrl: bool,
    /// Either left or right Alt / Option is held.
    pub alt: bool,
    /// Either left or right Shift is held.
    pub shift: bool,
    /// Either left or right Meta / Super / Command is held.
    pub meta: bool,
}

impl ModifierMask {
    /// Returns a compact bitmask (`ctrl=1, alt=2, shift=4, meta=8`) suitable for Selkies `kd`/`ku`.
    #[must_use]
    pub const fn to_wire_bits(self) -> u32 {
        (self.ctrl as u32)
            | ((self.alt as u32) << 1)
            | ((self.shift as u32) << 2)
            | ((self.meta as u32) << 3)
    }

    /// Returns `true` when no modifier is held.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !(self.ctrl || self.alt || self.shift || self.meta)
    }
}

/// Physical/logical trigger key used by [`GrabPreset`] and [`GrabShortcut::Custom`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum GrabKey {
    /// Letter `G` key (used by default `Ctrl+Alt+G`).
    KeyG,
    /// Right Control key (VirtualBox / QEMU style).
    RightCtrl,
    /// Left Control key.
    LeftCtrl,
    /// Right Alt / AltGr key.
    RightAlt,
    /// Left Alt key.
    LeftAlt,
    /// Left Shift key.
    LeftShift,
    /// Right Shift key.
    RightShift,
    /// Scroll Lock key (KVM switch style).
    ScrollLock,
    /// Pause / Break key.
    Pause,
    /// Escape key.
    Escape,
    /// Function key (`1..=12`).
    Function(u8),
    /// Arbitrary ASCII/Unicode character key (matched case-insensitively for ASCII letters).
    Char(char),
    /// Raw X11 keysym fallback for arbitrary keys.
    Keysym(u32),
}

impl GrabKey {
    /// Normalizes ASCII character keys to lowercase for case-insensitive chord matching.
    #[must_use]
    pub fn normalized(self) -> Self {
        match self {
            Self::Char(ch) if ch.eq_ignore_ascii_case(&'g') => Self::KeyG,
            Self::Char(ch) => Self::Char(ch.to_ascii_lowercase()),
            other => other,
        }
    }

    /// Returns `true` if `self` represents a Control, Alt, or Shift modifier key.
    #[must_use]
    pub const fn is_ctrl_alt_shift_modifier(self) -> bool {
        matches!(
            self,
            Self::RightCtrl
                | Self::LeftCtrl
                | Self::RightAlt
                | Self::LeftAlt
                | Self::LeftShift
                | Self::RightShift
        )
    }

    /// Returns a human-readable key label for UI settings and HUD hints.
    #[must_use]
    pub fn display_label(self) -> String {
        match self {
            Self::KeyG => "G".to_owned(),
            Self::RightCtrl => "Right Ctrl".to_owned(),
            Self::LeftCtrl => "Left Ctrl".to_owned(),
            Self::RightAlt => "Right Alt".to_owned(),
            Self::LeftAlt => "Left Alt".to_owned(),
            Self::LeftShift => "Left Shift".to_owned(),
            Self::RightShift => "Right Shift".to_owned(),
            Self::ScrollLock => "Scroll Lock".to_owned(),
            Self::Pause => "Pause".to_owned(),
            Self::Escape => "Esc".to_owned(),
            Self::Function(n) => format!("F{n}"),
            Self::Char(ch) => ch.to_ascii_uppercase().to_string(),
            Self::Keysym(ks) => format!("0x{ks:04X}"),
        }
    }
}

/// Built-in cross-platform grab/ungrab shortcut presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrabPreset {
    /// Cross-platform default (`Ctrl+Alt+G`); works on MacBooks lacking a Right Ctrl key.
    #[default]
    CtrlAltG,
    /// Classic VM host key (`Right Ctrl`).
    RightCtrl,
    /// Modifier-only escape chord (`Ctrl+Shift+Alt`).
    CtrlShiftAlt,
    /// Hardware KVM style toggle (`Scroll Lock`).
    ScrollLock,
}

impl GrabPreset {
    /// Returns a human-readable shortcut label for UI display.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::CtrlAltG => "Ctrl+Alt+G",
            Self::RightCtrl => "Right Ctrl",
            Self::CtrlShiftAlt => "Ctrl+Shift+Alt",
            Self::ScrollLock => "Scroll Lock",
        }
    }
}

/// Serializable user-configurable grab/ungrab shortcut binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GrabShortcut {
    /// One of the built-in cross-platform presets.
    Preset {
        /// Selected preset.
        preset: GrabPreset,
    },
    /// User-defined custom key + modifier binding.
    Custom {
        /// Trigger key.
        key: GrabKey,
        /// Require Control held.
        ctrl: bool,
        /// Require Alt held.
        alt: bool,
        /// Require Shift held.
        shift: bool,
        /// Require Meta / Super / Command held.
        meta: bool,
    },
}

impl Default for GrabShortcut {
    fn default() -> Self {
        Self::Preset {
            preset: GrabPreset::CtrlAltG,
        }
    }
}

impl GrabShortcut {
    /// Convenience constructor wrapping a [`GrabPreset`].
    #[must_use]
    pub const fn from_preset(preset: GrabPreset) -> Self {
        Self::Preset { preset }
    }

    /// Returns a human-readable label (for example `"Ctrl+Alt+G"` or `"Ctrl+Shift+F10"`).
    #[must_use]
    pub fn display_label(self) -> String {
        match self {
            Self::Preset { preset } => preset.display_label().to_owned(),
            Self::Custom {
                key,
                ctrl,
                alt,
                shift,
                meta,
            } => {
                let mut parts = Vec::with_capacity(5);
                if ctrl {
                    parts.push("Ctrl".to_owned());
                }
                if alt {
                    parts.push("Alt".to_owned());
                }
                if shift {
                    parts.push("Shift".to_owned());
                }
                if meta {
                    parts.push("Meta".to_owned());
                }
                parts.push(key.display_label());
                parts.join("+")
            }
        }
    }

    /// Returns whether this shortcut triggers on a `Down` event for `event`.
    fn matches_key_down(self, event: GrabKeyEvent) -> bool {
        let key = event.key.normalized();
        match self {
            Self::Preset {
                preset: GrabPreset::CtrlAltG,
            } => {
                key == GrabKey::KeyG
                    && event.modifiers.ctrl
                    && event.modifiers.alt
                    && !event.modifiers.shift
                    && !event.modifiers.meta
            }
            Self::Preset {
                preset: GrabPreset::RightCtrl,
            } => {
                key == GrabKey::RightCtrl
                    && !event.modifiers.alt
                    && !event.modifiers.shift
                    && !event.modifiers.meta
            }
            Self::Preset {
                preset: GrabPreset::ScrollLock,
            } => key == GrabKey::ScrollLock && event.modifiers.is_empty(),
            Self::Preset {
                preset: GrabPreset::CtrlShiftAlt,
            } => {
                event.modifiers.ctrl
                    && event.modifiers.shift
                    && event.modifiers.alt
                    && !event.modifiers.meta
                    && key.is_ctrl_alt_shift_modifier()
            }
            Self::Custom {
                key: target,
                ctrl,
                alt,
                shift,
                meta,
            } => {
                key == target.normalized()
                    && event.modifiers.ctrl == ctrl
                    && event.modifiers.alt == alt
                    && event.modifiers.shift == shift
                    && event.modifiers.meta == meta
            }
        }
    }
}

/// Direction of a keyboard transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyTransition {
    /// Key was pressed.
    Down,
    /// Key was released.
    Up,
}

/// Input key event fed to [`GrabController::on_key_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrabKeyEvent {
    /// Physical/logical key identity used for shortcut matching.
    pub key: GrabKey,
    /// X11 keysym forwarded to the Selkies server when not consumed by the grab shortcut.
    pub keysym: u32,
    /// Press or release transition.
    pub transition: KeyTransition,
    /// Active modifier keys at the time of the event (including `key` itself if `key` is a
    /// modifier being pressed).
    pub modifiers: ModifierMask,
}

/// Routing decision returned by [`GrabController::on_key_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrabAction {
    /// Forward the formatted Selkies wire verb (`kd,...` or `ku,...`) to the remote session.
    ForwardToRemote {
        /// Wire message ready for `NativeTransport::send_control`.
        wire_verb: String,
    },
    /// The grab shortcut matched and toggled grab state.
    ConsumedToggleGrab {
        /// New grab state (`true` = captured by remote session, `false` = released to local OS).
        grabbed: bool,
        /// `true` when the native window should exit fullscreen as part of ungrabbing.
        exit_fullscreen: bool,
        /// Cleanup wire verbs to send immediately to the remote server (contains `"kr"` on
        /// ungrab so no held modifier keys stay stuck remotely).
        release_verbs: Vec<String>,
    },
    /// Key event was consumed silently (for example the release of a consumed shortcut key).
    ConsumedSilent,
    /// Session is ungrabbed; pass the key event through to the local OS / native UI.
    PassToLocalOs,
}

/// Stateful keyboard grab / fullscreen-release controller.
///
/// Tracks remote-held keysyms, suppresses matching `Up` transitions of consumed shortcut triggers,
/// and guarantees a `"kr"` release-all verb is emitted whenever input is ungrabbed or window
/// focus is lost so zero keys ever remain stuck on the remote desktop.
#[derive(Clone, Debug)]
pub struct GrabController {
    shortcut: GrabShortcut,
    grabbed: bool,
    fullscreen: bool,
    release_fullscreen_on_ungrab: bool,
    remote_held_keys: BTreeSet<u32>,
    suppressed_keys: BTreeSet<u32>,
    modifier_chord_armed: bool,
}

impl Default for GrabController {
    fn default() -> Self {
        Self::new(GrabShortcut::default(), true)
    }
}

impl GrabController {
    /// Creates a new controller with `shortcut` and initial `grabbed` state.
    ///
    /// `release_fullscreen_on_ungrab` defaults to `true` so pressing the grab shortcut in
    /// fullscreen drops both grab and fullscreen cleanly.
    #[must_use]
    pub fn new(shortcut: GrabShortcut, grabbed: bool) -> Self {
        Self {
            shortcut,
            grabbed,
            fullscreen: false,
            release_fullscreen_on_ungrab: true,
            remote_held_keys: BTreeSet::new(),
            suppressed_keys: BTreeSet::new(),
            modifier_chord_armed: false,
        }
    }

    /// Returns the currently configured [`GrabShortcut`].
    #[must_use]
    pub const fn shortcut(&self) -> GrabShortcut {
        self.shortcut
    }

    /// Rebinds the grab shortcut at runtime (for example from UI settings).
    pub fn set_shortcut(&mut self, shortcut: GrabShortcut) {
        self.shortcut = shortcut;
        self.modifier_chord_armed = false;
    }

    /// Returns `true` when input is currently grabbed by the remote session.
    #[must_use]
    pub const fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    /// Returns `true` when the client window is currently marked fullscreen.
    #[must_use]
    pub const fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    /// Updates whether the client window is currently fullscreen.
    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
    }

    /// Controls whether ungrabbing automatically requests exiting fullscreen.
    pub fn set_release_fullscreen_on_ungrab(&mut self, release: bool) {
        self.release_fullscreen_on_ungrab = release;
    }

    /// Returns the number of remote keysyms currently tracked as held down.
    #[must_use]
    pub fn remote_held_count(&self) -> usize {
        self.remote_held_keys.len()
    }

    /// Processes a native key event and returns the resulting [`GrabAction`].
    pub fn on_key_event(&mut self, event: GrabKeyEvent) -> GrabAction {
        let is_mod_only_preset = matches!(
            self.shortcut,
            GrabShortcut::Preset {
                preset: GrabPreset::CtrlShiftAlt
            }
        );

        match event.transition {
            KeyTransition::Up => {
                if is_mod_only_preset
                    && !(event.modifiers.ctrl && event.modifiers.shift && event.modifiers.alt)
                {
                    self.modifier_chord_armed = false;
                }
                if self.suppressed_keys.remove(&event.keysym) {
                    return GrabAction::ConsumedSilent;
                }
                if !self.grabbed {
                    return GrabAction::PassToLocalOs;
                }
                self.remote_held_keys.remove(&event.keysym);
                GrabAction::ForwardToRemote {
                    wire_verb: key_up(event.keysym, event.modifiers.to_wire_bits()),
                }
            }
            KeyTransition::Down => {
                // Ignore auto-repeat while the trigger key is already suppressed.
                if self.suppressed_keys.contains(&event.keysym) {
                    return GrabAction::ConsumedSilent;
                }

                if self.shortcut.matches_key_down(event) {
                    if is_mod_only_preset {
                        if self.modifier_chord_armed {
                            return GrabAction::ConsumedSilent;
                        }
                        self.modifier_chord_armed = true;
                    }
                    self.suppressed_keys.insert(event.keysym);
                    return self.toggle_grab();
                }

                if !self.grabbed {
                    return GrabAction::PassToLocalOs;
                }

                self.remote_held_keys.insert(event.keysym);
                GrabAction::ForwardToRemote {
                    wire_verb: key_down(event.keysym, event.modifiers.to_wire_bits()),
                }
            }
        }
    }

    /// Handles local window focus loss: ungrabs, clears tracked held keys, and returns `Some("kr")`
    /// whenever the remote session might have held keys.
    pub fn on_focus_lost(&mut self) -> Option<String> {
        let had_remote_state = self.grabbed || !self.remote_held_keys.is_empty();
        self.grabbed = false;
        self.remote_held_keys.clear();
        self.suppressed_keys.clear();
        self.modifier_chord_armed = false;
        had_remote_state.then(key_release_all)
    }

    /// Toggles grab state, emitting `"kr"` and optional fullscreen release when ungrabbing.
    fn toggle_grab(&mut self) -> GrabAction {
        self.grabbed = !self.grabbed;
        if self.grabbed {
            GrabAction::ConsumedToggleGrab {
                grabbed: true,
                exit_fullscreen: false,
                release_verbs: Vec::new(),
            }
        } else {
            self.remote_held_keys.clear();
            let exit_fullscreen = self.fullscreen && self.release_fullscreen_on_ungrab;
            if exit_fullscreen {
                self.fullscreen = false;
            }
            GrabAction::ConsumedToggleGrab {
                grabbed: false,
                exit_fullscreen,
                release_verbs: vec![key_release_all()],
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XK_CONTROL_L: u32 = 0xffe3;
    const XK_CONTROL_R: u32 = 0xffe4;
    const XK_ALT_L: u32 = 0xffe9;
    const XK_SHIFT_L: u32 = 0xffe1;
    const XK_SCROLL_LOCK: u32 = 0xff14;
    const XK_G: u32 = 0x0067;
    const XK_A: u32 = 0x0061;
    const XK_F10: u32 = 0xffc7;

    #[test]
    fn ctrl_alt_g_ungrabs_releases_fullscreen_and_emits_kr_with_zero_stuck_keys() {
        let mut ctrl = GrabController::default();
        ctrl.set_fullscreen(true);
        assert!(ctrl.is_grabbed());
        assert!(ctrl.is_fullscreen());

        // User holds Left Ctrl, then Left Alt (both forwarded to remote).
        let a1 = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::LeftCtrl,
            keysym: XK_CONTROL_L,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            a1,
            GrabAction::ForwardToRemote {
                wire_verb: format!("kd,{XK_CONTROL_L},1")
            }
        );

        let a2 = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::LeftAlt,
            keysym: XK_ALT_L,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            a2,
            GrabAction::ForwardToRemote {
                wire_verb: format!("kd,{XK_ALT_L},3")
            }
        );
        assert_eq!(ctrl.remote_held_count(), 2);

        // Pressing G completes Ctrl+Alt+G: ungrabs, exits fullscreen, emits `kr`, clears held keys.
        let toggle = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::KeyG,
            keysym: XK_G,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            toggle,
            GrabAction::ConsumedToggleGrab {
                grabbed: false,
                exit_fullscreen: true,
                release_verbs: vec!["kr".to_owned()],
            }
        );
        assert!(!ctrl.is_grabbed());
        assert!(!ctrl.is_fullscreen());
        assert_eq!(ctrl.remote_held_count(), 0);

        // Key-up of G is silently consumed (never leaked to remote or OS).
        let g_up = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::KeyG,
            keysym: XK_G,
            transition: KeyTransition::Up,
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(g_up, GrabAction::ConsumedSilent);

        // Normal keys while ungrabbed pass straight to local OS.
        let local_a = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::Char('a'),
            keysym: XK_A,
            transition: KeyTransition::Down,
            modifiers: ModifierMask::default(),
        });
        assert_eq!(local_a, GrabAction::PassToLocalOs);

        // Pressing Ctrl+Alt+G again re-grabs cleanly.
        let regrab = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::KeyG,
            keysym: XK_G,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                alt: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            regrab,
            GrabAction::ConsumedToggleGrab {
                grabbed: true,
                exit_fullscreen: false,
                release_verbs: Vec::new(),
            }
        );
        assert!(ctrl.is_grabbed());
    }

    #[test]
    fn right_ctrl_and_scroll_lock_presets_toggle_without_leaking_key_up() {
        let mut ctrl = GrabController::new(GrabShortcut::from_preset(GrabPreset::RightCtrl), true);
        let down = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::RightCtrl,
            keysym: XK_CONTROL_R,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            down,
            GrabAction::ConsumedToggleGrab {
                grabbed: false,
                exit_fullscreen: false,
                release_verbs: vec!["kr".to_owned()],
            }
        );
        // Key repeat of RightCtrl while held stays silently consumed.
        let repeat = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::RightCtrl,
            keysym: XK_CONTROL_R,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(repeat, GrabAction::ConsumedSilent);

        let up = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::RightCtrl,
            keysym: XK_CONTROL_R,
            transition: KeyTransition::Up,
            modifiers: ModifierMask::default(),
        });
        assert_eq!(up, GrabAction::ConsumedSilent);

        // Switch preset to ScrollLock at runtime.
        ctrl.set_shortcut(GrabShortcut::from_preset(GrabPreset::ScrollLock));
        let regrab = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::ScrollLock,
            keysym: XK_SCROLL_LOCK,
            transition: KeyTransition::Down,
            modifiers: ModifierMask::default(),
        });
        assert_eq!(
            regrab,
            GrabAction::ConsumedToggleGrab {
                grabbed: true,
                exit_fullscreen: false,
                release_verbs: Vec::new(),
            }
        );
    }

    #[test]
    fn custom_chord_and_ctrl_shift_alt_serialize_and_trigger_accurately() {
        let custom = GrabShortcut::Custom {
            key: GrabKey::Function(10),
            ctrl: true,
            alt: false,
            shift: true,
            meta: false,
        };
        assert_eq!(custom.display_label(), "Ctrl+Shift+F10");
        let json = serde_json::to_string(&custom).expect("serialize custom shortcut");
        let parsed: GrabShortcut =
            serde_json::from_str(&json).expect("deserialize custom shortcut");
        assert_eq!(parsed, custom);

        let mut ctrl = GrabController::new(parsed, true);
        let toggle = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::Function(10),
            keysym: XK_F10,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                shift: true,
                ..ModifierMask::default()
            },
        });
        assert_eq!(
            toggle,
            GrabAction::ConsumedToggleGrab {
                grabbed: false,
                exit_fullscreen: false,
                release_verbs: vec!["kr".to_owned()],
            }
        );

        // Verify Ctrl+Shift+Alt modifier-only preset triggers once and re-arms on lift.
        ctrl.set_shortcut(GrabShortcut::from_preset(GrabPreset::CtrlShiftAlt));
        let mod_regrab = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::LeftAlt,
            keysym: XK_ALT_L,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                shift: true,
                alt: true,
                meta: false,
            },
        });
        assert_eq!(
            mod_regrab,
            GrabAction::ConsumedToggleGrab {
                grabbed: true,
                exit_fullscreen: false,
                release_verbs: Vec::new(),
            }
        );
        // Repeating Shift while still held does not double-toggle.
        let repeat_mod = ctrl.on_key_event(GrabKeyEvent {
            key: GrabKey::LeftShift,
            keysym: XK_SHIFT_L,
            transition: KeyTransition::Down,
            modifiers: ModifierMask {
                ctrl: true,
                shift: true,
                alt: true,
                meta: false,
            },
        });
        assert_eq!(repeat_mod, GrabAction::ConsumedSilent);

        // Focus loss always emits `kr` and releases grab cleanly.
        assert_eq!(ctrl.on_focus_lost(), Some("kr".to_owned()));
        assert!(!ctrl.is_grabbed());
    }
}
