/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Mobile native host layer (Android and iOS) with [`ClientCapabilities::mobile_native`], QR
//! pairing frame decoding, and Android `NativeActivity` entry helpers.
//!
//! Mobile hosts deliberately omit Seamless multi-window carving (`supports_seamless == false`)
//! while enabling touch-first safe-area layout, the SealSkin Session Hub, and camera QR pairing.
//! On Android (`target_os = "android"`), [`decode_qr_luma`] decodes grayscale camera frames using
//! `rqrr` and `android_host_config` builds a [`MobileHostConfig`] from `android_activity`.

use std::path::PathBuf;

use selkies_ui::contract::ClientCapabilities;
use selkies_ui::input::{DisplayMetrics, ViewportPreset};
use thiserror::Error;

use crate::handlers::{HandoffIntent, parse_handoff_url};

/// Errors returned by mobile QR decoding or mobile host helpers.
#[derive(Debug, Error)]
pub enum MobileError {
    /// Camera frame dimensions did not match the supplied byte buffer.
    #[error("invalid camera frame buffer: {0}")]
    InvalidFrame(String),
    /// QR decoding is only compiled on Android targets (or failed to decode).
    #[error("QR decode error: {0}")]
    QrDecode(String),
}

/// Configuration for initializing a mobile native Selkies host (Android or iOS).
#[derive(Clone, Debug, PartialEq)]
pub struct MobileHostConfig {
    /// Persistent app-private configuration and vault directory.
    pub data_dir: PathBuf,
    /// Logical viewport geometry and safe-area notch/home-indicator insets.
    pub metrics: DisplayMetrics,
    /// Platform capabilities advertised to `selkies-ui` (always omits Seamless).
    pub capabilities: ClientCapabilities,
    /// Optional initial deep-link handoff URL received on launch.
    pub initial_handoff_url: Option<String>,
}

impl MobileHostConfig {
    /// Creates a mobile host configuration for `data_dir` with [`ClientCapabilities::mobile_native`]
    /// and safe portrait phone default metrics.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            metrics: ViewportPreset::MobilePortrait.metrics(),
            capabilities: ClientCapabilities::mobile_native(),
            initial_handoff_url: None,
        }
    }

    /// Parses [`Self::initial_handoff_url`] into a typed [`HandoffIntent`], if present and valid.
    #[must_use]
    pub fn initial_intent(&self) -> Option<HandoffIntent> {
        self.initial_handoff_url
            .as_deref()
            .and_then(|u| parse_handoff_url(u).ok())
    }
}

/// Result of decoding one QR pairing payload from a mobile camera frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileQrDecodeResult {
    /// Raw UTF-8 payload extracted from the QR code.
    pub raw_text: String,
    /// Parsed Selkies or SealSkin handoff intent when `raw_text` is a recognized URL.
    pub intent: Option<HandoffIntent>,
}

/// Decodes the first QR code found in an 8-bit grayscale (`Y` / luma) camera frame of size
/// `width x height`.
///
/// Uses `rqrr` on Android (`target_os = "android"`). On non-Android builds, validates frame bounds
/// and returns [`MobileError::QrDecode`] cleanly so desktop builds compile without `rqrr`.
pub fn decode_qr_luma(
    luma: &[u8],
    width: usize,
    height: usize,
) -> Result<Option<MobileQrDecodeResult>, MobileError> {
    if width == 0 || height == 0 {
        return Err(MobileError::InvalidFrame(
            "camera frame dimensions must be non-zero".to_owned(),
        ));
    }
    let expected = width
        .checked_mul(height)
        .ok_or_else(|| MobileError::InvalidFrame("camera frame dimensions overflow".to_owned()))?;
    if luma.len() < expected {
        return Err(MobileError::InvalidFrame(format!(
            "luma buffer too small: got {}, need {expected} bytes for {width}x{height}",
            luma.len()
        )));
    }

    #[cfg(target_os = "android")]
    {
        let mut prepared =
            rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| luma[y * width + x]);
        let grids = prepared.detect_grids();
        for grid in grids {
            if let Ok((_, content)) = grid.decode() {
                let intent = parse_handoff_url(&content).ok();
                return Ok(Some(MobileQrDecodeResult {
                    raw_text: content,
                    intent,
                }));
            }
        }
        Ok(None)
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = luma;
        Err(MobileError::QrDecode(
            "camera QR frame decoding is enabled on Android native builds".to_owned(),
        ))
    }
}

