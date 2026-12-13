/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A capture on the in-process compositor streams from its start: its first frame is composited
//! as the start lands, and its clients' frame callbacks come at its cadence from there, wherever
//! the compositor's frame timer stood.
//!
//! With nothing captured that timer fires at its idle interval, a quarter second, and a start
//! left to its next fire waits for it at some phases of the interval and not at others. So each
//! case starts its capture a number of times, a step further into the interval each time, and
//! holds every start to the bound: beside an idle client, which commits nothing a frame could
//! come with; beside one drawing on frame callbacks, which has to be answered at the capture's
//! cadence from the start on; and on a second display while the first one captures, whose own
//! cadence the timer already keeps and has to keep through the other's starts.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs
//! every test at once: `cargo test -p pixelflux --test capture_start -- --include-ignored`.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::observer::Observer;
use common::{Results, wait_until};
use pixelflux::encoders::Codec;
use pixelflux::sink::Frame;
use pixelflux::{CaptureSettings, ScreenCapture, ensure_wayland_display};

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 720;
const FPS: f64 = 30.0;
/// The compositor's frame timer's interval with nothing captured.
const IDLE_INTERVAL: Duration = Duration::from_millis(250);
/// The starts of one case, spread across one idle interval.
const STARTS: u32 = 10;
/// The frame periods a start's frame callbacks are counted over.
const WATCHED_PERIODS: u32 = 10;

fn period() -> Duration {
    Duration::from_secs_f64(1.0 / FPS)
}

fn monotonic_ns() -> i64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec * 1_000_000_000 + now.tv_nsec
}

fn settings(display_id: u32) -> CaptureSettings {
    CaptureSettings {
        width: WIDTH,
        height: HEIGHT,
        codec: Codec::H264,
        target_fps: FPS,
        video_streaming_mode: true,
        use_cpu: true,
        use_wayland: Some(true),
        display_id,
        ..CaptureSettings::default()
    }
}

/// What one start showed: how long after it its first frame was composited, how long after it
/// the client's next frame callback was answered, and how many were over the watched periods.
#[derive(Debug)]
struct Started {
    first_frame: Option<Duration>,
    first_callback: Option<Duration>,
    callbacks: usize,
}

