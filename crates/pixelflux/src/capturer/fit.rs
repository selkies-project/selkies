/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The size a monitor is streamed at: its own fitted into the box the caller asked for, its
//! aspect kept and never enlarged, at the even dimensions 4:2:0 video takes. The client centers
//! the picture in its viewport, so no padding enters the video.

use crate::CaptureSettings;
use crate::geometry::{Physical, Rectangle};

/// A width and height in pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// The size of the monitor and the size it is streamed at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub source: Size,
    pub output: Size,
}

/// Round one dimension down to an even video dimension, at least two.
fn even(value: u32) -> u32 {
    value.max(2) & !1
}

/// The size a monitor of `source` is streamed at. The positive dimensions of `settings` are the
/// box it is fitted into, unless they ask to follow the monitor; a monitor that changes its mode
/// is fitted again.
pub fn fit(settings: &CaptureSettings, source: Size) -> Geometry {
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

impl Geometry {
    /// The part of the output a rectangle of the source is drawn to, each pixel it touches
    /// whole.
    pub fn scaled(&self, r: &Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        if self.source == self.output {
            return *r;
        }
        let along = |from: i32, length: i32, source: u32, output: u32| {
            let (source, output) = (i64::from(source.max(1)), i64::from(output));
            let low = (i64::from(from) * output)
                .div_euclid(source)
                .clamp(0, output);
            let end = (i64::from(from) + i64::from(length)) * output;
            let high = (end + source - 1).div_euclid(source).clamp(low, output);
            (low as i32, (high - low) as i32)
        };
        let (x, w) = along(r.loc.x, r.size.w, self.source.width, self.output.width);
        let (y, h) = along(r.loc.y, r.size.h, self.source.height, self.output.height);
        Rectangle::new((x, y).into(), (w, h).into())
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

    /// A change is drawn to every pixel of the output it touches, and to none outside it.
    #[test]
    fn a_change_covers_every_output_pixel_it_touches() {
        let size = |width, height| Size { width, height };
        let g = Geometry {
            source: size(1920, 1080),
            output: size(1280, 720),
        };
        let at = |x: i32, y: i32, w: i32, h: i32| {
            let r = g.scaled(&Rectangle::new((x, y).into(), (w, h).into()));
            (r.loc.x, r.loc.y, r.size.w, r.size.h)
        };
        assert_eq!(at(0, 0, 1920, 1080), (0, 0, 1280, 720));
        assert_eq!(at(1, 1, 1, 1), (0, 0, 2, 2));
        assert_eq!(at(1919, 1079, 9, 9), (1279, 719, 1, 1));
        let same = Geometry {
            source: size(64, 64),
            output: size(64, 64),
        };
        let r = Rectangle::new((3, 4).into(), (5, 6).into());
        assert_eq!(same.scaled(&r), r);
    }
}
