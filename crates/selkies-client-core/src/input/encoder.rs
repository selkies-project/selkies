/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Pure Selkies control-plane input and stream-tuning verb formatters.
//!
//! Every formatter emits an exact verb admitted by `crates/selkies/src/input/authority.rs` and
//! parsed by `crates/selkies/src/input/dispatch.rs`. Keeping formatting pure and side-effect-free
//! lets keyboard grab logic, pointer mappers, touch/pen handlers, and settings panels share one
//! authoritative wire serializer.

use std::fmt::Write as _;

/// Maximum number of held keysyms packed into one `kh` heartbeat frame.
pub const MAX_HEARTBEAT_KEYSYMS: usize = 64;

/// Maximum pixel scroll delta permitted in a single `sf` finger-scroll message.
pub const MAX_FINGER_SCROLL_PX: f32 = 4096.0;

/// Maximum CRF value accepted by Selkies `_crf`.
pub const MAX_CRF: u8 = 51;

/// Wire button mask bit for the primary (left) mouse button.
pub const MOUSE_BUTTON_PRIMARY: u32 = 1 << 0;
/// Wire button mask bit for the middle mouse button.
pub const MOUSE_BUTTON_MIDDLE: u32 = 1 << 1;
/// Wire button mask bit for the secondary (right) mouse button.
pub const MOUSE_BUTTON_SECONDARY: u32 = 1 << 2;
/// Wire button mask bit for vertical scroll up (with magnitude > 0) or browser back (magnitude == 0).
pub const MOUSE_BUTTON_SCROLL_UP: u32 = 1 << 3;
/// Wire button mask bit for vertical scroll down (with magnitude > 0) or browser forward (magnitude == 0).
pub const MOUSE_BUTTON_SCROLL_DOWN: u32 = 1 << 4;
/// Wire button mask bit for pen eraser contact.
pub const MOUSE_BUTTON_ERASER: u32 = 1 << 5;
/// Wire button mask bit for horizontal scroll left.
pub const MOUSE_BUTTON_SCROLL_LEFT: u32 = 1 << 6;
/// Wire button mask bit for horizontal scroll right.
pub const MOUSE_BUTTON_SCROLL_RIGHT: u32 = 1 << 7;

/// Wire pen flag bit indicating tip contact with the digitizer surface.
pub const PEN_FLAG_CONTACT: u8 = 1 << 0;
/// Wire pen flag bit indicating the eraser end is active.
pub const PEN_FLAG_ERASER: u8 = 1 << 1;
/// Wire pen flag bit indicating the pen left proximity / went out of range.
pub const PEN_FLAG_OUT_OF_RANGE: u8 = 1 << 2;

/// Video rate-control mode accepted by Selkies' `_rc` verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RateControlMode {
    /// Constant bitrate mode (`"cbr"`).
    Cbr,
    /// Constant rate factor / quality mode (`"crf"`).
    Crf,
}

impl RateControlMode {
    /// Returns the lowercase wire token expected by Selkies `_rc,<mode>`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cbr => "cbr",
            Self::Crf => "crf",
        }
    }
}

/// Stylus / pen digitizer sample formatted into a Selkies `pn,...` wire message.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PenSampleInput {
    /// Stream X coordinate in pixels.
    pub x: i32,
    /// Stream Y coordinate in pixels.
    pub y: i32,
    /// Normalized pen tip pressure (`0.0..=1.0`).
    pub pressure: f32,
    /// X-axis tilt in degrees (`-90.0..=90.0`).
    pub tilt_x: f32,
    /// Y-axis tilt in degrees (`-90.0..=90.0`).
    pub tilt_y: f32,
    /// Barrel rotation twist in degrees (`0.0..360.0`).
    pub twist: f32,
    /// `true` when the stylus tip touches the surface.
    pub contact: bool,
    /// `true` when the eraser end is active.
    pub eraser: bool,
    /// `true` when the stylus left proximity.
    pub out_of_range: bool,
    /// Two-bit barrel button mask (`0..=3`).
    pub barrel_buttons: u8,
    /// Optional monotonically increasing pointer sequence number.
    pub seq: Option<u64>,
}

/// Formats a key-down event (`kd,<keysym>,<mods>`).
#[must_use]
pub fn key_down(keysym: u32, mods: u32) -> String {
    format!("kd,{keysym},{mods}")
}

/// Formats a key-up event (`ku,<keysym>,<mods>`).
#[must_use]
pub fn key_up(keysym: u32, mods: u32) -> String {
    format!("ku,{keysym},{mods}")
}

/// Formats a keyboard release-all reset (`kr`), used on focus loss or ungrab.
#[must_use]
pub fn key_release_all() -> String {
    "kr".to_owned()
}

