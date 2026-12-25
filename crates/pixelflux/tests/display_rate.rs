/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A display keeps its own refresh when its stream is thinner (`CaptureSettings::display_fps`):
//! the applications on it draw at the display's rate while the capture delivers the stream's.
//!
//! On the in-process compositor, a client drawing on frame callbacks is answered at the display's
//! rate while the capture delivers the stream's, from a capture's start and when the stream is
//! thinned live (`ScreenCapture::update_framerate`), and is held to the stream's rate only where
//! the display takes it as its own: no display rate, or one lifted live
//! (`ScreenCapture::update_display_rate`). The refresh its output advertises is the display's
//! rate throughout, the capture being of a view over that output, as a session's is. On X11 the fake vblank the capture publishes runs at
//! the display's rate.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test display_rate -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::observer::Observer;
use common::{Results, wait_until};
use pixelflux::encoders::Codec;
use pixelflux::sink::Frame;
use pixelflux::{CaptureSettings, ScreenCapture, ensure_wayland_display};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

const WIDTH: i32 = 640;
const HEIGHT: i32 = 360;
const DISPLAY_FPS: f64 = 60.0;
const STREAM_FPS: f64 = 20.0;
/// How long a change settles before the rates are counted, and how long they are counted over.
const SETTLE: Duration = Duration::from_millis(500);
const WINDOW: Duration = Duration::from_secs(2);

fn settings(wayland: bool, target_fps: f64, display_fps: f64) -> CaptureSettings {
    CaptureSettings {
        width: WIDTH,
        height: HEIGHT,
        codec: Codec::H264,
        target_fps,
        display_fps,
        video_streaming_mode: true,
        use_cpu: true,
        use_wayland: Some(wayland),
        display_id: if wayland { 1 } else { 0 },
        ..CaptureSettings::default()
    }
}

