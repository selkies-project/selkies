/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform `gilrs` gamepad poller and force-feedback rumble driver.
//!
//! Reads up to [`MAX_GAMEPAD_SLOTS`] physical controllers via `gilrs`, normalizes button and
//! analog axis readings into W3C / Selkies standard layout (negating `gilrs`'s upward-positive Y
//! stick axes to Selkies' downward-positive convention), feeds [`GamepadStateTracker`] for deadzone
//! filtering and diffed `js,*` wire verb generation, mirrors snapshots for `selkies-ui`'s gamepad
//! visualizer, and triggers dual-motor force-feedback effects on inbound [`RumbleCommand`]s.
//! Degrades gracefully to a silent no-op if `gilrs` initialization fails in headless environments.

use std::time::{Duration, Instant};

use selkies_client_core::input::{
    GamepadSnapshot as WireGamepadSnapshot, GamepadStateTracker, MAX_GAMEPAD_SLOTS, RumbleCommand,
    STANDARD_AXIS_COUNT, STANDARD_BUTTON_COUNT,
};
use selkies_ui::state::GamepadSnapshot as UiGamepadSnapshot;

#[cfg(not(target_family = "wasm"))]
use gilrs::ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Replay, Ticks};
#[cfg(not(target_family = "wasm"))]
use gilrs::{Axis, Button, EventType, Gamepad, GamepadId, Gilrs};

/// Output produced by one [`GamepadEngine::poll`] cycle.
#[derive(Clone, Debug, Default)]
pub struct GamepadPollOutput {
    /// Diffed Selkies `js,c` / `js,d` / `js,b` / `js,a` / `js,h` control-plane verbs.
    pub wire_verbs: Vec<String>,
    /// Live snapshots formatted for `selkies-ui`'s gamepad visualizer.
    pub ui_snapshots: Vec<UiGamepadSnapshot>,
}

/// Cross-platform gamepad polling and haptic rumble engine.
pub struct GamepadEngine {
    #[cfg(not(target_family = "wasm"))]
    gilrs: Option<Gilrs>,
    #[cfg(not(target_family = "wasm"))]
    slot_ids: [Option<GamepadId>; MAX_GAMEPAD_SLOTS],
    #[cfg(not(target_family = "wasm"))]
    active_effects: Vec<(Instant, Effect)>,
    tracker: GamepadStateTracker,
    enabled: bool,
    rumble_enabled: bool,
    last_heartbeat: Instant,
}

impl std::fmt::Debug for GamepadEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GamepadEngine")
            .field("available", &self.is_available())
            .field("enabled", &self.enabled)
            .field("rumble_enabled", &self.rumble_enabled)
            .finish()
    }
}

impl Default for GamepadEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadEngine {
    /// Initializes the `gilrs` backend, degrading gracefully to a no-op if controller enumeration
    /// is unavailable (headless CI, container, or sandbox).
    #[must_use]
    pub fn new() -> Self {
        #[cfg(not(target_family = "wasm"))]
        let gilrs = match Gilrs::new() {
            Ok(g) => Some(g),
            Err(err) => {
                log::debug!(
                    target: "gamepad",
                    "gilrs unavailable (continuing without physical gamepads): {err}"
                );
                None
            }
        };

        Self {
            #[cfg(not(target_family = "wasm"))]
            gilrs,
            #[cfg(not(target_family = "wasm"))]
            slot_ids: [None; MAX_GAMEPAD_SLOTS],
            #[cfg(not(target_family = "wasm"))]
            active_effects: Vec::new(),
            tracker: GamepadStateTracker::default(),
            enabled: true,
            rumble_enabled: true,
            last_heartbeat: Instant::now(),
        }
    }

