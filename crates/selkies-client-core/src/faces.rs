/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The cameras of the people in a room: small pictures in VP8, each person's a stream of its own.
//!
//! The connection hands every picture to a [`Lens`], which never holds it up, and one thread decodes
//! them for all ([`Faces`]). Of each camera the newest picture is there for who draws
//! ([`Faces::take`]), however many came since the last one was taken. A camera nobody looks at is not
//! decoded, and begins again with its next key frame, as one does whose pictures come faster than they
//! are decoded.
//!
//! They are decoded on the processor where the system can, since a card takes few streams at once and
//! the session has one of them. Where nothing decodes the format, its key frames are shown, which are
//! the pictures of a WebP each: all of them from a client that sends nothing else, and one every four
//! seconds from a browser.
//!
//! The user's own camera is made into such pictures by [`OwnFace`].

mod own;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use image_webp::vp8::Vp8Decoder;
use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::decode::color::{Colors, PlaneLayout, Planes};
use crate::decode::{AutoVideoDecoder, Tier, VideoDecoder as _, hardware, read_key_frame};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

pub use own::OwnFace;

/// The pictures of a camera that wait at most: a quarter of a second of them.
const WAIT: usize = 8;
/// The cameras that are decoded at once at most.
const MOST: usize = 64;
/// The largest picture in pixels. Rooms have 240x180, and what a stranger sends may be any size.
const LARGEST: u32 = 640 * 480;
/// How long a decoder stays after the last picture of a camera that is still looked at.
const IDLE: Duration = Duration::from_secs(20);

/// Somebody's picture, as straight RGBA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Face {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    waits: Mutex<Waits>,
    more: Condvar,
    shown: Mutex<BTreeMap<u64, Face>>,
}

#[derive(Default)]
struct Waits {
    /// Whose cameras are looked at.
    seen: BTreeSet<u64>,
    cameras: BTreeMap<u64, Camera>,
    is_over: bool,
}

/// What came of a camera and is not decoded yet.
#[derive(Default)]
struct Camera {
    pictures: VecDeque<(bool, Bytes)>,
    /// Whether what follows predicts from what was let go, up to the next key frame.
    is_broken: bool,
}

/// Where the connection puts the pictures. A copy is the same place.
#[derive(Clone)]
pub struct Lens(Arc<Shared>);

impl Lens {
    /// Takes a picture of `who`'s, `key` where it stands alone.
    pub fn put(&self, who: u64, key: bool, picture: &[u8]) {
        let mut waits = self.0.waits.lock();
        if !waits.seen.contains(&who) {
            return;
        }
        if waits.cameras.len() >= MOST && !waits.cameras.contains_key(&who) {
            return;
        }
        let camera = waits.cameras.entry(who).or_insert_with(|| Camera {
            is_broken: true,
            ..Camera::default()
        });
        if key {
            camera.pictures.clear();
            camera.is_broken = false;
        } else if camera.pictures.len() >= WAIT {
            camera.pictures.clear();
            camera.is_broken = true;
        }
        if !camera.is_broken {
            camera
                .pictures
                .push_back((key, Bytes::copy_from_slice(picture)));
            drop(waits);
            self.0.more.notify_one();
        }
    }
}

/// The decoders of a room's cameras, which end with this.
pub struct Faces(Arc<Shared>);

impl std::fmt::Debug for Faces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Faces").finish_non_exhaustive()
    }
}

impl Faces {
    /// Begins without a camera. `tells` is called when a picture is there to be taken, once until it
    /// was.
    #[must_use]
    pub fn open(tells: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::<Shared>::default();
        let at_work = Arc::clone(&shared);
        let thread = std::thread::Builder::new().name("room-cameras".to_owned());
        if let Err(err) = thread.spawn(move || work(&at_work, &tells)) {
            log::warn!(target: "room", "the cameras are not shown: {err}");
        }
        Self(shared)
    }

    /// Where the connection puts what comes.
    #[must_use]
    pub fn lens(&self) -> Lens {
        Lens(Arc::clone(&self.0))
    }

