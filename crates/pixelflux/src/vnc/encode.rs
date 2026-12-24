/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The encode thread: the published picture (`screen`) through the pipeline every host frame
//! takes (`pipeline::X11Pipeline`), at the pace every capture keeps (`pace`).
//!
//! The server reports every change it makes, as a compositor does, so the pipeline takes the
//! rectangles for the truth and hashes nothing. A change is coded as it lands where the pace
//! allows, and the timer's ticks run on over a still screen, which its cleanup and its lossless
//! tiles count by.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::Controls;
use super::framebuffer::{PIXEL, Rect};
use super::screen::Picture;
use crate::CaptureSettings;
use crate::encoders::FrameSource;
use crate::encoders::overlay::OverlayState;
use crate::encoders::software::FrameTiming;
use crate::geometry::{Physical, Rectangle};
use crate::pace::{FramePace, TickTrigger};
use crate::pipeline::X11Pipeline;
#[cfg(target_os = "linux")]
use crate::recording_sink::RecordingSink;
use crate::sink::Delivery;
use crate::still::{StillPixels, StillRefresh};

type Damage = Rectangle<i32, Physical>;

/// Encode the picture until the capture stops, handing what comes of each frame to `deliver`.
pub fn run(controls: &Controls, mut settings: CaptureSettings, deliver: &dyn Fn(Delivery)) {
    let _report = crate::report::enter(&controls.report);
    #[cfg(target_os = "linux")]
    let recording = RecordingSink::try_bind(&settings.recording_socket, settings.target_fps);
    let mut pace = FramePace::windowed();
    let mut pipeline: Option<X11Pipeline> = None;
    let mut marked = Marked::new(&settings);
    let mut still = StillRefresh::with_max_mib(settings.still_max_mib);
    while let Some((mut picture, trigger, period)) = controls.next_frame(&mut pace) {
        pace.record_tick(trigger, period, Instant::now(), true);
        let captured_ns = if picture.changed.is_empty() {
            crate::clock::now_ns()
        } else {
            picture.changed_ns
        };
        let mut changed: Vec<Damage> = picture.changed.drain(..).map(damage).collect();
        let (width, height) = (i32::from(picture.width), i32::from(picture.height));

        let resized = (settings.width, settings.height) != (width, height);
        if resized || pipeline.is_none() {
            (settings.width, settings.height) = (width, height);
            settings.video_bitrate_kbps = controls.bitrate_kbps.load(Ordering::Relaxed);
            settings.video_vbv_multiplier = controls.vbv_multiplier();
            settings.target_fps = controls.fps();
            crate::report::size(width, height);
            let reshaped = pipeline
                .as_mut()
                .is_some_and(|pipeline| pipeline.reshape(&settings, true));
            if !reshaped {
                // Released before the next one opens, so no two sessions share the device.
                drop(pipeline.take());
                let source = FrameSource::Host { rgba: false };
                let opened = X11Pipeline::reading(settings.clone(), source, "VNC");
                println!("{}", opened.settings_line(&settings));
                pipeline = Some(opened);
            }
            picture.retired.clear();
        }
        let Some(pipeline) = pipeline.as_mut() else {
            continue;
        };

        #[cfg(target_os = "linux")]
        let recorder_joined = recording.as_ref().is_some_and(|r| r.should_force_idr());
        #[cfg(not(target_os = "linux"))]
        let recorder_joined = false;
        let requested = controls.apply(pipeline, &mut settings);
        if requested || recorder_joined {
            pipeline.request_idr();
        }

        let Picture { pixels, .. } = &*picture;
        let stride = usize::from(picture.width) * PIXEL;
        let frame = marked.draw(pixels, stride, (width, height), resized, &mut changed);
        let encode_start_ns = crate::clock::now_ns();
        let mut stripes = pipeline.process_reported(frame, stride, &changed);
        FrameTiming::stamp(&mut stripes, captured_ns, encode_start_ns);
        controls
            .codec
            .store(pipeline.codec().id(), Ordering::Relaxed);

        let updates = if settings.still_lossless {
            let again = controls.still_wanted.swap(false, Ordering::Relaxed) || requested;
            let pixels = pipeline.subsamples().then_some(StillPixels {
                data: frame,
                stride,
                rgba: false,
            });
            still.frame(width, height, Some(&changed), pixels, again, Instant::now())
        } else {
            Vec::new()
        };
        drop(picture);
        if !updates.is_empty() {
            deliver(Delivery::Still(updates));
        }
        if !stripes.is_empty() {
            #[cfg(target_os = "linux")]
            if let Some(recording) = &recording {
                recording.write_frame(&stripes, width, height);
            }
            controls.report.tally(&stripes);
            deliver(Delivery::Frame(stripes));
        }
    }
}