    /// Creates a headless no-op [`GamepadEngine`] without opening OS gamepad devices (for tests).
    #[must_use]
    pub fn new_headless() -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            gilrs: None,
            #[cfg(not(target_family = "wasm"))]
            slot_ids: [None; MAX_GAMEPAD_SLOTS],
            #[cfg(not(target_family = "wasm"))]
            active_effects: Vec::new(),
            tracker: GamepadStateTracker::default(),
            enabled: true,
            rumble_enabled: true,
            last_heartbeat: Instant::now(),
        }
    }

    /// Returns `true` when the underlying OS gamepad subsystem initialized cleanly.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.gilrs.is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Enables or disables gamepad forwarding, emitting `js,d` disconnect verbs when turned off.
    pub fn set_enabled(&mut self, enabled: bool) -> Vec<String> {
        self.enabled = enabled;
        if !enabled {
            #[cfg(not(target_family = "wasm"))]
            {
                self.slot_ids = [None; MAX_GAMEPAD_SLOTS];
            }
            return self.tracker.disconnect_all();
        }
        Vec::new()
    }

    /// Enables or disables haptic rumble playback.
    pub fn set_rumble_enabled(&mut self, enabled: bool) {
        self.rumble_enabled = enabled;
        #[cfg(not(target_family = "wasm"))]
        if !enabled {
            self.active_effects.clear();
        }
    }

    /// Polls all connected physical gamepads and returns diffed wire verbs plus UI snapshots.
    pub fn poll(&mut self) -> GamepadPollOutput {
        let mut out = GamepadPollOutput::default();
        if !self.enabled {
            return out;
        }

        #[cfg(not(target_family = "wasm"))]
        {
            let now = Instant::now();
            self.active_effects
                .retain(|(expires_at, _)| *expires_at > now);

            let Some(gilrs) = self.gilrs.as_mut() else {
                return out;
            };

            // Drain pending gilrs events so internal gamepad state is current.
            while let Some(ev) = gilrs.next_event() {
                if ev.event == EventType::Disconnected {
                    for slot in 0..MAX_GAMEPAD_SLOTS {
                        if self.slot_ids[slot] == Some(ev.id) {
                            self.slot_ids[slot] = None;
                            if let Ok(Some(verb)) = self
                                .tracker
                                .disconnect_slot(u8::try_from(slot).unwrap_or(0))
                            {
                                out.wire_verbs.push(verb);
                            }
                        }
                    }
                }
            }

            // Assign any newly connected physical gamepads to free slots 0..MAX_GAMEPAD_SLOTS.
            let connected_ids: Vec<GamepadId> = gilrs
                .gamepads()
                .filter(|(_, gp)| gp.is_connected())
                .map(|(id, _)| id)
                .collect();
            for id in connected_ids {
                if !self.slot_ids.contains(&Some(id))
                    && let Some(free) = self.slot_ids.iter_mut().find(|s| s.is_none())
                {
                    *free = Some(id);
                }
            }

            // Snapshot and diff each occupied slot.
            for slot in 0..MAX_GAMEPAD_SLOTS {
                let Some(id) = self.slot_ids[slot] else {
                    continue;
                };
                let gp = gilrs.gamepad(id);
                if !gp.is_connected() {
                    self.slot_ids[slot] = None;
                    if let Ok(Some(verb)) = self
                        .tracker
                        .disconnect_slot(u8::try_from(slot).unwrap_or(0))
                    {
                        out.wire_verbs.push(verb);
                    }
                    continue;
                }

                let wire_snap = snapshot_from_gilrs(gp);
                let ui_snap = ui_snapshot_from_wire(u32::try_from(slot).unwrap_or(0), &wire_snap);
                out.ui_snapshots.push(ui_snap);

                if let Ok(verbs) = self
                    .tracker
                    .update_slot(u8::try_from(slot).unwrap_or(0), &wire_snap)
                {
                    out.wire_verbs.extend(verbs);
                }
            }

            if now.saturating_duration_since(self.last_heartbeat) >= Duration::from_millis(250) {
                self.last_heartbeat = now;
                out.wire_verbs.extend(self.tracker.heartbeat_verbs());
            }
        }

        out
    }

    /// Triggers force-feedback rumble on the physical gamepad mapped to `cmd.slot`.
    pub fn apply_rumble(&mut self, cmd: RumbleCommand) {
        if !self.enabled || !self.rumble_enabled || cmd.duration_ms == 0 {
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let Some(gilrs) = self.gilrs.as_mut() else {
                return;
            };
            let Some(Some(id)) = self.slot_ids.get(usize::from(cmd.slot)).copied() else {
                return;
            };
            if !gilrs.gamepad(id).is_ff_supported() {
                return;
            }
            let duration = Ticks::from_ms(cmd.duration_ms);
            let strong_mag = (cmd.strong.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
            let weak_mag = (cmd.weak.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;

            let mut builder = EffectBuilder::new();
            if strong_mag > 0 {
                builder.add_effect(BaseEffect {
                    kind: BaseEffectType::Strong {
                        magnitude: strong_mag,
                    },
                    scheduling: Replay {
                        play_for: duration,
                        ..Replay::default()
                    },
                    envelope: Default::default(),
                });
            }
            if weak_mag > 0 {
                builder.add_effect(BaseEffect {
                    kind: BaseEffectType::Weak {
                        magnitude: weak_mag,
                    },
                    scheduling: Replay {
                        play_for: duration,
                        ..Replay::default()
                    },
                    envelope: Default::default(),
                });
            }

            if let Ok(effect) = builder.gamepads(&[id]).finish(gilrs)
                && effect.play().is_ok()
            {
                let expires = Instant::now() + Duration::from_millis(u64::from(cmd.duration_ms));
                self.active_effects.push((expires, effect));
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = cmd;
        }
    }

    /// Disconnects all active virtual gamepad slots and returns `js,d` cleanup verbs.
    pub fn disconnect_all(&mut self) -> Vec<String> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.slot_ids = [None; MAX_GAMEPAD_SLOTS];
            self.active_effects.clear();
        }
        self.tracker.disconnect_all()
    }
}