/// Formats a held-key heartbeat (`kh,<k1>,<k2>,...`), returning `None` when `keysyms` is empty.
#[must_use]
pub fn key_heartbeat(keysyms: &[u32]) -> Option<String> {
    if keysyms.is_empty() {
        return None;
    }
    let count = keysyms.len().min(MAX_HEARTBEAT_KEYSYMS);
    let mut out = String::with_capacity(3 + count * 8);
    out.push_str("kh");
    for &ks in keysyms.iter().take(count) {
        let _ = write!(out, ",{ks}");
    }
    Some(out)
}

/// Formats an IME / atomic Unicode text commit (`co,end,<text>`).
#[must_use]
pub fn ime_commit(text: &str) -> String {
    format!("co,end,{text}")
}

/// Formats an absolute pointer event (`m,<x>,<y>,<btn_mask>,<scroll>`).
#[must_use]
pub fn mouse_absolute(x: i32, y: i32, btn_mask: u32, scroll: u32) -> String {
    format!("m,{x},{y},{btn_mask},{scroll}")
}

/// Formats an absolute pointer event with an explicit sequence number
/// (`m,<x>,<y>,<btn_mask>,<scroll>,<seq>`).
#[must_use]
pub fn mouse_absolute_seq(x: i32, y: i32, btn_mask: u32, scroll: u32, seq: u64) -> String {
    format!("m,{x},{y},{btn_mask},{scroll},{seq}")
}

/// Formats a relative pointer event for gaming / pointer-lock mode
/// (`m2,<dx>,<dy>,<btn_mask>,<scroll>`).
///
/// Selkies' dispatcher parses four integer fields for both `m` and `m2`; pass `0` for `scroll`
/// when emitting pure relative motion or button transitions.
#[must_use]
pub fn mouse_relative(dx: i32, dy: i32, btn_mask: u32, scroll: u32) -> String {
    format!("m2,{dx},{dy},{btn_mask},{scroll}")
}

/// Formats a relative pointer event with an explicit sequence number
/// (`m2,<dx>,<dy>,<btn_mask>,<scroll>,<seq>`).
#[must_use]
pub fn mouse_relative_seq(dx: i32, dy: i32, btn_mask: u32, scroll: u32, seq: u64) -> String {
    format!("m2,{dx},{dy},{btn_mask},{scroll},{seq}")
}

