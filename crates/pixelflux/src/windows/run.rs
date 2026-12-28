/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The capture of one monitor from its start to its stop: the thread that waits for the screen,
//! codes what it shows when a frame is due (`capturer::cadence`), applies what the consumer asks
//! for meanwhile, and opens the source again when it is lost.
//!
//! Only an error of the first opening ends a capture, and not that one while another desktop than
//! the user's is on the screen, as when the computer is locked. Later on a monitor may change its
//! mode, be unplugged, or lose its device. In all of these the source is opened again, ever further
//! apart (`Recovery`), the stream going on where it was, and a capture whose source stays away says
//! that it captures nothing until it is back. A source is opened again as well when Windows shows a
//! desktop of its own, or the user's once more (`secure`), and the client gets a key frame.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::adapters::Gpu;
use super::awake::Awake;
use super::secure::{away, secure};
use super::source::{Source, reads};
use super::urgency::Urgency;
use super::{Apartment, Physical, monitors};
use crate::capturer::cadence::{Cadence, Recovery, Step};
use crate::capturer::fit::Size;
use crate::capturer::follow::Follow;
use crate::capturer::{Changed, Lost};
use crate::encoders::FrameSource;
use crate::encoders::reference::ReferenceReport;
use crate::encoders::software::{EncodedStripe, FrameTiming};
use crate::geometry::{Physical as Pixels, Rectangle};
use crate::pace::TickTrigger;
use crate::pipeline::X11Pipeline;
use crate::screen_change::ChangeRect;
use crate::still::{StillPixels, StillRefresh, StillSink};
use crate::{CaptureSettings, LiveTunables};

/// The longest the capture waits without looking whether it was stopped.
const LONGEST_WAIT: Duration = Duration::from_millis(100);
/// How often a quiet source is asked whether it still stands.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// How long a source may take to give its first picture, which each gives as it starts.
const FIRST_PICTURE: Duration = Duration::from_secs(2);

/// What the consumer's threads tell a running capture and read of it.
pub(super) struct Controls {
    pub stop: AtomicBool,
    /// The source has been gone for so long that the capture delivers nothing.
    pub gone: AtomicBool,
    /// Why the source was lost, or could not be opened again, while it is.
    pub lost: Mutex<Option<String>>,
    pub force_idr: AtomicBool,
    pub reference_reports: Mutex<Vec<ReferenceReport>>,
    /// Published after the three below it, so that a set flag is never read with an old value.
    pub rate_dirty: AtomicBool,
    pub bitrate_kbps: AtomicI32,
    pub vbv_mult_milli: AtomicI32,
    /// Frames a second as `f64` bits.
    pub fps_bits: AtomicU64,
    pub link_kbps: AtomicI32,
    pub tunables: Mutex<Option<LiveTunables>>,
    /// Whether the pointer is to be drawn into the pictures, where the consumer changed its mind.
    pub cursor_rendering: Mutex<Option<bool>>,
    /// The size the consumer shows the monitor at now, where it changed while the capture ran.
    pub size: Mutex<Option<(i32, i32)>>,
    /// Every tile of a still screen is wanted again.
    pub still_wanted: AtomicBool,
    /// The codec the pipeline streams, as `Codec::id`; `u32::MAX` until one stands.
    pub codec: AtomicU32,
    pub report: Arc<crate::report::StreamReport>,
}