    /// Looks at the cameras of `who` from now on and at no others.
    pub fn watch(&self, who: BTreeSet<u64>) {
        let mut waits = self.0.waits.lock();
        if waits.seen != who {
            waits.cameras.retain(|person, _| who.contains(person));
            waits.seen = who;
            drop(waits);
            // For the decoders of those that are gone.
            self.0.more.notify_one();
        }
    }

    /// The pictures that came since this was asked last.
    #[must_use]
    pub fn take(&self) -> BTreeMap<u64, Face> {
        std::mem::take(&mut self.0.shown.lock())
    }
}

impl Drop for Faces {
    fn drop(&mut self) {
        self.0.waits.lock().is_over = true;
        self.0.more.notify_one();
    }
}

/// Decodes until the room is left.
fn work(shared: &Shared, tells: &dyn Fn()) {
    work_with(shared, tells, &|_| {});
}

/// The same, which says how many decoders there are whenever it waits for a picture.
fn work_with(shared: &Shared, tells: &dyn Fn(), holds: &dyn Fn(usize)) {
    let mut eyes: BTreeMap<u64, Eye> = BTreeMap::new();
    let mut last = 0;
    loop {
        let mut waits = shared.waits.lock();
        let (who, pictures) = loop {
            if waits.is_over {
                return;
            }
            // A camera that comes back begins with a key frame, which needs no decoder from before. One
            // takes its time to end, which the connection does not wait for.
            let gone: Vec<u64> = eyes.keys().copied().collect();
            let gone = gone.iter().filter(|who| !waits.cameras.contains_key(who));
            let gone: Vec<Eye> = gone.filter_map(|who| eyes.remove(who)).collect();
            if !gone.is_empty() {
                MutexGuard::unlocked(&mut waits, || drop(gone));
                continue;
            }
            // Each in its turn.
            let busy = waits.cameras.iter_mut();
            let busy = busy.filter(|(_, camera)| !camera.pictures.is_empty());
            if let Some((who, camera)) = busy.min_by_key(|(who, _)| (**who <= last, **who)) {
                break (*who, std::mem::take(&mut camera.pictures));
            }
            holds(eyes.len());
            if eyes.is_empty() {
                shared.more.wait(&mut waits);
            } else if shared.more.wait_for(&mut waits, IDLE).timed_out() {
                eyes.retain(|_, eye| eye.used.elapsed() < IDLE);
            }
        };
        drop(waits);
        last = who;
        let eye = eyes.entry(who).or_insert_with(Eye::new);
        let mut newest = None;
        for (key, picture) in pictures {
            match eye.see(key, picture) {
                Ok(face) => newest = face.or(newest),
                Err(err) => {
                    log::debug!(target: "room", "a camera's picture is not shown: {err}");
                    if let Some(camera) = shared.waits.lock().cameras.get_mut(&who) {
                        camera.pictures.clear();
                        camera.is_broken = true;
                    }
                    break;
                }
            }
        }
        if let Some(face) = newest {
            let mut shown = shared.shown.lock();
            let is_first = shown.is_empty();
            shown.insert(who, face);
            drop(shown);
            if is_first {
                tells();
            }
        }
    }
}

/// The decoder of one camera.
struct Eye {
    decoder: AutoVideoDecoder,
    /// Whether nothing here decodes the format.
    is_still: bool,
    frame_id: u16,
    used: Instant,
}

impl Eye {
    fn new() -> Self {
        let cards = hardware::ways().iter().map(|way| Tier::Hardware(*way));
        let ladder = [Tier::Ffmpeg, Tier::System].into_iter().chain(cards);
        Self {
            decoder: AutoVideoDecoder::on(ladder.collect()),
            is_still: false,
            frame_id: 0,
            used: Instant::now(),
        }
    }