/// Formats a pen / stylus digitizer sample (`pn,<x>,<y>,<pressure>,<tilt_x>,<tilt_y>,<twist>,<flags>,<barrel>[,<seq>]`).
#[must_use]
pub fn pen_sample(sample: PenSampleInput) -> String {
    let pressure = if sample.pressure.is_finite() {
        sample.pressure.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tilt_x = if sample.tilt_x.is_finite() {
        sample.tilt_x.clamp(-90.0, 90.0)
    } else {
        0.0
    };
    let tilt_y = if sample.tilt_y.is_finite() {
        sample.tilt_y.clamp(-90.0, 90.0)
    } else {
        0.0
    };
    let twist = if sample.twist.is_finite() {
        sample.twist.rem_euclid(360.0)
    } else {
        0.0
    };
    let mut flags: u8 = 0;
    if sample.contact {
        flags |= PEN_FLAG_CONTACT;
    }
    if sample.eraser {
        flags |= PEN_FLAG_ERASER;
    }
    if sample.out_of_range {
        flags |= PEN_FLAG_OUT_OF_RANGE;
    }
    let barrel = sample.barrel_buttons & 0x03;
    match sample.seq {
        Some(seq) => format!(
            "pn,{},{},{pressure:.4},{tilt_x:.2},{tilt_y:.2},{twist:.2},{flags},{barrel},{seq}",
            sample.x, sample.y
        ),
        None => format!(
            "pn,{},{},{pressure:.4},{tilt_x:.2},{tilt_y:.2},{twist:.2},{flags},{barrel}",
            sample.x, sample.y
        ),
    }
}

/// Formats a touchpad / touch finger-scroll delta (`sf,<dx>,<dy>`) clamped to `+-4096` stream px.
#[must_use]
pub fn finger_scroll(dx: f32, dy: f32) -> String {
    let cx = if dx.is_finite() {
        dx.clamp(-MAX_FINGER_SCROLL_PX, MAX_FINGER_SCROLL_PX)
    } else {
        0.0
    };
    let cy = if dy.is_finite() {
        dy.clamp(-MAX_FINGER_SCROLL_PX, MAX_FINGER_SCROLL_PX)
    } else {
        0.0
    };
    format!("sf,{cx:.2},{cy:.2}")
}

/// Formats a finger-scroll lift / end event (`sfe`).
#[must_use]
pub fn finger_scroll_end() -> String {
    "sfe".to_owned()
}

/// Formats a remote display resize request (`r,<w>x<h>`).
#[must_use]
pub fn resize(width: u32, height: u32) -> String {
    format!("r,{width}x{height}")
}

/// Formats a desktop DPI scaling update (`s,<dpi>`).
#[must_use]
pub fn scaling_dpi(dpi: u32) -> String {
    format!("s,{dpi}")
}

/// Formats a fractional display scale ratio update (`s,<ratio>`), trimming trailing fractional zeros.
#[must_use]
pub fn scaling_ratio(scale: f32) -> String {
    let safe = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let formatted = format!("{safe:.2}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    format!("s,{trimmed}")
}

/// Formats a target video bitrate change (`vb,<kbps>`).
#[must_use]
pub fn video_bitrate(kbps: u32) -> String {
    format!("vb,{kbps}")
}

/// Formats a target audio bitrate change (`ab,<kbps>`).
#[must_use]
pub fn audio_bitrate(kbps: u32) -> String {
    format!("ab,{kbps}")
}

/// Formats a target stream framerate update (`_arg_fps,<fps>`).
#[must_use]
pub fn target_fps(fps: u32) -> String {
    format!("_arg_fps,{fps}")
}

/// Formats an encoder selection or client frame-rate metric verb (`_f,<value>`).
#[must_use]
pub fn encoder_verb(encoder: &str) -> String {
    format!("_f,{encoder}")
}

/// Formats a client measured frame-rate report (`_f,<fps>`).
#[must_use]
pub fn client_fps(fps: u32) -> String {
    format!("_f,{fps}")
}

/// Formats a video rate-control mode change (`_rc,<mode>`).
#[must_use]
pub fn rate_control_mode(mode: RateControlMode) -> String {
    format!("_rc,{}", mode.as_str())
}

/// Formats a constant-rate-factor quality update (`_crf,<crf>`), clamped to `0..=51`.
#[must_use]
pub fn crf(value: u8) -> String {
    format!("_crf,{}", value.min(MAX_CRF))
}

/// Formats a native server cursor visibility toggle (`p,<0|1>`).
#[must_use]
pub fn pointer_visible(visible: bool) -> String {
    format!("p,{}", u8::from(visible))
}

/// Formats a video keyframe request (`REQUEST_KEYFRAME`).
#[must_use]
pub fn request_keyframe() -> String {
    "REQUEST_KEYFRAME".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_pointer_touch_and_tuning_verbs_match_selkies_wire_format() {
        assert_eq!(key_down(0x0061, 0), "kd,97,0");
        assert_eq!(key_up(0x0061, 4), "ku,97,4");
        assert_eq!(key_release_all(), "kr");
        assert_eq!(key_heartbeat(&[]), None);
        assert_eq!(key_heartbeat(&[97, 65507]), Some("kh,97,65507".to_owned()));
        assert_eq!(ime_commit("hello, world"), "co,end,hello, world");

        assert_eq!(
            mouse_absolute(640, 360, MOUSE_BUTTON_PRIMARY, 0),
            "m,640,360,1,0"
        );
        assert_eq!(mouse_absolute_seq(10, 20, 4, 0, 42), "m,10,20,4,0,42");
        assert_eq!(mouse_relative(-12, 8, 1, 0), "m2,-12,8,1,0");
        assert_eq!(mouse_relative_seq(3, -4, 0, 0, 99), "m2,3,-4,0,0,99");

        let pen = pen_sample(PenSampleInput {
            x: 100,
            y: 200,
            pressure: 0.75,
            tilt_x: 15.0,
            tilt_y: -10.5,
            twist: 370.0,
            contact: true,
            eraser: false,
            out_of_range: false,
            barrel_buttons: 1,
            seq: Some(7),
        });
        assert_eq!(pen, "pn,100,200,0.7500,15.00,-10.50,10.00,1,1,7");

        assert_eq!(finger_scroll(12.5, -34.25), "sf,12.50,-34.25");
        assert_eq!(finger_scroll(99999.0, f32::NAN), "sf,4096.00,0.00");
        assert_eq!(finger_scroll_end(), "sfe");

        assert_eq!(resize(1920, 1080), "r,1920x1080");
        assert_eq!(scaling_dpi(144), "s,144");
        assert_eq!(scaling_ratio(1.5), "s,1.5");
        assert_eq!(scaling_ratio(2.0), "s,2");
        assert_eq!(video_bitrate(8000), "vb,8000");
        assert_eq!(audio_bitrate(128), "ab,128");
        assert_eq!(target_fps(60), "_arg_fps,60");
        assert_eq!(encoder_verb("h264enc"), "_f,h264enc");
        assert_eq!(client_fps(59), "_f,59");
        assert_eq!(rate_control_mode(RateControlMode::Cbr), "_rc,cbr");
        assert_eq!(rate_control_mode(RateControlMode::Crf), "_rc,crf");
        assert_eq!(crf(25), "_crf,25");
        assert_eq!(crf(99), "_crf,51");
        assert_eq!(pointer_visible(true), "p,1");
        assert_eq!(request_keyframe(), "REQUEST_KEYFRAME");
    }
}
