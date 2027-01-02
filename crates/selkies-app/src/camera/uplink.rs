/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A camera on its way to the session: a thread that opens it, encodes its pictures, and hands them
//! to whoever sends them, until its [`Uplink`] is dropped. Most systems give a camera to one at a time,
//! so the people of a room ([`Shows`]) have their pictures from the same thread, behind the session.
//!
//! No picture waits anywhere. The camera gives its newest alone, so one that comes while another is
//! encoded is let go, and none is encoded while [`UNSENT`] frames still wait for the connection.
//! What is let go is always a picture and never a frame, since each frame needs the one before.
//!
//! A connection that has gone silent holds its frames until it is given up, which takes seconds. So
//! the frames are counted for one connection at a time, and another ([`Uplink::renewed`]) begins at
//! none.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use selkies_client_core::VideoCodec;
use selkies_client_core::camera::{CameraEncoder, Coded, RawPicture};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{CameraError, Cameras, RATE, Wish};

/// The frames that may wait for the connection: a quarter of a second's.
const UNSENT: usize = 8;
/// How long the thread waits for a picture before it looks whether it is still wanted.
const LOOK: Duration = Duration::from_millis(50);
/// How long a camera may give nothing; some take seconds to begin.
const SILENT: Duration = Duration::from_secs(10);
/// The pictures a second a room is shown.
const ROOM_RATE: f32 = 15.0;
/// The pictures in a row that may be unreadable, as those a cable spoils are.
const SPOILED: u32 = 60;

/// What sends a frame: its codec, its flags, and its bytes, which it drops once the frame is out.
pub type Sends = Arc<dyn Fn(u8, u8, Bytes) + Send + Sync>;

/// What shows a picture to the people of a room.
pub type Shows = Arc<dyn Fn(&RawPicture<'_>) -> selkies_client_core::Result<()> + Send + Sync>;

/// How a camera is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aim {
    /// What the camera is asked for. Its own JPEG is sent as it is where that is wished for.
    pub wish: Wish,
    /// In bits a second, for the encoder.
    pub bitrate: u32,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// The next frame is to be a key frame.
    keyframe: AtomicBool,
    /// The connection is another one than that of the frames before.
    renewed: AtomicBool,
    /// The connection is there to send on.
    connected: AtomicBool,
    /// The connection carries JPEG.
    takes_jpeg: AtomicBool,
    /// The [`Aim`] as it is now.
    jpeg: AtomicBool,
    bitrate: AtomicU32,
    /// Who has the camera: the session, and a room.
    sends: Mutex<Option<Sends>>,
    shows: Mutex<Option<Shows>>,
    /// The name of the camera, until it was told.
    opened: Mutex<Option<String>>,
    failure: Mutex<Option<CameraError>>,
}

/// A camera that is being sent.
pub struct Uplink {
    shared: Arc<Shared>,
    /// The camera was opened for its JPEG, where it has one.
    for_jpeg: bool,
    thread: Option<JoinHandle<()>>,
}

impl Uplink {
    /// Opens the first of `cameras` that is free, once `before` has let go of it. Its pictures go
    /// where [`Self::send_by`] and [`Self::show_by`] have them go.
    pub fn start(cameras: Arc<dyn Cameras>, aim: Aim, before: Option<JoinHandle<()>>) -> Self {
        let shared = Arc::new(Shared {
            jpeg: AtomicBool::new(aim.wish.jpeg),
            bitrate: AtomicU32::new(aim.bitrate),
            ..Shared::default()
        });
        let on = Arc::clone(&shared);
        let work = move || {
            if let Some(before) = before {
                let _ = before.join();
            }
            if let Err(why) = send(&*cameras, aim.wish, &on) {
                log::warn!(target: "camera", "{why}");
                *on.failure.lock() = Some(why);
            }
        };
        let thread = std::thread::Builder::new().name("selkies-camera".to_owned());
        let thread = thread.spawn(work).map_err(|e| {
            *shared.failure.lock() = Some(CameraError::Failed(e.to_string()));
        });
        Self {
            shared,
            for_jpeg: aim.wish.jpeg,
            thread: thread.ok(),
        }
    }