    fn see(&mut self, key: bool, picture: Bytes) -> Result<Option<Face>> {
        self.used = Instant::now();
        // What the picture says of itself counts, as it does for a decoder, and not what its sender does:
        // it is a key frame where its first bit is not set.
        let key = key || picture.first().is_some_and(|first| first & 1 == 0);
        if key {
            let head = read_key_frame(VideoCodec::Vp8, &picture);
            let head = head.ok_or_else(|| ClientCoreError::Codec("no key frame".to_owned()))?;
            if head.width * head.height > LARGEST {
                let why = format!("{}x{} is too large", head.width, head.height);
                return Err(ClientCoreError::Codec(why));
            }
        }
        if self.is_still {
            return if key {
                still(&picture).map(Some)
            } else {
                Ok(None)
            };
        }
        self.frame_id = self.frame_id.wrapping_add(1);
        let frame = EncodedVideoFrame {
            codec: VideoCodec::Vp8,
            is_keyframe: key,
            is_anchor: false,
            frame_id: self.frame_id,
            stripe_y: 0,
            width: 0,
            height: 0,
            reference_frame_id: self.frame_id,
            payload: picture,
            chop: None,
        };
        match self.decoder.decode_video(&frame) {
            Ok(decoded) => Ok(decoded.map(|decoded| Face {
                width: decoded.width,
                height: decoded.height,
                pixels: decoded.pixels().to_vec(),
            })),
            Err(ClientCoreError::Undecodable(format)) => {
                log::info!(target: "room", "{format} has no decoder here: cameras show key frames");
                self.is_still = true;
                self.see(key, frame.payload)
            }
            Err(err) => Err(err),
        }
    }
}

