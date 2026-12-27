/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The cameras of this device behind one interface: [`Cameras`] lists them and opens one, and an
//! open [`Camera`] hands over its pictures until it is dropped, which closes the device.
//!
//! Linux has them over V4L2 (`v4l2`), Windows over Media Foundation (`media_foundation`), macOS
//! and iOS over AVFoundation (`av_foundation`), and Android over Camera2 (`camera2`); elsewhere
//! there are none ([`SUPPORTED`]). Each says what it can do as a list of [`Mode`]s, and [`best`]
//! picks among them for all. A camera is asked for its newest picture and forgets the older ones,
//! so whoever is busy with one when the next comes never gets behind. [`uplink`] encodes them on a
//! thread of its own and hands them to the session.

use std::sync::Arc;
use std::time::Duration;

use selkies_client_core::camera::{MAX_LONG_SIDE, MAX_SHORT_SIDE, RawFormat, RawPicture};

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod av_foundation;
#[cfg(target_os = "android")]
mod camera2;
#[cfg(any(windows, target_os = "macos", target_os = "ios", target_os = "android"))]
mod latest;
#[cfg(windows)]
mod media_foundation;
pub mod uplink;
#[cfg(any(target_os = "android", test))]
mod upright;
#[cfg(target_os = "linux")]
mod v4l2;

/// Whether this build knows how to reach a camera.
pub const SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
));

/// The pictures a second it is asked for, and those below which a smaller picture is better.
const RATE: f32 = 30.0;
const TOO_SLOW: f32 = 24.0;

/// Why there is no picture of a camera.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CameraError {
    #[error("No camera was found on this device.")]
    Missing,
    #[error("This device does not allow the camera to be used: {0}")]
    Denied(String),
    #[error("Another program is using the camera.")]
    Busy,
    #[error("The camera was taken away.")]
    Gone,
    #[error("The camera gives no picture: {0}")]
    Failed(String),
}

impl CameraError {
    /// Whether the user or the system said no, which asking again does not change.
    #[must_use]
    pub const fn is_refusal(&self) -> bool {
        matches!(self, Self::Denied(_))
    }
}

/// A camera of this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    /// What [`Cameras::open`] takes.
    pub id: String,
    /// What its user knows it by.
    pub name: String,
}

/// What a camera is asked for as it is opened, of which it gives the nearest it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wish {
    pub width: u32,
    pub height: u32,
    /// Its own JPEG, where it has one.
    pub jpeg: bool,
}

impl Default for Wish {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            jpeg: false,
        }
    }
}

/// The cameras of a device.
pub trait Cameras: Send + Sync {
    /// The cameras there are, the system's preferred one first where it has one.
    ///
    /// # Errors
    ///
    /// Returns why they cannot be listed; that there are none is an empty list.
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError>;

    /// Opens the camera `id`, or the first that is free, near the size `wish` has at 30 pictures a second.
    /// The system may ask its user first, which this waits for.
    ///
    /// # Errors
    ///
    /// Returns why the camera cannot be used.
    fn open(&self, id: Option<&str>, wish: Wish) -> Result<Box<dyn Camera>, CameraError>;
}

/// An open camera, which its drop closes.
pub trait Camera {
    /// What its user knows it by.
    fn name(&self) -> &str;

    /// What it gives.
    fn mode(&self) -> Mode;

    /// Waits up to `wait` for a picture and hands over the newest, or `None` where none came.
    ///
    /// # Errors
    ///
    /// Returns why there will be no more.
    fn next(&mut self, wait: Duration) -> Result<Option<RawPicture<'_>>, CameraError>;
}

/// A layout, size and rate a camera has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mode {
    pub format: RawFormat,
    pub width: u32,
    pub height: u32,
    /// Pictures a second.
    pub rate: f32,
}

