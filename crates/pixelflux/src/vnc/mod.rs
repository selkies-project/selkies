/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The VNC capture source: a remote framebuffer as a pixelflux capture, so the picture any VNC
//! (RFB, RFC 6143) server shows streams through the same pipeline as a local desktop.
//!
//! Why a network source beside the local captures: a machine's display exists from power-on --
//! firmware screens, boot menus, operating system installers -- and no capture on that machine
//! can see it, because there is no desktop yet. A VNC connection to a virtual machine's
//! framebuffer can. The server's updates are decoded into 32-bit pixels, the shared pipeline
//! encodes them with whatever encoder the settings select, and the frames go to the same
//! `FrameSink` every backend feeds. Interaction flows the other way through a [`Remote`]: keysyms
//! become key events and the pointer a pointer event, so the remote machine is driven and not
//! only watched.
//!
//! `CaptureSettings::vnc_url` selects it on every platform, in place of the local backend; empty,
//! the default, leaves that one alone. `CaptureSettings::vnc_username` and `vnc_password` answer a
//! server that asks for them, and `vnc_certificate` names the one certificate it may show.
//!
//! ## Parts
//!
//! | Module | What it holds |
//! |--------|---------------|
//! | `transport` | The server's address and the connection: TCP, or `websocket` over it, `tls` under either |
//! | `handshake` | Protocol versions 3.3, 3.7, and 3.8, and the security types |
//! | `logins` | The answers a password is given in outside of TLS |
//! | `message` | The messages both ways and the pseudo-encodings |
//! | `rects`, `zrle`, `tight` | The encodings that carry pixels |
//! | `inflate` | The zlib streams of those that compress them |
//! | `framebuffer` | The picture they are decoded into, and what changed |
//! | `screen` | The picture as published to the encoder, update by update |
//! | `session` | Connecting, reading, and connecting again |
//! | `writer` | The queue to the server, and the watch for updates that stopped |
//! | `clipboard` | Text both ways, in Latin-1, or in UTF-8 by the extension or by TightVNC's own messages |
//! | `encode` | The published picture through the frame pipeline |
//! | `cursor` | The server's pointer as cursor images |
//!
//! ## Threads
//!
//! A capture runs four. The session's thread waits on the socket and decodes; the writer's sends
//! what input and the session queue, so a key leaves while the connection is still or an update
//! is half read; the encoder's paces and codes the published picture; and the delivery's calls
//! the consumer, one frame in flight, as every backend's does.
//!
//! ## What the server may do
//!
//! The server is not trusted. Whatever it sends either decodes within fixed bounds (the
//! framebuffer's size, the bytes an encoding may take for a rectangle, the length of a text) or
//! ends the connection, which is then made again with growing waits.

mod clipboard;
mod cursor;
mod encode;
mod framebuffer;
mod handshake;
mod inflate;
mod logins;
mod message;
mod rects;
mod screen;
mod session;
mod tight;
#[cfg_attr(not(feature = "tls"), path = "no_tls.rs")]
mod tls;
mod transport;
mod websocket;
mod wire;
mod writer;
mod zrle;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

pub(crate) use cursor::set_sink as set_cursor_sink;

use crate::encoders::reference::ReferenceReport;
use crate::report::StreamReport;
use crate::sink::{ClipboardSink, Delivery, FrameSink};
use crate::{CaptureSettings, Error, LiveTunables, SHUTDOWN, join_within};
use handshake::Failure;
use screen::Screen;
use tls::Trust;
use transport::Target;
use writer::{Outbound, Outbox};

/// How long a start waits to learn whether the server refuses it. A console bridged over a
/// cluster's API was measured taking 20 s to its first framebuffer size.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// The type the server's text goes to the clipboard sink as.
const TEXT_MIME: &str = "text/plain;charset=utf-8";

/// Holds a line the server decides on, as each new size is, to ten at once and then one a second:
/// one that changes its size without end would fill the disk with them.
#[derive(Default)]
struct Spaced {
    /// The lines that count against the next, and since when.
    said: u32,
    since: Option<Instant>,
}