/// A capture and the count of the frames it delivered.
fn capture(settings: CaptureSettings) -> Result<(ScreenCapture, Arc<AtomicUsize>), String> {
    let delivered = Arc::new(AtomicUsize::new(0));
    let sink = {
        let delivered = delivered.clone();
        move |frames: Vec<Frame>| {
            if !frames.is_empty() {
                delivered.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    let cap = ScreenCapture::new();
    cap.start_capture(Arc::new(sink), settings)
        .map_err(|e| e.to_string())?;
    Ok((cap, delivered))
}

/// The client's frame callbacks and the capture's frames a second, counted over [`WINDOW`]
/// after [`SETTLE`].
fn rates(client: &Observer, delivered: &AtomicUsize) -> (f64, f64) {
    thread::sleep(SETTLE);
    let (from, frames_from) = (Instant::now(), delivered.load(Ordering::Relaxed));
    thread::sleep(WINDOW);
    let secs = from.elapsed().as_secs_f64();
    let callbacks = client.frames().iter().filter(|at| **at >= from).count();
    let frames = delivered.load(Ordering::Relaxed) - frames_from;
    (callbacks as f64 / secs, frames as f64 / secs)
}

/// Whether a measured `rate` is the `want`ed one, give or take a timer's jitter.
fn near(rate: f64, want: f64) -> bool {
    rate >= want * 0.85 && rate <= want * 1.1
}

/// Checks that the client's frame callbacks come at `callbacks` a second and the capture's
/// frames at `frames`.
fn judge(res: &mut Results, label: &str, measured: (f64, f64), callbacks: f64, frames: f64) {
    let (got_callbacks, got_frames) = measured;
    res.check(
        &format!("{label}: the client draws at {callbacks} fps"),
        near(got_callbacks, callbacks),
        format!("{got_callbacks:.1} frame callbacks a second"),
    );
    res.check(
        &format!("{label}: the capture delivers {frames} fps"),
        near(got_frames, frames),
        format!("{got_frames:.1} frames a second"),
    );
}

/// Checks that the client's output advertises a refresh of `want` frames a second.
fn advertised(res: &mut Results, label: &str, client: &Observer, want: f64) {
    let millihertz = (want * 1000.0) as i32;
    res.check(
        &format!("{label}: the output advertises {want} fps"),
        wait_until(Duration::from_secs(2), || client.refresh() == millihertz),
        client.refresh(),
    );
}

/// The root window's `_FAKE_SCREEN_MILLIHZ`, 0 where it is not set.
fn fake_vblank_millihz() -> u32 {
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return 0;
    };
    let root = conn.setup().roots[screen].root;
    conn.intern_atom(false, b"_FAKE_SCREEN_MILLIHZ")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|atom| {
            conn.get_property(false, root, atom.atom, AtomEnum::CARDINAL, 0, 1)
                .ok()?
                .reply()
                .ok()
        })
        .and_then(|reply| reply.value32()?.next())
        .unwrap_or(0)
}

fn x11(res: &mut Results) {
    let (cap, _) = match capture(settings(false, STREAM_FPS, DISPLAY_FPS)) {
        Ok(started) => started,
        Err(e) => return res.check("x11: capture", false, e),
    };
    let display = (DISPLAY_FPS * 1000.0) as u32;
    res.check(
        "x11: the fake vblank runs at the display's rate",
        wait_until(Duration::from_secs(5), || fake_vblank_millihz() == display),
        fake_vblank_millihz(),
    );
    let _ = cap.update_display_rate(0.0);
    let stream = (STREAM_FPS * 1000.0) as u32;
    res.check(
        "x11: with the display rate lifted, the fake vblank follows the stream",
        wait_until(Duration::from_secs(5), || fake_vblank_millihz() == stream),
        fake_vblank_millihz(),
    );
    let _ = cap.stop_capture();
}

fn wayland(res: &mut Results, client: &Observer) {
    match capture(settings(true, STREAM_FPS, 0.0)) {
        Ok((cap, delivered)) => {
            let measured = rates(client, &delivered);
            judge(
                res,
                "a stream at its display's rate",
                measured,
                STREAM_FPS,
                STREAM_FPS,
            );
            advertised(res, "a stream at its display's rate", client, STREAM_FPS);
            let _ = cap.stop_capture();
        }
        Err(e) => res.check("a stream at its display's rate: capture", false, e),
    }

    let (cap, delivered) = match capture(settings(true, STREAM_FPS, DISPLAY_FPS)) {
        Ok(started) => started,
        Err(e) => return res.check("a thinner stream: capture", false, e),
    };
    let measured = rates(client, &delivered);
    judge(
        res,
        "a stream thinner than its display",
        measured,
        DISPLAY_FPS,
        STREAM_FPS,
    );
    advertised(
        res,
        "a stream thinner than its display",
        client,
        DISPLAY_FPS,
    );

    let thinner = STREAM_FPS / 2.0;
    let _ = cap.update_framerate(thinner);
    let measured = rates(client, &delivered);
    judge(res, "a stream thinned live", measured, DISPLAY_FPS, thinner);
    advertised(res, "a stream thinned live", client, DISPLAY_FPS);

    let _ = cap.update_display_rate(0.0);
    let measured = rates(client, &delivered);
    judge(
        res,
        "a display rate lifted live",
        measured,
        thinner,
        thinner,
    );
    advertised(res, "a display rate lifted live", client, thinner);
    let _ = cap.stop_capture();
}

#[test]
#[ignore = "starts an X server and the in-process Wayland compositor"]
fn a_display_keeps_its_refresh_under_a_thinner_stream() {
    let runtime = common::runtime_dir("display-rate");
    let (_server, display) = common::xvfb(WIDTH, HEIGHT);
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, Some(&display)) };
    let mut res = Results::default();
    x11(&mut res);

    let socket = ensure_wayland_display(WIDTH, HEIGHT, String::new(), String::new(), 0, None)
        .expect("the compositor starts");
    let client = Observer::start(runtime.0.join(&socket), 0);
    assert_eq!(
        client.ready(Duration::from_secs(10)),
        Some((WIDTH, HEIGHT, true)),
        "the client maps fullscreen on the display"
    );
    client.draw_on_frame_callbacks();
    wayland(&mut res, &client);
    drop(client);
    res.finish();
}
