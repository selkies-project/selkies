/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keyboard, pointer, configurable grab shortcut, gamepad, and clipboard state engines.

pub mod backlog;
pub mod clipboard;
pub mod copies;
pub mod encoder;
pub mod fingers;
pub mod gamepad;
pub mod grab;
pub mod keyboard;
pub mod pen;
pub mod wheel;

pub use backlog::{Backlog, Waits};
pub use clipboard::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardContent, ClipboardEncoder,
    ClipboardPayload, ClipboardReceiver,
};
pub use encoder::{
    MOUSE_BUTTON_ERASER, MOUSE_BUTTON_MIDDLE, MOUSE_BUTTON_PRIMARY, MOUSE_BUTTON_SCROLL_DOWN,
    MOUSE_BUTTON_SCROLL_LEFT, MOUSE_BUTTON_SCROLL_RIGHT, MOUSE_BUTTON_SCROLL_UP,
    MOUSE_BUTTON_SECONDARY, PEN_FLAG_CONTACT, PEN_FLAG_ERASER, PEN_FLAG_OUT_OF_RANGE,
    PenSampleInput, RateControlMode,
};
pub use fingers::{FingerPhase, Fingers, Way};
pub use gamepad::{
    DEFAULT_CHANGE_EPSILON, DEFAULT_STICK_DEADZONE, GamepadSnapshot, GamepadStateTracker,
    MAX_GAMEPAD_SLOTS, MAX_RUMBLE_DURATION_MS, RumbleCommand, STANDARD_AXIS_COUNT,
    STANDARD_BUTTON_COUNT,
};
pub use grab::{
    GrabAction, GrabController, GrabKey, GrabKeyEvent, GrabPreset, GrabShortcut, KeyTransition,
    ModifierMask,
};
pub use pen::{Nib, Pen};
pub use wheel::{Turn, Wheel};