impl Spaced {
    const AT_ONCE: u32 = 10;

    /// Whether the line may be said `now`, which then counts.
    fn may(&mut self, now: Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        let passed = now.saturating_duration_since(since).as_secs();
        if passed > 0 {
            let passed = u32::try_from(passed).unwrap_or(u32::MAX);
            self.said = self.said.saturating_sub(passed);
            self.since = Some(now);
        }
        let may = self.said < Self::AT_ONCE;
        self.said += u32::from(may);
        may
    }
}

/// A password, which neither a log line nor a settings value printed for debugging shows.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    pub fn new(password: impl Into<String>) -> Self {
        Self(password.into())
    }

    fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() { "unset" } else { "set" })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long after a move from here the server's word on the pointer is not taken: it may have been
/// on its way by then, and tell where the pointer was before that move.
const POINTER_CROSSES: Duration = Duration::from_millis(500);

/// Who moved the pointer last, and where to.
#[derive(Default)]
struct Pointer {
    /// Where it was put from here, and when.
    put: Option<((u16, u16), Instant)>,
    /// Where something else moved it since.
    moved: Option<(u16, u16)>,
}

impl Pointer {
    /// The pointer was put at `at` from here, which is no move where something else has it there: a
    /// button and the wheel come with the place it is at.
    fn put(&mut self, at: (u16, u16), now: Instant) {
        if self.moved != Some(at) {
            self.put = Some((at, now));
            self.moved = None;
        }
    }

    /// The server says that the pointer is at `at`. UltraVNC says so after every move from here as
    /// well, and TightVNC after some, a second later. A server's words come in the order of the
    /// pointer's places, so once something else moved it, one with the place it was put at from here
    /// says that it went back there, which is a move like any other.
    fn told(&mut self, at: (u16, u16), now: Instant) {
        let ours = self.moved.is_none()
            && self.put.is_some_and(|(put, since)| {
                put == at || now.saturating_duration_since(since) < POINTER_CROSSES
            });
        if !ours {
            self.moved = Some(at);
        }
    }

    /// The framebuffer is `width` by `height` from here on.
    fn fit(&mut self, (width, height): (u16, u16)) {
        if let Some((x, y)) = &mut self.moved {
            (*x, *y) = ((*x).min(width - 1), (*y).min(height - 1));
        }
    }
}

/// What a capture's threads and its consumer share. The consumer's changes are posted here and
/// applied on the thread that owns what they change, as `x11::Controls` does for that backend.
struct Controls {
    stop: AtomicBool,
    /// The encode thread returned, and with it the encoder's session is gone.
    finished: AtomicBool,
    username: String,
    password: Password,
    weak_login: bool,
    trust: Trust,

    force_idr: AtomicBool,
    still_wanted: AtomicBool,
    reference_reports: Mutex<Vec<ReferenceReport>>,
    /// Published after the rates below, which always hold the current values.
    rate_dirty: AtomicBool,
    bitrate_kbps: AtomicI32,
    vbv_mult_milli: AtomicI32,
    fps_bits: AtomicU64,
    link_kbps: AtomicI32,
    tunables: Mutex<Option<LiveTunables>>,
    /// Whether the pointer is part of the picture, where the server then paints it.
    capture_cursor: AtomicBool,
    cursor_cap: AtomicI32,

    /// The codec the pipeline streams, as `Codec::id`; `u32::MAX` until it is built.
    codec: AtomicU32,
    report: Arc<StreamReport>,
    /// Why the capture failed, or what a running one is getting over.
    error: Mutex<Option<String>>,
    /// The kind of it, where it is the server's.
    trouble: Mutex<Option<Trouble>>,
    clipboard: Mutex<Option<Arc<dyn ClipboardSink>>>,
    /// The size last asked of the server, for each connection to ask for.
    wanted_size: Mutex<Option<(u16, u16)>>,
    /// The server now connected takes a key's number beside its keysym.
    key_numbers: AtomicBool,
    pointer: Mutex<Pointer>,

    screen: Screen,
    outbox: Outbox,
}