/// Which of `modes` to open a camera in, none where all are too large to send.
///
/// A rate that is seen to stutter counts most, since many cameras have their raw samples at full
/// size only a few times a second; then the size, and then the layout that costs least to read.
#[must_use]
pub fn best(modes: &[Mode], wish: Wish) -> Option<usize> {
    let sent = |mode: &Mode| {
        let (long, short) = (mode.width.max(mode.height), mode.width.min(mode.height));
        short >= 2 && long <= MAX_LONG_SIDE && short <= MAX_SHORT_SIDE
    };
    let has_jpeg = modes
        .iter()
        .any(|m| sent(m) && m.format == RawFormat::Mjpeg);
    let cost = |mode: &Mode| {
        let away = mode.width.abs_diff(wish.width) + mode.height.abs_diff(wish.height);
        let layout = match mode.format {
            RawFormat::Nv12 | RawFormat::I420 => 0u8,
            RawFormat::Yuyv => 1,
            RawFormat::Bgra => 2,
            RawFormat::Mjpeg => 3,
        };
        // In tenths, so that 29.97 is 30.
        let off = ((mode.rate - RATE).abs() * 10.0).round() as u32;
        (mode.rate < TOO_SLOW, away, off / 10, layout)
    };
    let fit = modes.iter().enumerate();
    let fit =
        fit.filter(|(_, m)| sent(m) && (!(wish.jpeg && has_jpeg) || m.format == RawFormat::Mjpeg));
    fit.min_by_key(|(_, mode)| cost(mode)).map(|(at, _)| at)
}

/// The cameras of this device.
#[must_use]
pub fn system() -> Arc<dyn Cameras> {
    #[cfg(target_os = "linux")]
    return Arc::new(v4l2::Devices);
    #[cfg(windows)]
    return Arc::new(media_foundation::Devices);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    return Arc::new(av_foundation::Devices);
    #[cfg(target_os = "android")]
    return Arc::new(camera2::Devices);
    #[cfg(not(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    )))]
    return Arc::new(NoCameras);
}

/// The cameras of a system none are reached on.
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
struct NoCameras;

#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
impl Cameras for NoCameras {
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
        Ok(Vec::new())
    }

    fn open(&self, _id: Option<&str>, _wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
        Err(CameraError::Missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(format: RawFormat, width: u32, height: u32, rate: f32) -> Mode {
        Mode {
            format,
            width,
            height,
            rate,
        }
    }

    #[test]
    fn a_camera_is_opened_near_the_size_asked_for_at_30() {
        let best = |modes: &[Mode], jpeg| {
            let wish = Wish {
                jpeg,
                ..Wish::default()
            };
            best(modes, wish)
        };
        use RawFormat::{Mjpeg, Nv12, Yuyv};
        // As the common USB cameras are: raw samples at full size come too slowly.
        let usual = [
            mode(Yuyv, 640, 480, 30.0),
            mode(Yuyv, 1280, 720, 10.0),
            mode(Mjpeg, 1920, 1080, 30.0),
            mode(Mjpeg, 1280, 720, 30.0),
            mode(Mjpeg, 1280, 720, 60.0),
        ];
        assert_eq!(best(&usual, false), Some(3));
        let large = Wish {
            width: 1920,
            height: 1080,
            jpeg: false,
        };
        assert_eq!(super::best(&usual, large), Some(2));
        assert_eq!(best(&usual[..2], false), Some(0), "smooth before large");
        assert_eq!(best(&usual[1..2], false), Some(0), "slow before none");
        // Where both come fast enough, the one that needs no decoder, but where a JPEG is wanted.
        let fast = [
            mode(Mjpeg, 1280, 720, 30.0),
            mode(Nv12, 1280, 720, 29.97),
            mode(Mjpeg, 640, 480, 30.0),
        ];
        assert_eq!(best(&fast, false), Some(1));
        assert_eq!(best(&fast, true), Some(0));
        assert_eq!(best(&fast[1..2], true), Some(0), "no JPEG to have");
        assert_eq!(best(&[mode(Nv12, 7680, 4320, 30.0)], false), None);
        assert_eq!(best(&[], false), None);
    }
}
