/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Multi-slot (`0..4`) gamepad state diffing and rumble haptics representation.
//!
//! Diffs per-slot button and axis snapshots against the last transmitted state, applies a
//! radial stick deadzone to analog stick pairs `(0, 1)` and `(2, 3)` matching Selkies' web core,
//! and emits exact Selkies `js,c`, `js,d`, `js,b`, `js,a`, and `js,h` control verbs.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::types::{ClientCoreError, Result};

/// Maximum number of simultaneous virtual gamepad slots supported by Selkies (`0..4`).
pub const MAX_GAMEPAD_SLOTS: usize = 4;

/// Standard layout button count (Xbox 360 / W3C standard mapping).
pub const STANDARD_BUTTON_COUNT: usize = 17;

/// Standard layout axis count (`left_x`, `left_y`, `right_x`, `right_y`).
pub const STANDARD_AXIS_COUNT: usize = 4;

/// Default radial analog stick deadzone matching `web/selkies-web-core/lib/gamepad.ts`.
pub const DEFAULT_STICK_DEADZONE: f32 = 0.05;

/// Default analog change threshold below which noisy micro-jitter is suppressed.
pub const DEFAULT_CHANGE_EPSILON: f32 = 0.002;

/// Maximum rumble duration clamped by Selkies (`5000` ms).
pub const MAX_RUMBLE_DURATION_MS: u32 = 5_000;

/// Instantaneous state snapshot of one client gamepad in standard layout.
#[derive(Clone, Debug, PartialEq)]
pub struct GamepadSnapshot {
    /// Human-readable device name announced in `js,c`.
    pub name: String,
    /// Button values (`0.0..=1.0`; digital buttons are `0.0` or `1.0`, triggers are analog).
    pub buttons: Vec<f32>,
    /// Axis values (`-1.0..=1.0`).
    pub axes: Vec<f32>,
    /// Whether this controller exposes motion sensors (`m` capability flag in `js,c`).
    pub has_motion: bool,
}

impl GamepadSnapshot {
    /// Creates an idle standard-layout snapshot (17 buttons, 4 axes) with `name`.
    #[must_use]
    pub fn standard(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            buttons: vec![0.0; STANDARD_BUTTON_COUNT],
            axes: vec![0.0; STANDARD_AXIS_COUNT],
            has_motion: false,
        }
    }
}

/// Dual-motor haptic rumble command received from the Selkies server.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RumbleCommand {
    /// Zero-based gamepad slot index (`0..4`).
    pub slot: u8,
    /// Low-frequency strong motor magnitude (`0.0..=1.0`).
    pub strong: f32,
    /// High-frequency weak motor magnitude (`0.0..=1.0`).
    pub weak: f32,
    /// Effect duration in milliseconds (`0..=5000`).
    pub duration_ms: u32,
}

impl RumbleCommand {
    /// Parses a Selkies server system action `"rumble,<slot>,<strong>,<weak>,<ms>"`.
    #[must_use]
    pub fn parse_system_action(action: &str) -> Option<Self> {
        let mut parts = action.split(',');
        if parts.next()? != "rumble" {
            return None;
        }
        let slot: u8 = parts.next()?.trim().parse().ok()?;
        if usize::from(slot) >= MAX_GAMEPAD_SLOTS {
            return None;
        }
        let strong: f32 = parts.next()?.trim().parse().ok()?;
        let weak: f32 = parts.next()?.trim().parse().ok()?;
        let duration_ms: u32 = parts.next()?.trim().parse().ok()?;
        if !strong.is_finite() || !weak.is_finite() {
            return None;
        }
        Some(Self {
            slot,
            strong: strong.clamp(0.0, 1.0),
            weak: weak.clamp(0.0, 1.0),
            duration_ms: duration_ms.min(MAX_RUMBLE_DURATION_MS),
        })
    }
}

#[derive(Clone, Debug)]
struct SlotState {
    buttons: Vec<f32>,
    axes: Vec<f32>,
}

/// Multi-slot (`0..4`) gamepad state tracker emitting diffed Selkies `js,*` control verbs.
#[derive(Clone, Debug)]
pub struct GamepadStateTracker {
    slots: [Option<SlotState>; MAX_GAMEPAD_SLOTS],
    deadzone: f32,
    epsilon: f32,
}

impl Default for GamepadStateTracker {
    fn default() -> Self {
        Self::new(DEFAULT_STICK_DEADZONE, DEFAULT_CHANGE_EPSILON)
    }
}

impl GamepadStateTracker {
    /// Creates a new tracker with radial stick `deadzone` and analog diff `epsilon`.
    #[must_use]
    pub fn new(deadzone: f32, epsilon: f32) -> Self {
        Self {
            slots: [None, None, None, None],
            deadzone: if deadzone.is_finite() {
                deadzone.clamp(0.0, 0.5)
            } else {
                DEFAULT_STICK_DEADZONE
            },
            epsilon: if epsilon.is_finite() {
                epsilon.clamp(0.0, 0.1)
            } else {
                DEFAULT_CHANGE_EPSILON
            },
        }
    }