impl Controls {
    fn new(settings: &CaptureSettings, trust: Trust) -> Self {
        Self {
            stop: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            username: settings.vnc_username.clone(),
            password: settings.vnc_password.clone(),
            weak_login: settings.vnc_weak_login,
            trust,
            force_idr: AtomicBool::new(false),
            still_wanted: AtomicBool::new(false),
            reference_reports: Mutex::default(),
            rate_dirty: AtomicBool::new(false),
            bitrate_kbps: AtomicI32::new(settings.video_bitrate_kbps),
            vbv_mult_milli: AtomicI32::new((settings.video_vbv_multiplier * 1000.0).round() as i32),
            fps_bits: AtomicU64::new(settings.target_fps.to_bits()),
            link_kbps: AtomicI32::new(settings.video_link_kbps),
            tunables: Mutex::default(),
            capture_cursor: AtomicBool::new(settings.capture_cursor),
            cursor_cap: AtomicI32::new(settings.cursor_size_cap),
            codec: AtomicU32::new(u32::MAX),
            report: StreamReport::new("vnc"),
            error: Mutex::default(),
            trouble: Mutex::default(),
            clipboard: Mutex::default(),
            wanted_size: Mutex::default(),
            key_numbers: AtomicBool::new(false),
            pointer: Mutex::default(),
            screen: Screen::default(),
            outbox: Outbox::default(),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Tell every thread to end, waking those that wait.
    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.outbox.cut();
        self.screen.wake();
    }

    /// End the capture for `why`.
    fn fail(&self, why: String) {
        self.set_error(Some(why));
        self.signal_stop();
    }

    fn set_error(&self, why: Option<String>) {
        *lock(&self.error) = why;
    }

    fn set_trouble(&self, trouble: Option<Trouble>) {
        *lock(&self.trouble) = trouble;
    }

    /// Ask the server for a framebuffer of `size`, or without one for the size last asked for,
    /// which a server that was away does not have. It is kept and queued under one lock, so the
    /// size asked for last is also the last to go out. Whether it was queued.
    fn ask_size(&self, size: Option<(u16, u16)>) -> bool {
        let mut wanted = lock(&self.wanted_size);
        *wanted = size.or(*wanted);
        wanted.is_some_and(|(width, height)| self.outbox.push(Outbound::Size { width, height }))
    }

    /// Wait `time`, or until the capture stops.
    fn rest(&self, time: Duration) {
        let until = Instant::now() + time;
        let mut picture = self.screen.lock();
        while !self.stopped() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            picture = self.screen.wait(picture, left);
        }
    }

    fn fps(&self) -> f64 {
        f64::from_bits(self.fps_bits.load(Ordering::Relaxed)).max(1.0)
    }

    fn vbv_multiplier(&self) -> f64 {
        f64::from(self.vbv_mult_milli.load(Ordering::Relaxed)) / 1000.0
    }
}

/// The threads of a capture a stop waits for.
struct Threads {
    encode: JoinHandle<()>,
    deliver: JoinHandle<()>,
}

/// Every capture that runs, for the shutdown of the process.
static LIVE: Mutex<Vec<Weak<Controls>>> = Mutex::new(Vec::new());

/// One capture of a VNC server's framebuffer, which `ScreenCapture` holds while
/// `CaptureSettings::vnc_url` names one.
pub(crate) struct VncCapture {
    target: Target,
    controls: Arc<Controls>,
    threads: Mutex<Option<Threads>>,
    /// The start returned without a refusal.
    started: AtomicBool,
}

impl VncCapture {
    /// A capture of the server `settings` name, not yet connected.
    pub fn new(settings: &CaptureSettings) -> Result<Self, Error> {
        let trust = Trust::new(&settings.vnc_certificate).map_err(Error::Settings)?;
        Ok(Self {
            target: Target::parse(&settings.vnc_url).map_err(Error::Settings)?,
            controls: Arc::new(Controls::new(settings, trust)),
            threads: Mutex::default(),
            started: AtomicBool::new(false),
        })
    }