    /// Sends the camera as `aim` has it from its next picture on; false where it has to be opened
    /// anew for that, to be asked for its JPEG. Another size is for its next opening, so that no
    /// server that changes it opens the camera over and over.
    #[must_use]
    pub fn follow(&self, aim: Aim) -> bool {
        self.shared.jpeg.store(aim.wish.jpeg, Ordering::Release);
        self.shared.bitrate.store(aim.bitrate, Ordering::Release);
        self.for_jpeg || !aim.wish.jpeg
    }

    /// Sends it to a session, or to none any more. One it was not sent to just before has seen none of
    /// its frames.
    pub fn send_by(&self, sends: Option<Sends>) {
        let begins = sends.is_some();
        let before = std::mem::replace(&mut *self.shared.sends.lock(), sends);
        if begins && before.is_none() {
            self.renewed();
        }
    }

    /// Shows it to a room, or to none any more.
    pub fn show_by(&self, shows: Option<Shows>) {
        *self.shared.shows.lock() = shows;
    }

    /// The name of the camera that was opened, once.
    pub fn take_opened(&self) -> Option<String> {
        self.shared.opened.lock().take()
    }

    /// Makes the next frame a key frame.
    pub fn ask_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Release);
    }

    /// Says that the connection is another one, whose far end has seen none of the frames before and
    /// which none of them holds up.
    pub fn renewed(&self) {
        self.shared.renewed.store(true, Ordering::Release);
    }

    /// Says whether there is a connection, and whether it carries JPEG.
    pub fn connected(&self, connected: bool, takes_jpeg: bool) {
        self.shared.takes_jpeg.store(takes_jpeg, Ordering::Release);
        self.shared.connected.store(connected, Ordering::Release);
    }

    /// Why the camera gives no more, once.
    pub fn take_failure(&self) -> Option<CameraError> {
        self.shared.failure.lock().take()
    }

    /// Stops, without waiting; what is returned ends once the camera is closed.
    pub fn stop(mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

impl Drop for Uplink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

/// A frame's bytes, with its place among those that wait.
struct Waiting {
    data: Vec<u8>,
    _place: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Waiting {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Lets pictures through at a rate: those of a camera at it pass whole however unevenly they come,
/// and of one that is faster the rest is left out.
struct Pace {
    rate: f32,
    credit: f32,
    at: Instant,
}

impl Pace {
    fn of(rate: f32) -> Self {
        Self {
            rate,
            credit: 1.0,
            at: Instant::now(),
        }
    }

    fn admits(&mut self, now: Instant) -> bool {
        let since = now.duration_since(self.at).as_secs_f32();
        self.at = now;
        self.credit = (self.credit + since * self.rate * 1.05).min(2.0);
        let admits = self.credit >= 1.0;
        if admits {
            self.credit -= 1.0;
        }
        admits
    }
}

/// Encodes for one connection, whose decoder is spoken to in one codec at a time.
#[derive(Default)]
struct Coder {
    encoder: Option<CameraEncoder>,
    last: Option<VideoCodec>,
}

impl Coder {
    fn code(
        &mut self,
        raw: &RawPicture<'_>,
        shared: &Shared,
    ) -> selkies_client_core::Result<Option<Coded>> {
        let passes =
            shared.jpeg.load(Ordering::Acquire) && shared.takes_jpeg.load(Ordering::Acquire);
        let coded = if let Some(passed) = passes.then(|| Coded::passed(raw)).flatten() {
            Some(passed)
        } else {
            let bitrate = shared.bitrate.load(Ordering::Acquire);
            let encoder = match &mut self.encoder {
                Some(encoder) => encoder,
                none => none.insert(CameraEncoder::new(bitrate, RATE)?),
            };
            encoder.set_bitrate(bitrate)?;
            let other = self.last.is_some_and(|last| last != VideoCodec::H264);
            let asked = shared.keyframe.swap(false, Ordering::AcqRel) || other;
            let coded = encoder.encode(raw, asked);
            let answered = matches!(&coded, Ok(Some(frame)) if frame.keyframe);
            if answered {
                log::debug!(target: "camera", "a key frame, asked for: {asked}");
            } else if asked {
                shared.keyframe.store(true, Ordering::Release);
            }
            coded?
        };
        self.last = coded.as_ref().map(|frame| frame.codec).or(self.last);
        Ok(coded)
    }
}

/// The pictures' way to the session.
struct ToSession {
    coder: Coder,
    pace: Pace,
    /// The frames that may still wait for the connection.
    room: Arc<Semaphore>,
}

impl ToSession {
    /// Sends a picture, where there is a session to take it; nothing where it is let go.
    fn take(
        &mut self,
        raw: &RawPicture<'_>,
        now: Instant,
        shared: &Shared,
    ) -> Option<selkies_client_core::Result<()>> {
        let sends = shared.sends.lock().clone()?;
        if !shared.connected.load(Ordering::Acquire) || !self.pace.admits(now) {
            return None;
        }
        if shared.renewed.swap(false, Ordering::AcqRel) {
            self.room = Arc::new(Semaphore::new(UNSENT));
            shared.keyframe.store(true, Ordering::Release);
        }
        let place = Arc::clone(&self.room).try_acquire_owned().ok()?;
        let coded = match self.coder.code(raw, shared) {
            Ok(coded) => coded?,
            Err(why) => return Some(Err(why)),
        };
        let (codec, flags) = coded.head();
        let waiting = Waiting {
            data: coded.data,
            _place: place,
        };
        sends(codec, flags, Bytes::from_owner(waiting));
        Some(Ok(()))
    }
}

fn send(cameras: &dyn Cameras, wish: Wish, shared: &Shared) -> Result<(), CameraError> {
    let stopped = || shared.stop.load(Ordering::Acquire);
    if stopped() {
        return Ok(());
    }
    let mut camera = cameras.open(None, wish)?;
    let mode = camera.mode();
    log::info!(
        target: "camera",
        "camera open, {}, {}x{} {:?} at {:.0} fps",
        camera.name(), mode.width, mode.height, mode.format, mode.rate
    );
    *shared.opened.lock() = Some(camera.name().to_owned());
    let mut session = ToSession {
        coder: Coder::default(),
        pace: Pace::of(RATE),
        room: Arc::new(Semaphore::new(UNSENT)),
    };
    let mut pace = Pace::of(ROOM_RATE);
    let (mut came, mut spoiled) = (Instant::now(), 0);
    while !stopped() {
        let Some(raw) = camera.next(LOOK)? else {
            if came.elapsed() > SILENT {
                return Err(CameraError::Failed("nothing comes from it".to_owned()));
            }
            continue;
        };
        came = Instant::now();
        let sent = session.take(&raw, came, shared);
        let shows = shared.shows.lock().clone();
        let shown = shows.filter(|_| pace.admits(came)).map(|shows| shows(&raw));
        for done in [sent, shown].into_iter().flatten() {
            let Err(e) = done else {
                spoiled = 0;
                continue;
            };
            spoiled += 1;
            log::debug!(target: "camera", "a picture is left out: {e}");
            if spoiled >= SPOILED {
                return Err(CameraError::Failed(e.to_string()));
            }
        }
    }
    drop(camera);
    log::info!(target: "camera", "camera closed");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use selkies_client_core::camera::{Matrix, RawFormat};

    use super::super::{Camera, CameraInfo, Mode};
    use super::*;

    /// A camera of a test: a grey that changes, or a JPEG that is none but by its first bytes.
    pub(crate) struct Painted {
        /// The cameras open now, and all that ever were.
        pub open: Arc<AtomicUsize>,
        pub opened: Arc<AtomicUsize>,
        pub refuses: Mutex<Option<CameraError>>,
        pub format: RawFormat,
    }

    impl Default for Painted {
        fn default() -> Self {
            Self {
                open: Arc::default(),
                opened: Arc::default(),
                refuses: Mutex::default(),
                format: RawFormat::I420,
            }
        }
    }

    struct Painting {
        data: Vec<u8>,
        format: RawFormat,
        open: Arc<AtomicUsize>,
    }

    impl Cameras for Painted {
        fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
            Ok(Vec::new())
        }

        fn open(&self, _id: Option<&str>, _wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
            if let Some(why) = self.refuses.lock().clone() {
                return Err(why);
            }
            assert_eq!(self.open.fetch_add(1, Ordering::SeqCst), 0, "one at a time");
            self.opened.fetch_add(1, Ordering::SeqCst);
            let mut data = vec![128; 64 * 64 * 3 / 2];
            if self.format == RawFormat::Mjpeg {
                data[..2].copy_from_slice(&[0xff, 0xd8]);
            }
            Ok(Box::new(Painting {
                data,
                format: self.format,
                open: Arc::clone(&self.open),
            }))
        }
    }

    impl Camera for Painting {
        fn name(&self) -> &str {
            "Painted"
        }

        fn mode(&self) -> Mode {
            Mode {
                format: self.format,
                width: 64,
                height: 64,
                rate: RATE,
            }
        }

        fn next(&mut self, _wait: Duration) -> Result<Option<RawPicture<'_>>, CameraError> {
            std::thread::sleep(Duration::from_millis(33));
            if self.format == RawFormat::I420 {
                let grey = self.data[0].wrapping_add(3).max(16);
                self.data[..64 * 64].fill(grey);
            }
            Ok(Some(RawPicture {
                format: self.format,
                width: 64,
                height: 64,
                stride: 64,
                matrix: Matrix::Bt601,
                full_range: false,
                data: &self.data,
            }))
        }
    }

    impl Drop for Painting {
        fn drop(&mut self) {
            self.open.fetch_sub(1, Ordering::SeqCst);
        }
    }

    const AIM: Aim = Aim {
        wish: Wish {
            width: 64,
            height: 64,
            jpeg: false,
        },
        bitrate: 1_000_000,
    };
    const JPEG: Aim = Aim {
        wish: Wish {
            jpeg: true,
            ..AIM.wish
        },
        ..AIM
    };
    const S: Duration = Duration::from_secs(1);

    type Frame = (u8, u8, Bytes);

    fn collected() -> (Sends, mpsc::Receiver<Frame>) {
        let (tx, frames) = mpsc::channel();
        let sends = move |codec, flags, data| drop(tx.send((codec, flags, data)));
        (Arc::new(sends), frames)
    }

    fn begin(
        cameras: Arc<dyn Cameras>,
        aim: Aim,
        sends: Sends,
        before: Option<JoinHandle<()>>,
    ) -> Uplink {
        let uplink = Uplink::start(cameras, aim, before);
        uplink.send_by(Some(sends));
        uplink
    }

    #[test]
    fn frames_follow_from_the_first_and_a_key_frame_comes_when_asked() {
        let (sends, frames) = collected();
        let uplink = begin(Arc::new(Painted::default()), AIM, sends, None);
        let early = frames.recv_timeout(S / 5);
        assert!(early.is_err(), "nothing is sent on no connection");
        uplink.connected(true, true);
        let head = || {
            let (codec, flags, data) = frames.recv_timeout(5 * S).expect("a frame");
            assert!(!data.is_empty());
            (codec, flags)
        };
        assert_eq!(head(), (1, 1), "a key frame of H.264 first");
        assert_eq!((head(), head()), ((1, 0), (1, 0)));
        uplink.ask_keyframe();
        // One may have been on its way.
        assert!((0..3).any(|_| head() == (1, 1)), "the key frame asked for");
    }

    #[test]
    fn no_picture_is_encoded_while_frames_wait() {
        let (sends, frames) = collected();
        let uplink = begin(Arc::new(Painted::default()), AIM, sends, None);
        uplink.connected(true, true);
        let mut waiting: Vec<Frame> = Vec::new();
        while let Ok(frame) = frames.recv_timeout(S / 2) {
            waiting.push(frame);
        }
        assert_eq!(waiting.len(), UNSENT);
        waiting.pop();
        assert!(
            frames.recv_timeout(5 * S).is_ok(),
            "one is out, one goes in"
        );
    }

    #[test]
    fn frames_a_lost_connection_holds_do_not_hold_up_the_next() {
        let (sends, frames) = collected();
        let uplink = begin(Arc::new(Painted::default()), AIM, sends, None);
        uplink.connected(true, true);
        let mut held: Vec<Frame> = Vec::new();
        while let Ok(frame) = frames.recv_timeout(S / 2) {
            held.push(frame);
        }
        assert_eq!(held.len(), UNSENT);
        uplink.renewed();
        let (codec, flags, _) = frames.recv_timeout(5 * S).expect("a frame");
        assert_eq!((codec, flags), (1, 1), "a key frame for the new one");
    }

    #[test]
    fn a_stopped_camera_is_closed_before_the_next_is_opened() {
        let cameras = Arc::new(Painted::default());
        let mut before = None;
        for _ in 0..3 {
            let (sends, frames) = collected();
            let uplink = begin(Arc::clone(&cameras) as _, AIM, sends, before);
            uplink.connected(true, true);
            frames.recv_timeout(5 * S).expect("a frame");
            before = uplink.stop();
        }
        before.expect("a thread").join().expect("ended");
        assert_eq!(cameras.open.load(Ordering::SeqCst), 0);
        assert_eq!(cameras.opened.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_jpeg_is_passed_only_where_it_is_wanted_and_carried() {
        let cameras = || {
            Arc::new(Painted {
                format: RawFormat::Mjpeg,
                ..Painted::default()
            })
        };
        let (sends, frames) = collected();
        let uplink = begin(cameras(), JPEG, sends, None);
        uplink.connected(true, true);
        let (codec, flags, data) = frames.recv_timeout(5 * S).expect("a frame");
        assert_eq!((codec, flags, &data[..2]), (0, 1, &[0xff, 0xd8][..]));
        // This one's JPEG is read where it has to be, and cannot be: the camera is given up.
        uplink.connected(true, false);
        let begun = Instant::now();
        let failure = loop {
            if let Some(failure) = uplink.take_failure() {
                break failure;
            }
            assert!(begun.elapsed() < 10 * S, "given up");
            std::thread::sleep(LOOK);
        };
        assert!(matches!(failure, CameraError::Failed(_)), "{failure}");
    }

    #[test]
    fn another_bitrate_or_codec_leaves_the_camera_open() {
        let cameras = Arc::new(Painted {
            format: RawFormat::Mjpeg,
            ..Painted::default()
        });
        let (sends, frames) = collected();
        let uplink = begin(Arc::clone(&cameras) as _, JPEG, sends, None);
        uplink.connected(true, true);
        let frame = || frames.recv_timeout(5 * S).expect("a frame");
        assert_eq!(frame().0, 0, "a JPEG");
        assert_eq!(uplink.take_opened().as_deref(), Some("Painted"));
        assert_eq!(uplink.take_opened(), None, "told once");
        let slower = Aim {
            bitrate: AIM.bitrate / 2,
            ..AIM
        };
        assert!(uplink.follow(slower) && uplink.follow(JPEG));
        let _ = frame();
        assert_eq!(cameras.opened.load(Ordering::SeqCst), 1);

        let (sends, _frames) = collected();
        let uplink = begin(Arc::new(Painted::default()), AIM, sends, None);
        assert!(uplink.follow(slower), "the encoder alone");
        assert!(!uplink.follow(JPEG), "it is asked for its JPEG as it opens");
        let mut larger = AIM;
        larger.wish.width = 128;
        assert!(uplink.follow(larger), "its size is that of its opening");
    }

    #[test]
    fn a_room_is_shown_half_the_pictures_beside_a_session_and_without_one() {
        let (sends, frames) = collected();
        let cameras = Arc::new(Painted::default());
        let uplink = begin(Arc::clone(&cameras) as _, AIM, sends, None);
        uplink.connected(true, true);
        let (tells, told) = mpsc::channel();
        let begun = Instant::now();
        uplink.show_by(Some(Arc::new(move |raw: &RawPicture<'_>| {
            let _ = tells.send(raw.width);
            Ok(())
        })));
        let mut shown = 0;
        let sent = (0..30).filter(|_| {
            let sent = frames.recv_timeout(5 * S).is_ok();
            shown += told.try_iter().count();
            sent
        });
        assert_eq!(sent.count(), 30);
        // A slow machine paints fewer a second, of which the room may have more than half.
        let most = (begun.elapsed().as_secs_f32() * ROOM_RATE * 1.05) as usize + 3;
        assert!(
            (12..=most).contains(&shown),
            "{shown} of at most {most} beside 30"
        );
        uplink.send_by(None);
        while frames.recv_timeout(S / 5).is_ok() {}
        while told.try_recv().is_ok() {}
        assert_eq!(told.recv_timeout(5 * S), Ok(64), "the session is over");
        uplink.show_by(None);
        assert!(uplink.take_failure().is_none());
        assert_eq!(cameras.opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_camera_that_is_faster_is_thinned_and_one_at_the_rate_is_not() {
        let passed = |every: u32, jitter: u32| {
            let start = Instant::now();
            let mut pace = Pace::of(RATE);
            pace.at = start;
            let at =
                |i: u32| start + Duration::from_micros(u64::from(every * i + jitter * (i % 2)));
            (1..=300).filter(|i| pace.admits(at(*i))).count()
        };
        assert_eq!(passed(33_333, 0), 300);
        assert!(passed(33_333, 15_000) >= 295, "uneven, but no faster");
        let of_60 = passed(16_667, 0);
        assert!((150..=165).contains(&of_60), "{of_60} of 300 at 60 fps");
    }
}