fn damage(rect: Rect) -> Damage {
    Rectangle::new(
        (i32::from(rect.x), i32::from(rect.y)).into(),
        (i32::from(rect.w), i32::from(rect.h)).into(),
    )
}

impl Controls {
    /// Wait until a frame is due, and take the picture for it with what makes it due and the
    /// frame period; None once the capture stops. Nothing is due before the first update.
    fn next_frame(
        &self,
        pace: &mut FramePace,
    ) -> Option<(std::sync::MutexGuard<'_, Picture>, TickTrigger, Duration)> {
        let mut picture = self.screen.lock();
        // The publication a change held for the source's next frame waits to be passed.
        let mut held: Option<(u64, Instant)> = None;
        loop {
            if self.stopped() {
                return None;
            }
            if picture.published == 0 {
                picture = self.screen.wait(picture, Duration::from_secs(1));
                continue;
            }
            let period = crate::frame_period(self.fps());
            let now = Instant::now();
            let due = pace.next_due(period, now);
            let mut at = due;
            if !picture.changed.is_empty() {
                at = due.min(pace.pull_at(TickTrigger::Damage, period, now));
                if now >= at {
                    let (published, until) = *held.get_or_insert_with(|| {
                        let until = pace.merge_until(period, now).unwrap_or(now);
                        (picture.published, until.min(due))
                    });
                    if now >= until || picture.published != published {
                        return Some((picture, TickTrigger::Damage, period));
                    }
                    at = until;
                }
            } else if now >= due {
                return Some((picture, TickTrigger::Timer, period));
            }
            picture = self.screen.wait(picture, at.saturating_duration_since(now));
        }
    }

    /// Take what the consumer changed since the last frame to `pipeline`; whether it asked for a
    /// key frame.
    fn apply(&self, pipeline: &mut X11Pipeline, settings: &mut CaptureSettings) -> bool {
        for report in std::mem::take(&mut *super::lock(&self.reference_reports)) {
            pipeline.take_report(report);
        }
        if self.rate_dirty.swap(false, Ordering::Acquire) {
            pipeline.update_rate(
                self.bitrate_kbps.load(Ordering::Relaxed),
                self.vbv_multiplier(),
                self.fps(),
            );
        }
        if let Some(tunables) = super::lock(&self.tunables).take() {
            tunables.apply_to(settings);
            pipeline.update_tunables(&tunables);
        }
        pipeline.set_link_rate(self.link_kbps.load(Ordering::Relaxed));
        self.force_idr.swap(false, Ordering::Relaxed)
    }
}

/// The picture with the watermark on it, where the settings name one: a copy of its own, since
/// the published picture is what the next update is compared with.
struct Marked {
    watermark: OverlayState,
    location: i32,
    copy: Vec<u8>,
    /// Where the watermark lies on `copy`.
    drawn: Option<Damage>,
}

impl Marked {
    fn new(settings: &CaptureSettings) -> Self {
        let mut watermark = OverlayState::default();
        if !settings.watermark_path.is_empty() {
            watermark.load_watermark(&settings.watermark_path, 1.0);
        }
        Self {
            watermark,
            location: settings.watermark_location_enum,
            copy: Vec::new(),
            drawn: None,
        }
    }

    /// The frame to encode for `pixels`, what the watermark covers and uncovers added to
    /// `changed`.
    fn draw<'a>(
        &'a mut self,
        pixels: &'a [u8],
        stride: usize,
        (width, height): (i32, i32),
        resized: bool,
        changed: &mut Vec<Damage>,
    ) -> &'a [u8] {
        if !self.watermark.is_active() {
            return pixels;
        }
        if resized || self.copy.len() != pixels.len() {
            self.copy = pixels.to_vec();
            self.drawn = None;
        }
        self.watermark.update_position(width, height, self.location);
        let onto = self.watermark.damage_rect(width, height);
        if onto != self.drawn {
            changed.extend(self.drawn);
            changed.extend(onto);
        }
        // Blending over a mark already there would deepen it, so what lies under it is laid anew.
        for area in changed.iter().copied().chain(onto) {
            let left = area.loc.x.clamp(0, width) as usize * PIXEL;
            let right = (area.loc.x + area.size.w).clamp(0, width) as usize * PIXEL;
            for y in area.loc.y.clamp(0, height)..(area.loc.y + area.size.h).clamp(0, height) {
                let row = y as usize * stride;
                self.copy[row + left..row + right]
                    .copy_from_slice(&pixels[row + left..row + right]);
            }
        }
        self.watermark
            .blend_bgra(&mut self.copy, stride, width, height);
        self.drawn = onto;
        &self.copy
    }
}