/// Convenience helper converting an RGBA8 camera frame to grayscale luma before invoking
/// [`decode_qr_luma`].
pub fn decode_qr_rgba(
    rgba: &[u8],
    width: usize,
    height: usize,
) -> Result<Option<MobileQrDecodeResult>, MobileError> {
    let expected = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| MobileError::InvalidFrame("RGBA frame dimensions overflow".to_owned()))?;
    if rgba.len() < expected {
        return Err(MobileError::InvalidFrame(format!(
            "RGBA buffer too small: got {}, need {expected}",
            rgba.len()
        )));
    }
    let mut luma = Vec::with_capacity(width * height);
    for px in rgba[..expected].as_chunks::<4>().0 {
        let y = (u32::from(px[0]) * 77 + u32::from(px[1]) * 150 + u32::from(px[2]) * 29) >> 8;
        luma.push(y as u8);
    }
    decode_qr_luma(&luma, width, height)
}

/// The property of Android's that names an address to connect to at the start, as `--connect` does
/// elsewhere, without asking. The system lets the shell of `adb` set a `debug.` property, and no application, so
/// none can send the client to a server.
#[cfg(target_os = "android")]
const OPEN_PROPERTY: &std::ffi::CStr = c"debug.selkies.open";

/// Whether the keyboard on the screen is up when a session begins. A test has it so with the
/// property `debug.selkies.keyboard` of Android's; otherwise the user asks for it.
#[must_use]
pub fn keyboard_asked_for() -> bool {
    #[cfg(target_os = "android")]
    return property(c"debug.selkies.keyboard").is_some();
    #[cfg(not(target_os = "android"))]
    false
}

#[cfg(target_os = "android")]
fn address_to_open() -> Option<String> {
    property(OPEN_PROPERTY)
}

/// What a property of the system's holds, if anything.
#[cfg(target_os = "android")]
fn property(name: &std::ffi::CStr) -> Option<String> {
    let mut value = [0u8; libc::PROP_VALUE_MAX as usize];
    // SAFETY: the name ends in a zero, and the system writes at most `PROP_VALUE_MAX` bytes, with
    // the zero at the end.
    let length = unsafe { libc::__system_property_get(name.as_ptr(), value.as_mut_ptr().cast()) };
    let value = value.get(..usize::try_from(length).ok()?)?;
    (!value.is_empty()).then(|| String::from_utf8_lossy(value).into_owned())
}

/// Builds a [`MobileHostConfig`] from an Android `android_activity::AndroidApp` handle: the
/// application's own folder, and the address `adb` names, if any.
#[cfg(target_os = "android")]
#[must_use]
pub fn android_host_config(app: &android_activity::AndroidApp) -> MobileHostConfig {
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/selkies-client"));
    MobileHostConfig {
        initial_handoff_url: address_to_open(),
        ..MobileHostConfig::new(data_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_host_config_omits_seamless_and_parses_handoff_url() {
        let mut cfg = MobileHostConfig::new("/tmp/selkies-mobile-test");
        assert!(cfg.capabilities.is_native);
        assert!(cfg.capabilities.is_mobile);
        assert!(!cfg.capabilities.supports_seamless);
        assert!(cfg.capabilities.supports_qr_scan);
        assert!(cfg.capabilities.supports_sealskin_hub);

        cfg.initial_handoff_url =
            Some("selkies://connect?url=https%3A%2F%2F10.0.0.5%3A3001".to_owned());
        assert!(matches!(
            cfg.initial_intent(),
            Some(HandoffIntent::DirectConnect { .. })
        ));
    }

    #[test]
    fn mobile_qr_decode_rejects_short_buffers_cleanly() {
        assert!(matches!(
            decode_qr_luma(&[0u8; 4], 10, 10),
            Err(MobileError::InvalidFrame(_))
        ));
        assert!(matches!(
            decode_qr_rgba(&[0u8; 4], 10, 10),
            Err(MobileError::InvalidFrame(_))
        ));
    }
}