    /// Connect and stream to `sink`: returns once the server described its framebuffer, or with the
    /// reason it refused the settings. One that cannot be reached is no error: it is tried again
    /// for as long as the capture runs, and [`Self::state`] says why meanwhile. A [`Self::stop`]
    /// ends the wait.
    pub fn start(&self, sink: Arc<dyn FrameSink>, settings: CaptureSettings) -> Result<(), Error> {
        let controls = &self.controls;
        crate::log::debug!("[VNC] Connecting to {}", self.target);
        {
            let _report = crate::report::enter(&controls.report);
            crate::report::capture("RFB", false);
            crate::report::capture_reason("the picture comes over the network");
        }
        let failed = |what: &str, e: std::io::Error| {
            controls.signal_stop();
            Error::Capture(format!("cannot start the VNC {what} thread: {e}"))
        };
        let (started_tx, started) = mpsc::channel();
        {
            let (controls, target) = (controls.clone(), self.target.clone());
            thread::Builder::new()
                .name("vnc-session".into())
                .spawn(move || {
                    crate::boost_thread_priority(-15);
                    session::run(&controls, &target, &started_tx);
                })
                .map_err(|e| failed("session", e))?;
        }
        match started.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) | Err(RecvTimeoutError::Timeout) => {}
            _ if controls.stopped() && lock(&controls.error).is_none() => return Ok(()),
            Ok(Err(why)) => return Err(Error::Capture(why)),
            Err(RecvTimeoutError::Disconnected) => {
                let why = format!("VNC server {}: session ended while it started", self.target);
                controls.fail(why.clone());
                return Err(Error::Capture(why));
            }
        }

        let (deliver_tx, deliver_rx) = mpsc::sync_channel::<Delivery>(1);
        let opening = crate::still::opening(settings.width, settings.height);
        let deliver = thread::Builder::new()
            .name("vnc-deliver".into())
            .spawn(move || {
                crate::boost_thread_priority(-10);
                sink.still(opening);
                while let Ok(delivery) = deliver_rx.recv() {
                    if SHUTDOWN.load(Ordering::Relaxed) {
                        continue;
                    }
                    match delivery {
                        Delivery::Frame(frame) => sink.frames(frame),
                        Delivery::ChoppedFrame(frame, chop) => {
                            sink.frames_with_chop(frame, Some(chop))
                        }
                        Delivery::Still(updates) => sink.still(updates),
                    }
                }
            })
            .map_err(|e| failed("delivery", e))?;
        let encode = {
            let ended = Ended(controls.clone());
            thread::Builder::new()
                .name("vnc-encode".into())
                .spawn(move || {
                    crate::boost_thread_priority(-10);
                    #[cfg(windows)]
                    let _awake = crate::windows::awake::Awake::system();
                    // Blocks while the consumer is more than a frame behind, so nothing queues.
                    encode::run(&ended.0, settings, &|delivery| {
                        let _ = deliver_tx.send(delivery);
                    });
                })
                .map_err(|e| failed("encode", e))?
        };
        let mut live = lock(&LIVE);
        live.retain(|other| other.strong_count() > 0);
        live.push(Arc::downgrade(controls));
        drop(live);
        *lock(&self.threads) = Some(Threads { encode, deliver });
        self.started.store(true, Ordering::Release);
        // A stop that came before the threads were stored could not join them.
        if controls.stopped() {
            self.stop();
        }
        Ok(())
    }

    /// End the capture and wait for its encoder and its last delivery. From within a delivery it
    /// only signals: the threads end once the consumer returns. The session's thread is not
    /// waited for, since a connection being made cannot be interrupted; it holds nothing but
    /// the connection and hands out nothing once stopped.
    pub fn stop(&self) {
        self.controls.signal_stop();
        let Some(Threads { encode, deliver }) = lock(&self.threads).take() else {
            return;
        };
        let here: ThreadId = thread::current().id();
        if encode.thread().id() != here && deliver.thread().id() != here {
            join_within(encode, "VNC", "encode");
            join_within(deliver, "VNC", "delivery");
        }
    }

    /// Whether the capture streams, a connection being made again included.
    pub fn is_running(&self) -> bool {
        self.started.load(Ordering::Acquire) && !self.controls.stopped()
    }

    /// `ScreenCapture::capture_state` for this capture.
    pub fn state(&self) -> (String, Option<String>) {
        let error = lock(&self.controls.error).clone();
        let state = if self.is_running() {
            "running"
        } else if error.is_some() {
            "failed"
        } else {
            "idle"
        };
        (state.to_string(), error)
    }

    pub fn report(&self) -> Arc<StreamReport> {
        self.controls.report.clone()
    }

    /// The codec streamed, as `Codec::id`.
    pub fn codec(&self) -> u32 {
        self.controls.codec.load(Ordering::Relaxed)
    }

    pub fn request_idr(&self) {
        self.controls.force_idr.store(true, Ordering::Relaxed);
    }

    pub fn request_still(&self) {
        self.controls.still_wanted.store(true, Ordering::Relaxed);
    }

    pub fn hand_report(&self, report: ReferenceReport) {
        lock(&self.controls.reference_reports).push(report);
    }

    pub fn update_bitrate(&self, kbps: i32) {
        self.controls.bitrate_kbps.store(kbps, Ordering::Relaxed);
        self.controls.rate_dirty.store(true, Ordering::Release);
    }

    pub fn update_vbv_multiplier(&self, multiplier: f64) {
        self.controls
            .vbv_mult_milli
            .store((multiplier * 1000.0).round() as i32, Ordering::Relaxed);
        self.controls.rate_dirty.store(true, Ordering::Release);
    }

    pub fn update_framerate(&self, fps: f64) {
        self.controls
            .fps_bits
            .store(fps.to_bits(), Ordering::Relaxed);
        self.controls.rate_dirty.store(true, Ordering::Release);
        self.controls.screen.wake();
    }

    pub fn update_link_rate(&self, kbps: i32) {
        self.controls.link_kbps.store(kbps, Ordering::Relaxed);
    }

    pub fn update_tunables(&self, tunables: LiveTunables) {
        self.controls
            .cursor_cap
            .store(tunables.cursor_size_cap, Ordering::Relaxed);
        self.set_cursor_rendering(tunables.capture_cursor);
        *lock(&self.controls.tunables) = Some(tunables);
    }

    /// Have the server paint its pointer into the picture, or hand it to the cursor sink. Where
    /// something else moved it is forgotten with that: the server does not tell of one it paints.
    pub fn set_cursor_rendering(&self, painted: bool) {
        let before = self
            .controls
            .capture_cursor
            .swap(painted, Ordering::Relaxed);
        if before != painted {
            lock(&self.controls.pointer).moved = None;
            cursor::arrow(&self.controls);
            self.controls.outbox.push(Outbound::Encodings);
        }
    }

    /// Hand what the server copies to `sink`, for as long as this capture lives.
    pub fn set_clipboard_sink(&self, sink: Arc<dyn ClipboardSink>) {
        *lock(&self.controls.clipboard) = Some(sink);
    }

    /// Give the server's clipboard the text among `entries`; an error where there is none, as it
    /// takes nothing else.
    pub fn set_clipboard(&self, entries: &[(String, Vec<u8>)]) -> Result<(), Error> {
        let text = entries
            .iter()
            .find(|(mime, _)| mime.starts_with("text/plain"))
            .map(|(_, data)| clipboard::start_of(&String::from_utf8_lossy(data)))
            .ok_or_else(|| {
                Error::Unavailable("a VNC server's clipboard takes text alone".into())
            })?;
        self.controls.outbox.push(Outbound::Text(text));
        Ok(())
    }

    /// The handle input goes through.
    pub fn remote(&self) -> Remote {
        Remote(self.controls.clone())
    }
}

