/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Separate WGC's source dimensions from the browser's stream dimensions.
//!
//! Never set the capture pool to a requested output size: that crops or
//! letterboxes at the wrong layer. Instead, aspect-fit the native content into
//! the requested bounding box, without upscaling a small monitor, and round
//! video geometry down to even dimensions for H.264 4:2:0. The browser performs
//! the final centering inside its own viewport, so no padding enters the video.

use crate::CaptureSettings;

/// A width and height in pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Size {
    pub width: u32,
    pub height: u32,
}

/// The native WGC content size and the aspect-fitted encoded output size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Geometry {
    pub source: Size,
    pub output: Size,
}

/// Round one dimension down to an even video dimension, at least two.
fn even(value: u32) -> u32 {
    value.max(2) & !1
}

/// Compute a source's fitted output. Positive requested axes describe the
/// browser's bounding box unless auto-adjust asks to follow the monitor. Each
/// native-generation change recomputes the fit so fixed requests keep their
/// aspect while follow-source output tracks the native dimensions.
pub(super) fn fit(settings: &CaptureSettings, source: Size) -> Geometry {
    let requested = if settings.auto_adjust_screen_capture_size {
        source
    } else {
        Size {
            width: u32::try_from(settings.width.max(0)).unwrap_or(source.width),
            height: u32::try_from(settings.height.max(0)).unwrap_or(source.height),
        }
    };
    let bounded = Size {
        width: if requested.width == 0 {
            source.width
        } else {
            requested.width
        },
        height: if requested.height == 0 {
            source.height
        } else {
            requested.height
        },
    };
    let scale = (f64::from(bounded.width) / f64::from(source.width.max(1)))
        .min(f64::from(bounded.height) / f64::from(source.height.max(1)))
        .clamp(f64::MIN_POSITIVE, 1.0);
    let fitted = Size {
        width: even((f64::from(source.width) * scale).floor() as u32),
        height: even((f64::from(source.height) * scale).floor() as u32),
    };
    Geometry {
        source,
        output: fitted,
    }
}

impl Size {
    /// The item dimensions WGC expects.
    pub(super) fn from_winrt(size: windows::Graphics::SizeInt32) -> Self {
        Self {
            width: size.Width.max(1) as u32,
            height: size.Height.max(1) as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(width: i32, height: i32) -> CaptureSettings {
        CaptureSettings {
            width,
            height,
            ..Default::default()
        }
    }

    #[test]
    fn native_dimensions_are_unchanged_when_output_matches() {
        let source = Size {
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            fit(&settings(1920, 1080), source).output,
            source,
            "an exact-fit path must not invoke a scaler"
        );
    }

    #[test]
    fn a_smaller_request_preserves_aspect_instead_of_stretching() {
        let source = Size {
            width: 1920,
            height: 1080,
        };
        let fitted = fit(&settings(1250, 874), source).output;
        assert_eq!(fitted.width, 1250);
        assert_eq!(fitted.height, 702);
        assert_eq!(fitted.width % 2, 0);
        assert_eq!(fitted.height % 2, 0);
    }

    #[test]
    fn small_monitors_are_not_upscaled() {
        let source = Size {
            width: 1280,
            height: 800,
        };
        assert_eq!(fit(&settings(2560, 1440), source).output, source);
    }

    #[test]
    fn a_narrow_request_gets_a_short_even_picture() {
        let source = Size {
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            fit(&settings(1186, 886), source).output,
            Size {
                width: 1186,
                height: 666
            }
        );
    }

    #[test]
    fn fixed_output_stays_within_its_bounds_across_a_monitor_mode_change() {
        let native = Size {
            width: 1920,
            height: 1080,
        };
        let changed = Size {
            width: 1280,
            height: 720,
        };
        let follow = CaptureSettings {
            auto_adjust_screen_capture_size: true,
            ..Default::default()
        };
        assert_eq!(fit(&follow, changed).output, changed);
        let fixed = CaptureSettings {
            auto_adjust_screen_capture_size: false,
            ..settings(1600, 1000)
        };
        assert_eq!(
            fit(&fixed, native).output,
            Size {
                width: 1600,
                height: 900,
            }
        );
        assert_eq!(
            fit(&fixed, changed).output,
            Size {
                width: 1280,
                height: 720,
            }
        );
    }
}
