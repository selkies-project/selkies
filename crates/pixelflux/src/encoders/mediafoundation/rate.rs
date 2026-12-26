/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an encoder of Media Foundation is told of a stream: its size, its rate, and its quantizer,
//! in the units the encoder's properties take.

use crate::CaptureSettings;
use crate::encoders::codec::{Codec, Hardware};
use crate::encoders::frame_rate::FrameRate;
use crate::encoders::session::RateSettings;

/// The rate one stream is coded at, as its encoder's properties say it.
///
/// An encoder spends the bitrate over the frame rate on each picture, and takes a new bitrate while
/// it runs, but a new frame rate only as a new stream. So a stream keeps the frame rate it was
/// opened at, and a change of the capture's is told as the bitrate that leaves each picture what it
/// is due at the new one. The pictures' times count at the opened rate too: a still screen sends
/// none, and what one gets has nothing to do with how long ago the last one was.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rate {
    settings: RateSettings,
    /// The frame rate the encoder was opened at.
    opened: FrameRate,
}

/// The unit of a sample's time.
const TICKS_A_SECOND: u64 = 10_000_000;

impl Rate {
    pub fn new(settings: &CaptureSettings) -> Self {
        let settings = RateSettings::new(settings).uncapped();
        Self {
            settings,
            opened: settings.fps,
        }
    }

    pub fn constant(&self) -> bool {
        self.settings.cbr
    }

    pub fn frames(&self) -> FrameRate {
        self.opened
    }

    /// The bitrate in bits a second.
    pub fn bits(&self) -> u32 {
        let scaled = self.settings.bps() as f64 * self.opened.fps() / self.settings.fps.fps();
        (scaled.round() as u64).clamp(1, u64::from(u32::MAX)) as u32
    }

    /// The decoder's buffer in bytes, as H.264's and H.265's encoders take it.
    pub fn buffer_bytes(&self) -> u32 {
        self.settings.vbv().div_ceil(8)
    }

    /// The rate `settings` ask for, where it is another.
    pub fn changed(&self, settings: &CaptureSettings) -> Option<Self> {
        self.settings.changed(settings).map(|settings| Self {
            settings,
            opened: self.opened,
        })
    }

    /// The frames from one scheduled key frame to the next, all there are where none is.
    pub fn period(&self) -> u32 {
        let seconds = self.settings.keyframe_interval_s;
        if seconds > 0.0 {
            (seconds * self.opened.fps()).round().max(1.0) as u32
        } else {
            u32::MAX
        }
    }

    /// The time of the picture `count`, in the unit of a sample's.
    pub fn time(&self, count: u64) -> i64 {
        (u128::from(count) * u128::from(TICKS_A_SECOND) * u128::from(self.opened.den)
            / u128::from(self.opened.num)) as i64
    }
}

/// Whose curve maps the quality index onto the encoder's quantizer: the engine behind an encoder of
/// Media Foundation is the one the vendor's own interface drives.
pub(super) fn engine(vendor: u32) -> Hardware {
    match vendor {
        0x10de => Hardware::Nvenc,
        0x8086 => Hardware::VaapiIntel,
        _ => Hardware::Vaapi,
    }
}

/// The quantizer `crf` selects, as the property takes it: the default's and each picture kind's in
/// sixteen bits of their own.
pub(super) fn quantizer(codec: Codec, engine: Hardware, crf: u32) -> u64 {
    u64::from(codec.hardware_quantizer(engine, crf as i32)) * 0x0001_0001_0001_0001
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(fps: f64, kbps: i32) -> CaptureSettings {
        CaptureSettings {
            target_fps: fps,
            video_bitrate_kbps: kbps,
            video_cbr_mode: true,
            ..Default::default()
        }
    }

    /// A picture's share of the bitrate follows the capture's frame rate, though the encoder keeps
    /// the one it was opened at.
    #[test]
    fn a_picture_keeps_its_share_at_another_frame_rate() {
        let opened = Rate::new(&settings(60.0, 6_000));
        assert_eq!(opened.bits(), 6_000_000);
        assert_eq!(opened.changed(&settings(60.0, 6_000)), None);
        for (fps, kbps) in [
            (30.0, 6_000),
            (120.0, 6_000),
            (59.94, 2_500),
            (240.0, 80_000),
        ] {
            let rate = opened.changed(&settings(fps, kbps)).unwrap();
            let due = f64::from(kbps) * 1000.0 / fps;
            let told = f64::from(rate.bits()) / rate.frames().fps();
            assert!((told - due).abs() < 1.0, "{told}, not {due}, at {fps}");
            assert_eq!(rate.frames(), opened.frames());
            let buffer = f64::from(rate.buffer_bytes()) * 8.0;
            assert!((buffer - due * 1.5).abs() <= 8.0, "{buffer} at {fps}");
        }
    }

    /// No rate wraps, and none is zero.
    #[test]
    fn a_rate_stays_in_its_field() {
        let mut most = settings(1.0, i32::MAX);
        assert_eq!(Rate::new(&most).bits(), u32::MAX);
        most.target_fps = 1000.0;
        assert_eq!(Rate::new(&settings(60.0, 0)).bits(), 1);
        assert!(Rate::new(&settings(60.0, 0)).buffer_bytes() >= 1);
    }

    /// The pictures' times rise by the frame's length without drifting, for as long as a session
    /// lives.
    #[test]
    fn the_time_does_not_drift() {
        let rate = Rate::new(&settings(60_000.0 / 1001.0, 1_000));
        assert_eq!(rate.time(0), 0);
        assert_eq!(rate.time(60_000), 1001 * 10_000_000);
        let year = 60 * 60 * 24 * 365 * 60;
        assert!(rate.time(year + 1) > rate.time(year));
    }

    /// Key frames come at their interval, or never by themselves.
    #[test]
    fn key_frames_come_at_their_interval() {
        let mut every = settings(30.0, 1_000);
        assert_eq!(Rate::new(&every).period(), u32::MAX);
        every.keyframe_interval_s = 2.0;
        assert_eq!(Rate::new(&every).period(), 60);
    }

    /// Every kind of picture gets the quantizer the engine's own curve reads.
    #[test]
    fn the_quantizer_is_told_for_every_kind() {
        for vendor in [0x10de, 0x8086, 0x1002, 0x4d4f_4351] {
            let engine = engine(vendor);
            let told = quantizer(Codec::H264, engine, 25);
            let one = u64::from(Codec::H264.hardware_quantizer(engine, 25));
            for shift in [0, 16, 32, 48] {
                assert_eq!((told >> shift) & 0xffff, one);
            }
        }
    }
}