/// A key frame by itself.
fn still(picture: &[u8]) -> Result<Face> {
    let frame = Vp8Decoder::decode_frame(picture);
    let frame = frame.map_err(|err| ClientCoreError::Codec(err.to_string()))?;
    // Rows are of whole blocks.
    let row = usize::from(frame.width).next_multiple_of(16);
    let (width, height) = (u32::from(frame.width), u32::from(frame.height));
    let planes = Planes {
        width,
        height,
        layout: PlaneLayout::default(),
        planes: [
            (&frame.ybuf, row),
            (&frame.ubuf, row / 2),
            (&frame.vbuf, row / 2),
        ],
    };
    let colors = Colors {
        full_range: false,
        bt601: true,
    };
    Ok(Face {
        width,
        height,
        pixels: planes.to_rgba8(colors)?,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::*;

    /// A key frame of 64x64 as libvpx writes it, and the same flat picture.
    const KEY: &[u8] = include_bytes!("decode/samples/vp8.bin");

    #[test]
    fn a_key_frame_is_shown_where_nothing_decodes_the_format() {
        let mut eye = Eye::new();
        eye.decoder = AutoVideoDecoder::on(Vec::new());
        let key = Bytes::from_static(KEY);
        let alone = eye.see(true, key).expect("shown").expect("a picture");
        assert!(eye.is_still);
        assert_eq!(alone.pixels.len() as u32, alone.width * alone.height * 4);
        assert!(
            alone
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255)
        );
        let mut later = KEY.to_vec();
        later[0] |= 1;
        assert_eq!(eye.see(false, later.into()).expect("left out"), None);
        // Whatever decodes the format here shows the same.
        if let Ok(Some(face)) = Eye::new().see(true, Bytes::from_static(KEY)) {
            let far = face.pixels.iter().zip(&alone.pixels);
            let most = far.map(|(a, b)| a.abs_diff(*b)).max();
            assert!(most <= Some(6), "{most:?}");
        }
    }

    #[test]
    fn what_a_stranger_sends_is_read_as_far_as_it_is_a_small_picture() {
        let mut large = KEY.to_vec();
        // The sides are two words behind the tag and the start code.
        large[6..10].copy_from_slice(&[0x00, 0x10, 0x00, 0x10]);
        for bytes in [&large[..], &KEY[..9], &KEY[..40], b"", b"no picture at all"] {
            let mut eye = Eye::new();
            let _ = eye.see(true, Bytes::copy_from_slice(bytes));
            eye.is_still = true;
            let shown = eye.see(true, Bytes::copy_from_slice(bytes));
            assert!(shown.is_err() || bytes.len() == 40, "{} bytes", bytes.len());
        }
    }

    #[test]
    fn a_large_picture_is_refused_whatever_its_sender_calls_it() {
        let mut large = KEY.to_vec();
        large[6..10].copy_from_slice(&[0x00, 0x10, 0x00, 0x10]);
        let mut eye = Eye::new();
        let _ = eye.see(true, Bytes::from_static(KEY)).expect("a small one");
        let refused = eye.see(false, Bytes::from(large));
        let why = refused.expect_err("4096x4096").to_string();
        assert!(why.contains("too large"), "{why}");
    }

    #[test]
    fn the_decoder_of_a_camera_that_is_gone_goes_while_others_stay() {
        let shared = Arc::<Shared>::default();
        let (at_work, counted) = (Arc::clone(&shared), Arc::new(AtomicUsize::new(0)));
        let count = Arc::clone(&counted);
        let thread = std::thread::spawn(move || {
            work_with(&at_work, &|| {}, &|eyes| {
                count.store(eyes, Ordering::SeqCst)
            });
        });
        let faces = Faces(shared);
        let lens = faces.lens();
        let until = |what: &str, is: &dyn Fn() -> bool| {
            let begun = Instant::now();
            while !is() {
                assert!(begun.elapsed() < Duration::from_secs(20), "never: {what}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        for guest in 2..12 {
            faces.watch(BTreeSet::from([1, guest]));
            lens.put(1, true, KEY);
            lens.put(guest, true, KEY);
            let mut seen = BTreeSet::new();
            let begun = Instant::now();
            while seen.len() < 2 {
                seen.extend(faces.take().into_keys());
                assert!(begun.elapsed() < Duration::from_secs(20), "{seen:?}");
            }
        }
        faces.watch(BTreeSet::from([1]));
        until("one decoder is left", &|| {
            counted.load(Ordering::SeqCst) == 1
        });
        faces.watch(BTreeSet::new());
        until("and then none", &|| counted.load(Ordering::SeqCst) == 0);
        drop(faces);
        thread.join().expect("it ends with the room");
    }

    #[test]
    fn a_camera_is_shown_from_a_key_frame_on_and_while_somebody_looks() {
        let (tells, told) = mpsc::channel();
        let faces = Faces::open(move || {
            let _ = tells.send(());
        });
        let lens = faces.lens();
        let wait = Duration::from_secs(10);
        lens.put(1, true, KEY);
        faces.watch(BTreeSet::from([1, 2]));
        lens.put(1, false, KEY);
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        lens.put(2, true, KEY);
        told.recv_timeout(wait).expect("a picture");
        let shown = faces.take();
        assert_eq!(shown.keys().collect::<Vec<_>>(), [&2]);
        assert!(faces.take().is_empty(), "it was taken");
        faces.watch(BTreeSet::from([1]));
        lens.put(2, true, KEY);
        lens.put(1, true, KEY);
        told.recv_timeout(wait).expect("another");
        assert_eq!(faces.take().keys().collect::<Vec<_>>(), [&1]);
    }

    #[test]
    fn a_camera_that_comes_faster_than_it_is_decoded_begins_anew() {
        let shared = Arc::<Shared>::default();
        let lens = Lens(Arc::clone(&shared));
        shared.waits.lock().seen = BTreeSet::from([1]);
        let waiting = || shared.waits.lock().cameras[&1].pictures.len();
        lens.put(1, true, KEY);
        for _ in 1..WAIT {
            lens.put(1, false, KEY);
        }
        assert_eq!(waiting(), WAIT);
        lens.put(1, false, KEY);
        lens.put(1, false, KEY);
        assert_eq!(waiting(), 0, "none of them can be shown any more");
        lens.put(1, true, KEY);
        lens.put(1, false, KEY);
        lens.put(1, true, KEY);
        assert_eq!(waiting(), 1, "what stands alone needs none before it");
    }
}