impl Controls {
    pub fn new(s: &CaptureSettings) -> Self {
        Self {
            stop: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            lost: Mutex::default(),
            force_idr: AtomicBool::new(false),
            reference_reports: Mutex::default(),
            rate_dirty: AtomicBool::new(false),
            bitrate_kbps: AtomicI32::new(s.video_bitrate_kbps),
            vbv_mult_milli: AtomicI32::new((s.video_vbv_multiplier * 1000.0).round() as i32),
            fps_bits: AtomicU64::new(s.target_fps.max(1.0).to_bits()),
            link_kbps: AtomicI32::new(s.video_link_kbps),
            tunables: Mutex::default(),
            cursor_rendering: Mutex::default(),
            size: Mutex::default(),
            still_wanted: AtomicBool::new(false),
            codec: AtomicU32::new(u32::MAX),
            report: crate::report::StreamReport::new("windows"),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The rate the consumer last asked for, written into `settings`.
    fn read_rate(&self, settings: &mut CaptureSettings) {
        settings.video_bitrate_kbps = self.bitrate_kbps.load(Ordering::Relaxed);
        settings.video_vbv_multiplier =
            f64::from(self.vbv_mult_milli.load(Ordering::Relaxed)) / 1000.0;
        settings.target_fps = f64::from_bits(self.fps_bits.load(Ordering::Relaxed)).max(1.0);
        settings.video_link_kbps = self.link_kbps.load(Ordering::Relaxed);
    }
}

/// Where a capture hands its stream.
pub(super) struct Sinks {
    pub frames: Box<dyn FnMut(Vec<EncodedStripe>) + Send>,
    /// The exact pixels of a still screen (`CaptureSettings::still_lossless`).
    pub still: Option<StillSink>,
}

/// The encoder, and where it was made to read its frames from, which it may have fallen back from
/// since.
struct Coder {
    pipeline: X11Pipeline,
    made_for: FrameSource,
}

/// Whether two sources of frames are the same device's, or both the host's.
fn same_frames(a: FrameSource, b: FrameSource) -> bool {
    match (a, b) {
        (FrameSource::Texture { device: a }, FrameSource::Texture { device: b }) => a == b,
        (FrameSource::Host { .. }, FrameSource::Host { .. }) => true,
        _ => false,
    }
}

/// A running capture.
struct Run {
    controls: Arc<Controls>,
    /// What the consumer asked for: its size is the box the monitor is fitted into.
    settings: CaptureSettings,
    /// The size streamed.
    output: Size,
    sinks: Sinks,
    still: StillRefresh,
    cadence: Cadence,
    // Declared ahead of what they read from, so they go first.
    coder: Option<Coder>,
    source: Option<Source>,
    gpu: Option<Gpu>,
    /// Whether the source was opened while Windows showed a desktop of its own.
    secure: bool,
    /// The number the next frame goes out under.
    next_frame: u16,
    /// The changes of the picture being coded, in the output's pixels.
    changed: Vec<Rectangle<i32, Pixels>>,
    /// When the source came up, until its first picture came.
    awaited: Option<Instant>,
    /// The frames sent since the log last said how many.
    count: u32,
    /// How many ways in were passed over for giving no picture.
    skipped: usize,
}

impl Run {
    /// Take the size the consumer last asked for; whether what is streamed changes with it, as it
    /// does not where the capture follows its monitor whatever the size.
    fn resized(&mut self) -> bool {
        let Some(size) = self.controls.size.lock().unwrap().take() else {
            return false;
        };
        let had = (self.settings.width, self.settings.height);
        (self.settings.width, self.settings.height) = size;
        had != size && !self.settings.auto_adjust_screen_capture_size
    }

    /// Open the source on the display `device`, and have the encoder follow it.
    fn open(&mut self, device: &str) -> Result<(), String> {
        self.controls.read_rate(&mut self.settings);
        self.resized();
        // The source before this one came to a picture.
        let shown = self.coder.is_some() && self.awaited.is_none();
        let secure = secure().is_some();
        if std::mem::replace(&mut self.secure, secure) != secure {
            self.controls.force_idr.store(true, Ordering::Release);
        }
        let source = Source::open(&self.settings, device, self.gpu.take(), self.skipped, shown)?;
        let (facts, output) = (source.capturer.facts().clone(), source.geometry.output);
        let frames = source.frames(self.settings.codec);
        let size_changed = self.output != output;
        let mut settings = self.settings.clone();
        (settings.width, settings.height) = (output.width as i32, output.height as i32);
        settings.encode_node_index = source.encode;
        settings.use_cpu |= source.encode < 0;
        let again = self.coder.is_some();
        let kept = self.coder.take().and_then(|mut coder| {
            (same_frames(coder.made_for, frames) && coder.pipeline.reshape(&settings, size_changed))
                .then_some(coder)
        });
        let coder = kept.unwrap_or_else(|| {
            let mut pipeline = X11Pipeline::reading(settings.clone(), frames, "Windows");
            pipeline.renumber_from(self.next_frame);
            println!("{}", pipeline.settings_line(&settings));
            Coder {
                pipeline,
                made_for: frames,
            }
        });
        let adapter = source
            .gpu
            .as_ref()
            .map_or("the desktop", |gpu| gpu.adapter.name.as_str());
        println!(
            "[Windows] Capture {} for {device}: {}x{} on {adapter} through {}{}, streamed at {}x{}",
            if again { "restarted" } else { "started" },
            facts.width,
            facts.height,
            facts.path,
            if facts.hdr_white.is_some() {
                ", HDR mapped to 8 bits"
            } else {
                ""
            },
            output.width,
            output.height,
        );
        crate::report::source_dimensions(facts.width as i32, facts.height as i32);
        crate::report::size(output.width as i32, output.height as i32);
        self.output = output;
        self.gpu.clone_from(&source.gpu);
        self.source = Some(source);
        self.coder = Some(coder);
        self.awaited = Some(Instant::now());
        self.describe();
        Ok(())
    }

    /// Say in the report how the pictures reach the encoder, as it is now.
    fn describe(&self) {
        let (Some(source), Some(coder)) = (&self.source, &self.coder) else {
            return;
        };
        let textures = matches!(coder.pipeline.source(), FrameSource::Texture { .. });
        crate::report::capture_reason("");
        crate::report::zero_copy_available(source.carried.is_none());
        crate::report::capture(
            source.capturer.facts().path,
            textures && source.carried.is_none(),
        );
        for (way, why) in &source.declined {
            crate::report::capture_declined(way, why);
        }
        match &source.carried {
            Some(why) => crate::report::capture_declined("textures", why),
            None if !textures => {
                crate::report::capture_declined("textures", "the encoder reads none");
            }
            None => {}
        }
        self.controls
            .codec
            .store(coder.pipeline.codec().id(), Ordering::Relaxed);
    }

    /// Let the lost source go, and what was made on its device where that went too.
    fn close(&mut self, lost: &Lost) {
        if let Some(coder) = &mut self.coder {
            coder.pipeline.leave_source();
        }
        self.source = None;
        if lost.device {
            if self
                .coder
                .as_ref()
                .is_some_and(|c| matches!(c.made_for, FrameSource::Texture { .. }))
            {
                self.coder = None;
            }
            self.gpu = None;
        }
    }

    /// Apply what the consumer asked for since the last frame.
    fn apply(&mut self) {
        let (Some(coder), Some(source)) = (&mut self.coder, &mut self.source) else {
            return;
        };
        let pipeline = &mut coder.pipeline;
        for report in std::mem::take(&mut *self.controls.reference_reports.lock().unwrap()) {
            pipeline.take_report(report);
        }
        if self.controls.rate_dirty.swap(false, Ordering::Acquire) {
            self.controls.read_rate(&mut self.settings);
            pipeline.update_rate(
                self.settings.video_bitrate_kbps,
                self.settings.video_vbv_multiplier,
                self.settings.target_fps,
            );
        }
        self.settings.video_link_kbps = self.controls.link_kbps.load(Ordering::Relaxed);
        pipeline.set_link_rate(self.settings.video_link_kbps);
        let drawn = self.settings.capture_cursor;
        if let Some(tunables) = self.controls.tunables.lock().unwrap().take() {
            tunables.apply_to(&mut self.settings);
            pipeline.update_tunables(&tunables);
        }
        if let Some(draw) = self.controls.cursor_rendering.lock().unwrap().take() {
            self.settings.capture_cursor = draw;
        }
        if self.settings.capture_cursor != drawn {
            source.capturer.show_cursor(self.settings.capture_cursor);
            source.renew();
        }
    }

    /// Code the newest picture for `trigger`; whether a frame came of it.
    fn code(&mut self, trigger: TickTrigger) -> Result<bool, Lost> {
        self.apply();
        let (Some(coder), Some(source)) = (&mut self.coder, &mut self.source) else {
            return Ok(false);
        };
        let Some(picture) = source.capturer.picture() else {
            return Ok(false);
        };
        // The first picture of a source may be as old as the screen has been still, and one coded
        // again shows the screen of now.
        let fresh = trigger == TickTrigger::HostFrame;
        let first = self.awaited.take().is_some();
        let now_ns = crate::clock::now_ns();
        let captured_ns = if fresh && !first {
            picture.captured_ns.min(now_ns)
        } else {
            now_ns
        };
        self.changed.clear();
        let known = match picture.changed {
            Changed::Somewhere => false,
            Changed::Nothing => true,
            Changed::At(rects) => {
                self.changed
                    .extend(rects.iter().map(|r| source.geometry.scaled(r)));
                true
            }
        };
        let lost = |reason| Lost {
            device: true,
            reason,
        };
        source.place_mark(&mut self.changed).map_err(lost)?;
        let changed = match (known, self.changed.is_empty()) {
            (false, _) => Changed::Somewhere,
            (true, true) => Changed::Nothing,
            (true, false) => Changed::At(&self.changed),
        };
        let pipeline = &mut coder.pipeline;
        let requested = self.controls.force_idr.swap(false, Ordering::AcqRel);
        if requested {
            pipeline.request_idr();
        }
        let Some(payload) = source.picture(reads(pipeline)).map_err(lost)? else {
            return Ok(false);
        };
        let started_ns = crate::clock::now_ns();
        let texture = matches!(pipeline.source(), FrameSource::Texture { .. });
        let mut stripes = pipeline.process_picture(payload, changed);
        FrameTiming::stamp(&mut stripes, captured_ns, started_ns);
        // The session may have given up reading textures.
        let fell_back = texture && !matches!(pipeline.source(), FrameSource::Texture { .. });
        if self.controls.codec.load(Ordering::Relaxed) != pipeline.codec().id() || fell_back {
            self.describe();
        }
        self.refresh_still(known, requested);
        if let Some(source) = &mut self.source {
            source.capturer.coded();
        }
        let sent = !stripes.is_empty();
        if sent {
            self.count += 1;
            self.next_frame = (stripes[stripes.len() - 1].frame_id as u16).wrapping_add(1);
            if fresh {
                self.note_change(known);
            }
            (self.sinks.frames)(stripes);
        }
        Ok(sent)
    }

    /// Count the change for those who wait for the screen to settle.
    fn note_change(&self, known: bool) {
        let changes = crate::screen_change::global();
        if known {
            let rects: Vec<ChangeRect> = self
                .changed
                .iter()
                .filter_map(|r| ChangeRect::from_damage(r.loc.x, r.loc.y, r.size.w, r.size.h, 1))
                .collect();
            changes.note_damage(self.settings.display_id, &rects);
        } else {
            changes.note_change(self.settings.display_id, None);
        }
    }

    /// Hand the consumer the exact pixels of a still screen, where it asked for them. Only a
    /// capture told of every change sends any, which GDI is not.
    fn refresh_still(&mut self, known: bool, requested: bool) {
        let (Some(sink), Some(coder), Some(source)) =
            (&mut self.sinks.still, &self.coder, &mut self.source)
        else {
            return;
        };
        if source.gpu.is_none() {
            return;
        }
        let now = Instant::now();
        let again = self.controls.still_wanted.swap(false, Ordering::Relaxed) || requested;
        let rows = (coder.pipeline.subsamples() && self.still.wants_pixels(now))
            .then(|| source.rows())
            .flatten();
        let pixels = rows.map(|(data, stride)| StillPixels {
            data,
            stride,
            rgba: false,
        });
        let updates = self.still.frame(
            self.output.width as i32,
            self.output.height as i32,
            known.then_some(&self.changed[..]),
            pixels,
            again,
            now,
        );
        if !updates.is_empty() {
            sink(updates);
        }
    }

    /// One turn with an open source: code what is due, or wait for a change until something is.
    fn turn(&mut self) -> Result<(), Lost> {
        let now = Instant::now();
        let period = Duration::from_secs_f64(
            1.0 / f64::from_bits(self.controls.fps_bits.load(Ordering::Relaxed)).max(1.0),
        );
        match self.cadence.next(period, now) {
            Step::Code(trigger) => {
                let sent = self.code(trigger)?;
                self.cadence.coded(trigger, period, now, sent);
                match self.awaited {
                    Some(up) if up.elapsed() >= FIRST_PICTURE => {
                        self.skipped += 1;
                        Err(Lost::source("no picture came"))
                    }
                    _ => Ok(()),
                }
            }
            Step::Wait(until) => {
                let Some(source) = &mut self.source else {
                    return Ok(());
                };
                let wait = until.saturating_duration_since(now).min(LONGEST_WAIT);
                if source.capturer.poll(wait)? {
                    source.renew();
                    self.cadence.changed();
                }
                Ok(())
            }
        }
    }
}

/// Capture monitor `settings.display_id` until `controls.stop`, telling `started` once whether it
/// came up, or waits for the user's desktop to be back on the screen.
///
/// # Errors
/// The first opening failed with that desktop on the screen.
pub(super) fn run(
    settings: CaptureSettings,
    controls: Arc<Controls>,
    started: &Sender<Result<(), String>>,
    sinks: Sinks,
) -> Result<(), String> {
    let _com = Apartment::enter();
    let _pixels = Physical::enter();
    let _report = crate::report::enter(&controls.report);
    let _urgency = Urgency::enter();
    crate::boost_thread_priority(-15);
    let _awake = Awake::display();
    let id = settings.display_id;
    let mut device = monitors::at(id)
        .ok_or_else(|| format!("there is no monitor {id}"))?
        .device;
    let mut _claim = monitors::Claim::new(&device);
    let mut run = Run {
        controls: controls.clone(),
        still: StillRefresh::with_max_mib(settings.still_max_mib),
        settings,
        output: Size {
            width: 0,
            height: 0,
        },
        sinks,
        cadence: Cadence::default(),
        coder: None,
        source: None,
        gpu: None,
        secure: false,
        next_frame: 0,
        changed: Vec::new(),
        awaited: None,
        count: 0,
        skipped: 0,
    };
    let mut recovery = Recovery::default();
    // Asked on both sides of the opening, which the desktop may come back during.
    let hidden = away();
    match run.open(&device) {
        Ok(()) => recovery.up(Instant::now()),
        Err(why) if hidden || away() => {
            eprintln!("[Windows] Capture of {device} waits for the user's desktop: {why}");
            *controls.lost.lock().unwrap() = Some(why);
            recovery.lost(Instant::now());
        }
        Err(why) => return Err(why),
    }
    let _ = started.send(Ok(()));
    let mut checked = Instant::now();
    let mut follow = Follow::new(id);
    while !controls.stopped() {
        let now = Instant::now();
        if run.source.is_some() && run.secure != secure().is_some() {
            run.close(&Lost::source("the desktop was switched"));
            recovery = Recovery::default();
            recovery.lost(now);
        }
        if run.source.is_some() && run.resized() {
            run.close(&Lost::source("its page has another size"));
            recovery = Recovery::default();
            recovery.lost(now);
        }
        let outcome = if run.source.is_none() {
            controls.gone.store(recovery.gone(now), Ordering::Release);
            let left = recovery
                .retry_at()
                .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
            if !left.is_zero() {
                thread::sleep(left.min(LONGEST_WAIT));
                continue;
            }
            if let Some(other) = follow.moved(&device, &monitors::names(), now) {
                device.clone_from(other);
                _claim = monitors::Claim::new(&device);
            }
            run.open(&device).map_err(Lost::source).inspect(|()| {
                recovery.up(Instant::now());
                controls.gone.store(false, Ordering::Release);
                *controls.lost.lock().unwrap() = None;
            })
        } else {
            let turned = run.turn();
            let since = now.duration_since(checked);
            if turned.is_ok() && since >= CHECK_EVERY {
                checked = now;
                crate::log::debug!(
                    "[Windows] {device}: {:.2} frames a second",
                    f64::from(std::mem::take(&mut run.count)) / since.as_secs_f64()
                );
                match follow.moved(&device, &monitors::names(), Instant::now()) {
                    Some(_) => Err(Lost::source("another monitor has its place")),
                    None => run.source.as_mut().map_or(Ok(()), Source::check),
                }
            } else {
                turned
            }
        };
        if let Err(lost) = outcome {
            let mut told = controls.lost.lock().unwrap();
            if told.as_ref() != Some(&lost.reason) {
                eprintln!("[Windows] Capture of {device} interrupted: {}", lost.reason);
                *told = Some(lost.reason.clone());
            }
            drop(told);
            run.close(&lost);
            recovery.lost(Instant::now());
        }
    }
    if let Some(coder) = &mut run.coder {
        coder.pipeline.leave_source();
    }
    Ok(())
}