/// Starts a capture of `display` after `settle` without one, watches it and `client` for
/// [`WATCHED_PERIODS`], and stops it.
fn start(display: u32, client: &Observer, settle: Duration) -> Result<Started, String> {
    thread::sleep(settle);
    let composited = Arc::new(AtomicI64::new(0));
    let sink = {
        let composited = composited.clone();
        move |frames: Vec<Frame>| {
            if let Some(frame) = frames.first() {
                let _ = composited.compare_exchange(
                    0,
                    frame.timing.capture_ns,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
        }
    };
    let capture = ScreenCapture::new();
    let (began, began_ns) = (Instant::now(), monotonic_ns());
    capture
        .start_capture(Arc::new(sink), settings(display))
        .map_err(|e| e.to_string())?;
    let watched = period() * WATCHED_PERIODS;
    wait_until(watched + Duration::from_secs(2), || {
        composited.load(Ordering::Relaxed) != 0 && began.elapsed() >= watched
    });
    let _ = capture.stop_capture();
    let callbacks: Vec<Duration> = client
        .frames()
        .into_iter()
        .filter_map(|at| at.checked_duration_since(began))
        .filter(|after| *after <= watched)
        .collect();
    let first_frame = match composited.load(Ordering::Relaxed) {
        0 => None,
        at => Some(Duration::from_nanos((at - began_ns).max(0) as u64)),
    };
    Ok(Started {
        first_frame,
        first_callback: callbacks.first().copied(),
        callbacks: callbacks.len(),
    })
}

/// [`STARTS`] starts of a capture of `display`, each a step further into the idle interval.
fn starts(display: u32, client: &Observer) -> Result<Vec<Started>, String> {
    (0..STARTS)
        .map(|step| {
            start(
                display,
                client,
                IDLE_INTERVAL + IDLE_INTERVAL * step / STARTS,
            )
        })
        .collect()
}

fn millis(times: impl Iterator<Item = Option<Duration>>) -> Vec<Option<u128>> {
    times.map(|t| t.map(|t| t.as_millis())).collect()
}

/// Every start's first frame is composited within two frame periods of the start.
fn judge_first_frames(res: &mut Results, label: &str, started: &[Started]) {
    res.check(
        &format!("{label}: every start's first frame comes within two frame periods"),
        started
            .iter()
            .all(|s| s.first_frame.is_some_and(|t| t <= period() * 2)),
        format!(
            "ms after the start: {:?}",
            millis(started.iter().map(|s| s.first_frame))
        ),
    );
}

/// Every start answers the drawing client's frame callback within two frame periods and goes
/// on at the cadence: more than half the watched periods' callbacks, where the idle interval's
/// would be one or two.
fn judge_callbacks(res: &mut Results, label: &str, started: &[Started]) {
    res.check(
        &format!("{label}: every start answers a frame callback within two frame periods"),
        started
            .iter()
            .all(|s| s.first_callback.is_some_and(|t| t <= period() * 2)),
        format!(
            "ms after the start: {:?}",
            millis(started.iter().map(|s| s.first_callback))
        ),
    );
    let counts: Vec<usize> = started.iter().map(|s| s.callbacks).collect();
    res.check(
        &format!("{label}: the frame callbacks keep the capture's cadence from the start"),
        counts.iter().all(|n| *n > WATCHED_PERIODS as usize / 2),
        format!("callbacks in {WATCHED_PERIODS} frame periods: {counts:?}"),
    );
}

/// A client fullscreen on the compositor's `output`th output, mapped at the output's size so
/// a capture of it holds no frame back for content.
fn client(runtime: &Path, socket: &str, output: usize) -> Observer {
    let client = Observer::start(runtime.join(socket), output);
    assert_eq!(
        client.ready(Duration::from_secs(10)),
        Some((WIDTH, HEIGHT, true)),
        "the client maps fullscreen on output {output}"
    );
    client
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn a_capture_streams_from_its_start_wherever_the_frame_timer_stood() {
    let runtime = common::runtime_dir("capturestart");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let mut res = Results::default();
    let socket = ensure_wayland_display(WIDTH, HEIGHT, String::new(), String::new(), 0, None)
        .expect("the compositor starts");
    let control = ScreenCapture::new();
    assert!(
        control
            .create_output(2, WIDTH, HEIGHT, WIDTH, 0, 1.0)
            .expect("an output request"),
        "a second output beside the first"
    );
    let first = client(&runtime.0, &socket, 0);
    let second = client(&runtime.0, &socket, 1);

    match starts(1, &first) {
        Ok(started) => judge_first_frames(&mut res, "an idle client", &started),
        Err(e) => res.check("an idle client: capture", false, e),
    }

    first.draw_on_frame_callbacks();
    match starts(1, &first) {
        Ok(started) => {
            judge_first_frames(&mut res, "a drawing client", &started);
            judge_callbacks(&mut res, "a drawing client", &started);
        }
        Err(e) => res.check("a drawing client: capture", false, e),
    }

    // The first display captures throughout, its client drawing at its cadence, while the second
    // one starts and stops beside it.
    let beside = Arc::new(AtomicUsize::new(0));
    let sink = {
        let beside = beside.clone();
        move |frames: Vec<Frame>| {
            if !frames.is_empty() {
                beside.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    let primary = ScreenCapture::new();
    match primary.start_capture(Arc::new(sink), settings(1)) {
        Err(e) => res.check("beside a capturing display: capture", false, e.to_string()),
        Ok(()) => {
            let streaming = wait_until(Duration::from_secs(5), || {
                beside.load(Ordering::Relaxed) >= 5
            });
            res.check(
                "beside a capturing display: the first display streams",
                streaming,
                beside.load(Ordering::Relaxed),
            );
            second.draw_on_frame_callbacks();
            let (from, callbacks_from) = (Instant::now(), first.frames().len());
            match starts(2, &second) {
                Ok(started) => {
                    judge_first_frames(&mut res, "beside a capturing display", &started);
                    judge_callbacks(&mut res, "beside a capturing display", &started);
                }
                Err(e) => res.check("beside a capturing display: capture", false, e),
            }
            let periods = from.elapsed().as_secs_f64() * FPS;
            let callbacks = (first.frames().len() - callbacks_from) as f64;
            res.check(
                "beside a capturing display: the first display's clients keep its cadence",
                callbacks >= periods * 0.9 && callbacks <= periods * 1.1,
                format!("{callbacks} frame callbacks in {periods:.0} frame periods"),
            );
            let _ = primary.stop_capture();
        }
    }
    drop((first, second));
    res.finish();
}