    /// Validates that `slot` lies within `0..MAX_GAMEPAD_SLOTS`.
    fn validate_slot(slot: u8) -> Result<usize> {
        let idx = usize::from(slot);
        if idx >= MAX_GAMEPAD_SLOTS {
            return Err(ClientCoreError::Protocol(format!(
                "gamepad slot {slot} out of range (expected 0..{MAX_GAMEPAD_SLOTS})"
            )));
        }
        Ok(idx)
    }

    /// Returns `true` when `slot` is currently associated with a virtual gamepad.
    #[must_use]
    pub fn is_connected(&self, slot: u8) -> bool {
        self.slots
            .get(usize::from(slot))
            .is_some_and(Option::is_some)
    }

    /// Returns `true` when `slot` currently holds any non-zero button or non-zero axis.
    #[must_use]
    pub fn has_active_input(&self, slot: u8) -> bool {
        self.slots
            .get(usize::from(slot))
            .and_then(Option::as_ref)
            .is_some_and(|st| {
                st.buttons.iter().any(|&v| v > self.epsilon)
                    || st.axes.iter().any(|&v| v.abs() > self.epsilon)
            })
    }

    /// Associates a gamepad with `slot` and returns the `js,c,...` announcement verb.
    pub fn connect_slot(
        &mut self,
        slot: u8,
        name: &str,
        axes: u32,
        buttons: u32,
        has_motion: bool,
    ) -> Result<String> {
        let idx = Self::validate_slot(slot)?;
        let sanitized_name = if name.trim().is_empty() {
            format!("ClientGamepad{slot}")
        } else {
            name.chars().take(255).collect()
        };
        let encoded_name = BASE64.encode(sanitized_name.as_bytes());
        let verb = if has_motion {
            format!("js,c,{slot},{encoded_name},{axes},{buttons},m")
        } else {
            format!("js,c,{slot},{encoded_name},{axes},{buttons}")
        };
        self.slots[idx] = Some(SlotState {
            buttons: vec![0.0; usize::try_from(buttons).unwrap_or(0).min(64)],
            axes: vec![0.0; usize::try_from(axes).unwrap_or(0).min(32)],
        });
        Ok(verb)
    }

    /// Disassociates `slot`, returning `Some("js,d,<slot>")` if it was connected.
    pub fn disconnect_slot(&mut self, slot: u8) -> Result<Option<String>> {
        let idx = Self::validate_slot(slot)?;
        if self.slots[idx].take().is_some() {
            Ok(Some(format!("js,d,{slot}")))
        } else {
            Ok(None)
        }
    }

    /// Disassociates every connected slot and returns all `js,d,<slot>` verbs.
    pub fn disconnect_all(&mut self) -> Vec<String> {
        let mut verbs = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.take().is_some() {
                verbs.push(format!("js,d,{idx}"));
            }
        }
        verbs
    }

    /// Diffs `snapshot` against `slot`'s last sent state and returns all Selkies `js,*` verbs.
    ///
    /// Automatically announces `js,c,...` first if `slot` was not yet connected.
    pub fn update_slot(&mut self, slot: u8, snapshot: &GamepadSnapshot) -> Result<Vec<String>> {
        let idx = Self::validate_slot(slot)?;
        let mut verbs = Vec::new();

        if self.slots[idx].is_none() {
            let axes_count = u32::try_from(snapshot.axes.len()).unwrap_or(0);
            let btns_count = u32::try_from(snapshot.buttons.len()).unwrap_or(0);
            verbs.push(self.connect_slot(
                slot,
                &snapshot.name,
                axes_count,
                btns_count,
                snapshot.has_motion,
            )?);
        }

        let mut filtered_axes: Vec<f32> = snapshot
            .axes
            .iter()
            .map(|&v| {
                if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            })
            .collect();
        self.apply_stick_deadzones(&mut filtered_axes);

        let Some(state) = self.slots[idx].as_mut() else {
            return Ok(verbs);
        };

        if state.buttons.len() < snapshot.buttons.len() {
            state.buttons.resize(snapshot.buttons.len(), 0.0);
        }
        for (btn_idx, &raw_val) in snapshot.buttons.iter().enumerate() {
            let val = if raw_val.is_finite() {
                raw_val.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let prev = state.buttons[btn_idx];
            if (val - prev).abs() > self.epsilon
                || (val == 0.0 && prev != 0.0)
                || ((val - 1.0).abs() <= f32::EPSILON && (prev - 1.0).abs() > f32::EPSILON)
            {
                state.buttons[btn_idx] = val;
                verbs.push(format_button_verb(slot, btn_idx, val));
            }
        }

        if state.axes.len() < filtered_axes.len() {
            state.axes.resize(filtered_axes.len(), 0.0);
        }
        for (axis_idx, &val) in filtered_axes.iter().enumerate() {
            let prev = state.axes[axis_idx];
            if (val - prev).abs() > self.epsilon || (val == 0.0 && prev != 0.0) {
                state.axes[axis_idx] = val;
                verbs.push(format!("js,a,{slot},{axis_idx},{val:.4}"));
            }
        }

        Ok(verbs)
    }

    /// Emits `js,h,<slot>` heartbeat verbs for all connected slots currently holding active input.
    #[must_use]
    pub fn heartbeat_verbs(&self) -> Vec<String> {
        let mut verbs = Vec::new();
        for slot in 0..MAX_GAMEPAD_SLOTS {
            let slot_u8 = u8::try_from(slot).unwrap_or(0);
            if self.has_active_input(slot_u8) {
                verbs.push(format!("js,h,{slot}"));
            }
        }
        verbs
    }

    /// Applies radial deadzone to standard left stick `(0, 1)` and right stick `(2, 3)`.
    fn apply_stick_deadzones(&self, axes: &mut [f32]) {
        for (ax, ay) in [(0usize, 1usize), (2usize, 3usize)] {
            if ay < axes.len() {
                let x = axes[ax];
                let y = axes[ay];
                if (x * x + y * y).sqrt() < self.deadzone {
                    axes[ax] = 0.0;
                    axes[ay] = 0.0;
                }
            }
        }
    }
}