#[cfg(not(target_family = "wasm"))]
fn snapshot_from_gilrs(gp: Gamepad<'_>) -> WireGamepadSnapshot {
    let mut buttons = vec![0.0f32; STANDARD_BUTTON_COUNT];
    let mapping = [
        (0, Button::South),
        (1, Button::East),
        (2, Button::West),
        (3, Button::North),
        (4, Button::LeftTrigger),
        (5, Button::RightTrigger),
        (6, Button::LeftTrigger2),
        (7, Button::RightTrigger2),
        (8, Button::Select),
        (9, Button::Start),
        (10, Button::LeftThumb),
        (11, Button::RightThumb),
        (12, Button::DPadUp),
        (13, Button::DPadDown),
        (14, Button::DPadLeft),
        (15, Button::DPadRight),
        (16, Button::Mode),
    ];
    for (idx, btn) in mapping {
        let val = gp
            .button_data(btn)
            .map_or(if gp.is_pressed(btn) { 1.0 } else { 0.0 }, |d| d.value());
        buttons[idx] = val.clamp(0.0, 1.0);
    }

    // W3C / Selkies Y axes are +1 down, whereas gilrs reports +1 up.
    let mut axes = vec![0.0f32; STANDARD_AXIS_COUNT];
    axes[0] = gp.value(Axis::LeftStickX).clamp(-1.0, 1.0);
    axes[1] = (-gp.value(Axis::LeftStickY)).clamp(-1.0, 1.0);
    axes[2] = gp.value(Axis::RightStickX).clamp(-1.0, 1.0);
    axes[3] = (-gp.value(Axis::RightStickY)).clamp(-1.0, 1.0);

    WireGamepadSnapshot {
        name: gp.name().to_owned(),
        buttons,
        axes,
        has_motion: false,
    }
}

#[cfg(not(target_family = "wasm"))]
fn ui_snapshot_from_wire(index: u32, wire: &WireGamepadSnapshot) -> UiGamepadSnapshot {
    let mut buttons = [0.0f32; 16];
    for (dst, &src) in buttons.iter_mut().zip(wire.buttons.iter()) {
        *dst = src;
    }
    let mut axes = [0.0f32; 4];
    for (dst, &src) in axes.iter_mut().zip(wire.axes.iter()) {
        *dst = src;
    }
    UiGamepadSnapshot {
        index,
        name: wire.name.clone(),
        buttons,
        axes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_gamepad_engine_polls_and_handles_rumble_without_panicking() {
        let mut engine = GamepadEngine::new_headless();
        assert!(!engine.is_available());
        let out = engine.poll();
        assert!(out.wire_verbs.is_empty());
        assert!(out.ui_snapshots.is_empty());

        engine.apply_rumble(RumbleCommand {
            slot: 0,
            strong: 0.7,
            weak: 0.4,
            duration_ms: 200,
        });
        assert!(engine.disconnect_all().is_empty());
    }
}