impl Drop for VncCapture {
    /// Signal without joining: the consumer may be dropped from a thread its delivery waits for.
    fn drop(&mut self) {
        self.controls.signal_stop();
    }
}

/// Marks the encode thread's end on whichever way it leaves, a panic included, which must not
/// leave a capture that looks alive and streams nothing.
struct Ended(Arc<Controls>);

impl Drop for Ended {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.fail("the VNC encode thread panicked".to_string());
        }
        self.0.finished.store(true, Ordering::Release);
    }
}

/// What keeps a server's picture away, in kinds that name neither it nor the login: any page may be
/// told them. The words beside them (`ScreenCapture::capture_state`) are for the operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// It cannot be reached, and is tried again.
    Away,
    /// It refused the login, or asks for one that is not set.
    Login,
    /// It showed no certificate the settings take.
    Certificate,
    /// It refused the connection, or speaks nothing this client does.
    Refused,
}

impl From<&Failure> for Trouble {
    /// The kind of a failure after which the server is not tried again.
    fn from(failure: &Failure) -> Self {
        match failure {
            Failure::Login(_) => Self::Login,
            Failure::Certificate(_) => Self::Certificate,
            _ => Self::Refused,
        }
    }
}

/// The remote machine a VNC capture shows, to be driven (`ScreenCapture::remote`). It holds no
/// lock of the capture and never waits for the server, so an input thread keeps one. What is sent
/// while the connection is down, or after the capture stopped, goes nowhere: each call returns
/// whether it was queued.
#[derive(Clone)]
pub struct Remote(Arc<Controls>);