/// Formats `js,b,<slot>,<btn>,<val>` cleanly (integer `0`/`1` for digital endpoints, 4 decimals
/// for analog triggers).
fn format_button_verb(slot: u8, btn_idx: usize, val: f32) -> String {
    if val <= 0.0 {
        format!("js,b,{slot},{btn_idx},0")
    } else if val >= 1.0 {
        format!("js,b,{slot},{btn_idx},1")
    } else {
        format!("js,b,{slot},{btn_idx},{val:.4}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamepad_tracker_announces_diffs_deadzones_and_heartbeats() {
        let mut tracker = GamepadStateTracker::default();
        let mut pad = GamepadSnapshot::standard("Xbox Wireless Controller");

        // Tiny stick drift inside 0.05 deadzone produces only the initial `js,c` connect verb.
        pad.axes[0] = 0.02;
        pad.axes[1] = -0.01;
        let v1 = tracker.update_slot(0, &pad).expect("update slot 0");
        assert_eq!(v1.len(), 1);
        assert!(v1[0].starts_with("js,c,0,"));
        assert!(v1[0].ends_with(",4,17"));
        assert!(tracker.heartbeat_verbs().is_empty());

        // Press A (button 0), half-press RT (button 7), push left stick right.
        pad.buttons[0] = 1.0;
        pad.buttons[7] = 0.5;
        pad.axes[0] = 0.75;
        pad.axes[1] = 0.0;
        let v2 = tracker.update_slot(0, &pad).expect("update active state");
        assert_eq!(
            v2,
            vec![
                "js,b,0,0,1".to_owned(),
                "js,b,0,7,0.5000".to_owned(),
                "js,a,0,0,0.7500".to_owned(),
            ]
        );
        assert_eq!(tracker.heartbeat_verbs(), vec!["js,h,0".to_owned()]);

        // Repeating identical snapshot emits zero redundant verbs.
        assert!(
            tracker
                .update_slot(0, &pad)
                .expect("noop update")
                .is_empty()
        );

        // Disconnect clears slot and emits `js,d,0`.
        assert_eq!(
            tracker.disconnect_slot(0).expect("disconnect"),
            Some("js,d,0".to_owned())
        );
        assert!(!tracker.is_connected(0));
    }

    #[test]
    fn gamepad_tracker_rejects_out_of_range_slot_and_parses_rumble() {
        let mut tracker = GamepadStateTracker::default();
        let pad = GamepadSnapshot::standard("Pad");
        assert!(tracker.update_slot(4, &pad).is_err());

        let cmd =
            RumbleCommand::parse_system_action("rumble,2,0.8,0.35,450").expect("parse rumble");
        assert_eq!(cmd.slot, 2);
        assert!((cmd.strong - 0.8).abs() < 1e-6);
        assert!((cmd.weak - 0.35).abs() < 1e-6);
        assert_eq!(cmd.duration_ms, 450);

        // Duration clamps to 5000 ms; invalid slots return None.
        let clamped =
            RumbleCommand::parse_system_action("rumble,0,1.5,0.0,99999").expect("clamped rumble");
        assert_eq!(clamped.strong, 1.0);
        assert_eq!(clamped.duration_ms, MAX_RUMBLE_DURATION_MS);
        assert!(RumbleCommand::parse_system_action("rumble,9,0.5,0.5,100").is_none());
    }
}