impl Remote {
    /// Press or release the key that types X `keysym`. `number` is the key's XT number with 0x80
    /// set for an extended key, which a server emulating a keyboard prefers to the keysym since
    /// it needs no guess at the layout; None where the caller has none.
    pub fn key(&self, keysym: u32, down: bool, number: Option<u32>) -> bool {
        self.0.outbox.push(Outbound::Key {
            keysym,
            down,
            number,
        })
    }

    /// Whether the server takes the number of [`Self::key`], which it says once connected.
    pub fn takes_key_numbers(&self) -> bool {
        self.0.key_numbers.load(Ordering::Relaxed)
    }

    /// Put the pointer at `(x, y)` in the picture's pixels with `buttons` held: bit 0 the left
    /// one, then the middle and the right, and a press and release of bits 3 to 6 a wheel's step
    /// up, down, left, and right.
    pub fn pointer(&self, x: u16, y: u16, buttons: u8) -> bool {
        let queued = self.0.outbox.push(Outbound::Pointer { x, y, buttons });
        if queued {
            lock(&self.0.pointer).put((x, y), Instant::now());
        }
        queued
    }

    /// Where something other than [`Self::pointer`] moved the pointer, as by hand at the machine
    /// itself, in the picture's pixels. None once it was put elsewhere from here since, and for a
    /// server that does not say so.
    pub fn moved_to(&self) -> Option<(u16, u16)> {
        lock(&self.0.pointer).moved
    }

    /// Ask the server for a framebuffer of this size, and again on each connection made later. It
    /// may refuse, and one that changes sizes for nobody is not asked; the picture says what it is.
    pub fn resize(&self, width: u16, height: u16) -> bool {
        width > 0 && height > 0 && self.0.ask_size(Some((width, height)))
    }

    /// What keeps the server's picture away; None while the connection stands, and once a stop
    /// ended the attempts to reach it. A refusal outlasts the capture it ended.
    pub fn trouble(&self) -> Option<Trouble> {
        let trouble = *lock(&self.0.trouble);
        trouble.filter(|trouble| *trouble != Trouble::Away || !self.0.stopped())
    }

    /// The picture's size, None before the first update.
    pub fn size(&self) -> Option<(u16, u16)> {
        let picture = self.0.screen.lock();
        (picture.published > 0).then_some((picture.width, picture.height))
    }
}

/// Stop every capture ahead of the process's exit, and wait for their encoders, whose sessions
/// may not be released while the process goes down around them.
pub(crate) fn shutdown() {
    set_cursor_sink(None);
    let live: Vec<Arc<Controls>> = lock(&LIVE).iter().filter_map(Weak::upgrade).collect();
    live.iter().for_each(|controls| controls.signal_stop());
    let deadline = Instant::now() + Duration::from_secs(2);
    for controls in live {
        while !controls.finished.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}
