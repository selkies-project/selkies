/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A display's picture: its frames decoded one by one on a thread of their own.
//!
//! The connection hands every frame to a [`Pictures`], which never holds it up. Few frames wait for
//! the decoder, as one that waits is late: one that falls behind lets some go ([`gate`]), and asks
//! for fewer where it stays behind ([`pace`]). What the server has to know of it comes back as
//! [`Told`].

mod gate;
mod pace;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tokio::sync::mpsc;

use crate::chop::ChopMask;
use crate::decode::{AutoVideoDecoder, DecodedFrame, StreamFormat, VideoDecoder as _};
use crate::input::encoder;
use crate::types::{ClientCoreError, EncodedJpegStripe, EncodedVideoFrame};

use gate::{Decision, Gate};
use pace::Pace;

/// The stripes that may: a JPEG comes in many.
const WAITING_STRIPES: usize = 64;
/// The reports that may wait for the connection.
const REPORTS: usize = 64;
/// How long the server has for a key frame before it is asked again.
const KEY_FRAME_AGAIN: Duration = Duration::from_secs(1);

/// What the server or the user has to know of the decoding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Told {
    /// A frame was decoded, in so many milliseconds.
    Decoded { frame_id: u16, decode_ms: f32 },
    /// Nothing is shown until a key frame comes.
    KeyFrame,
    /// A frame was let go, which the encoder may go on past.
    Lost(u16),
    /// The frames a second the decoder keeps up with, if it does not with any.
    Pace(Option<u32>),
    /// The stream is in a format no decoder here shows.
    Undecodable(StreamFormat),
}

impl Told {
    /// What is said to the server of it, where it is one word whoever says it.
    #[must_use]
    pub fn verb(&self) -> Option<String> {
        match self {
            Self::KeyFrame => Some(encoder::request_keyframe()),
            Self::Lost(id) => Some(format!("LOST_FRAME {id}")),
            Self::Pace(pace) => Some(format!("DECODE_PACE {}", pace.unwrap_or(0))),
            Self::Decoded { .. } | Self::Undecodable(_) => None,
        }
    }
}

#[derive(Debug)]
enum Job {
    Frame(EncodedVideoFrame),
    Stripe(EncodedJpegStripe),
}

/// The decoder of one display. Its thread ends as it is dropped.
#[derive(Debug)]
pub struct Pictures(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    work: Condvar,
    tell: mpsc::Sender<Told>,
}

#[derive(Debug, Default)]
struct Queue {
    waiting: VecDeque<Job>,
    gate: Gate,
    pace: Pace,
    /// When the second began the pace counts.
    second: Option<Instant>,
    stopped: bool,
    /// When a key frame was last asked for.
    asked: Option<Instant>,
    /// The mask of a frame or a stripe that was let go. The server sends each once, so the next
    /// one that is decoded brings it.
    mask: Option<Arc<ChopMask>>,
}

impl Queue {
    /// Notes the newest mask that is let go.
    fn keep_mask(&mut self, mask: Option<&Arc<ChopMask>>) {
        if let Some(mask) = mask {
            self.mask = Some(Arc::clone(mask));
        }
    }

    /// Gives a frame or a stripe that is to be decoded the mask it lacks.
    fn give_mask(&mut self, mask: &mut Option<Arc<ChopMask>>) {
        let kept = self.mask.take();
        *mask = mask.take().or(kept);
    }

    /// Lets the frames that wait go. A mask that is kept already is newer than theirs, since one
    /// that came to wait after it would have taken it.
    fn flush(&mut self) {
        let kept = self.mask.take();
        for job in std::mem::take(&mut self.waiting) {
            match job {
                Job::Frame(frame) => self.keep_mask(frame.chop.as_ref()),
                stripe @ Job::Stripe(_) => self.waiting.push_back(stripe),
            }
        }
        self.keep_mask(kept.as_ref());
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.0.queue.lock().stopped = true;
        self.0.work.notify_one();
    }
}

impl Pictures {
    /// Starts the decoder. Each picture goes to `show`, on the decoder's thread.
    #[must_use]
    pub fn begin(
        show: impl FnMut(DecodedFrame) + Send + 'static,
    ) -> (Pictures, mpsc::Receiver<Told>) {
        let (pictures, told) = Self::idle();
        let shared = Arc::clone(&pictures.0);
        let started = std::thread::Builder::new()
            .name("selkies-video-decode".to_owned())
            .spawn(move || shared.decode(show));
        if let Err(err) = started {
            log::error!(target: "decode", "no thread decodes the picture: {err}");
        }
        (pictures, told)
    }

    fn idle() -> (Pictures, mpsc::Receiver<Told>) {
        let (tell, told) = mpsc::channel(REPORTS);
        let shared = Shared {
            queue: Mutex::new(Queue::default()),
            work: Condvar::new(),
            tell,
        };
        (Pictures(Arc::new(shared)), told)
    }

    /// Takes a frame, or lets it go where the decoder is behind.
    pub fn frame(&self, mut frame: EncodedVideoFrame) {
        let mut queue = self.0.queue.lock();
        let now = Instant::now();
        self.0.count(&mut queue, now);
        let is_frame = |job: &&Job| matches!(job, Job::Frame(_));
        let waiting = queue.waiting.iter().filter(is_frame).count();
        let (id, reference) = (frame.frame_id, frame.reference_frame_id);
        let decision = queue
            .gate
            .decide(frame.is_keyframe, id, reference, waiting, now);
        let let_go = decision != Decision::Decode;
        // Frames before the first key frame say nothing of the decoder.
        if frame.is_keyframe || waiting > 0 || decision != Decision::KeyFrame {
            queue.pace.decided(waiting, let_go);
        }
        match decision {
            Decision::Decode => {}
            Decision::Flush => queue.flush(),
            Decision::Lost => {
                log::debug!(target: "decode", "the decoder is behind; frame {id} is let go");
                queue.keep_mask(frame.chop.as_ref());
                let _ = self.0.tell.try_send(Told::Lost(id));
                return;
            }
            Decision::KeyFrame => {
                queue.keep_mask(frame.chop.as_ref());
                self.0.ask(&mut queue);
                return;
            }
        }
        queue.give_mask(&mut frame.chop);
        queue.waiting.push_back(Job::Frame(frame));
        self.0.work.notify_one();
    }

    /// Tells the pace again, to a connection that was made anew.
    pub fn tell_again(&self) {
        let asked = self.0.queue.lock().pace.asked();
        if asked.is_some() {
            let _ = self.0.tell.try_send(Told::Pace(asked));
        }
    }

    /// Takes a stripe of a JPEG, or leaves it out where too many wait.
    pub fn stripe(&self, mut stripe: EncodedJpegStripe) {
        let mut queue = self.0.queue.lock();
        if queue.waiting.len() >= WAITING_STRIPES {
            log::debug!(target: "decode", "the decoder is behind; a stripe is left out");
            queue.keep_mask(stripe.chop.as_ref());
            return;
        }
        queue.give_mask(&mut stripe.chop);
        queue.waiting.push_back(Job::Stripe(stripe));
        self.0.work.notify_one();
    }
}

impl Shared {
    /// Asks the server for a key frame, unless it was asked just now.
    fn ask(&self, queue: &mut Queue) {
        let again = |asked: Instant| asked.elapsed() >= KEY_FRAME_AGAIN;
        if queue.asked.is_none_or(again) {
            queue.asked = Some(Instant::now());
            let _ = self.tell.try_send(Told::KeyFrame);
        }
    }

    /// Ends the pace's second where it is over.
    fn count(&self, queue: &mut Queue, now: Instant) {
        let begun = *queue.second.get_or_insert(now);
        if now.duration_since(begun) < Duration::from_secs(1) {
            return;
        }
        queue.second = Some(now);
        if queue.pace.second() {
            let asked = queue.pace.asked();
            log::info!(target: "decode", "the decoder keeps up with {asked:?} frames a second");
            let _ = self.tell.try_send(Told::Pace(asked));
        }
    }

    /// What is decoded next, `None` once the display is gone.
    fn next(&self) -> Option<Job> {
        let mut queue = self.queue.lock();
        loop {
            if queue.stopped {
                return None;
            }
            if let Some(job) = queue.waiting.pop_front() {
                return Some(job);
            }
            self.work.wait(&mut queue);
        }
    }

    /// Decodes until the display is gone.
    fn decode(&self, mut show: impl FnMut(DecodedFrame)) {
        let mut decoder = AutoVideoDecoder::new();
        // The format last told as one nothing shows, and when: it is told again while it comes.
        let mut said: Option<(StreamFormat, Instant)> = None;
        let mut active_chop: Option<Arc<ChopMask>> = None;
        let mut chop_by_frame: HashMap<u16, Arc<ChopMask>> = HashMap::new();
        while let Some(job) = self.next() {
            let begun = Instant::now();
            let (frame_id, decoded) = match job {
                Job::Frame(frame) => {
                    if let Some(chop) = frame.chop.as_ref() {
                        active_chop = Some(Arc::clone(chop));
                    }
                    if let Some(chop) = active_chop.as_ref() {
                        if chop_by_frame.len() >= 32 {
                            chop_by_frame.clear();
                        }
                        chop_by_frame.insert(frame.frame_id, Arc::clone(chop));
                    }
                    (frame.frame_id, decoder.decode_video(&frame))
                }
                Job::Stripe(stripe) => {
                    if let Some(chop) = stripe.chop.as_ref() {
                        active_chop = Some(Arc::clone(chop));
                    }
                    if let Some(chop) = active_chop.as_ref() {
                        if chop_by_frame.len() >= 32 {
                            chop_by_frame.clear();
                        }
                        chop_by_frame.insert(stripe.frame_id, Arc::clone(chop));
                    }
                    let drawn = decoder.draw_jpeg_stripe(&stripe);
                    // The stripes that came with it are shown with it.
                    let picture = drawn.and_then(|()| {
                        let more =
                            matches!(self.queue.lock().waiting.front(), Some(Job::Stripe(_)));
                        (!more).then(|| decoder.jpeg_picture()).transpose()
                    });
                    (stripe.frame_id, picture)
                }
            };
            match decoded {
                Ok(Some(mut picture)) => {
                    let decode_ms = begun.elapsed().as_secs_f32() * 1000.0;
                    said = None;
                    picture.chop = chop_by_frame
                        .remove(&picture.frame_id)
                        .or_else(|| active_chop.clone());
                    self.queue.lock().pace.decoded();
                    show(picture);
                    let _ = self.tell.try_send(Told::Decoded {
                        frame_id,
                        decode_ms,
                    });
                }
                Ok(None) => {}
                Err(ClientCoreError::Undecodable(format)) => {
                    let again = said.is_none_or(|(before, at)| {
                        before != format || at.elapsed() >= KEY_FRAME_AGAIN
                    });
                    if again && self.tell.try_send(Told::Undecodable(format)).is_ok() {
                        said = Some((format, Instant::now()));
                    }
                }
                Err(err) => {
                    log::debug!(target: "decode", "a frame is not shown: {err}");
                    let mut queue = self.queue.lock();
                    queue.gate.invalidated();
                    self.ask(&mut queue);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::decode::ability::sample;
    use crate::types::VideoCodec;

    fn frame(frame_id: u16, is_keyframe: bool, format: StreamFormat) -> EncodedVideoFrame {
        EncodedVideoFrame {
            codec: format.codec,
            is_keyframe,
            is_anchor: false,
            frame_id,
            stripe_y: 0,
            width: 0,
            height: 0,
            reference_frame_id: 0,
            payload: Bytes::from_static(sample(format).expect("a sample")),
            chop: None,
        }
    }

    fn waiting(pictures: &Pictures) -> Vec<u16> {
        let queue = pictures.0.queue.lock();
        let ids = queue.waiting.iter().map(|job| match job {
            Job::Frame(frame) => frame.frame_id,
            Job::Stripe(stripe) => stripe.frame_id,
        });
        ids.collect()
    }

    /// The masks of what waits to be decoded, by their widths.
    fn masks(pictures: &Pictures) -> Vec<Option<u16>> {
        let queue = pictures.0.queue.lock();
        let masks = queue.waiting.iter().map(|job| match job {
            Job::Frame(frame) => frame.chop.as_ref(),
            Job::Stripe(stripe) => stripe.chop.as_ref(),
        });
        masks.map(|mask| mask.map(|mask| mask.width())).collect()
    }

    /// The server sends a mask once, with the first frame it changed in.
    #[test]
    fn a_frame_that_is_let_go_leaves_its_mask_to_the_next() {
        let plain = StreamFormat::plain(VideoCodec::H264);
        let with = |id: u16, key: bool, width: Option<u16>| EncodedVideoFrame {
            reference_frame_id: id.wrapping_sub(1),
            chop: width.map(|width| Arc::new(ChopMask::full(width, 9))),
            ..frame(id, key, plain)
        };
        let (pictures, _told) = Pictures::idle();
        pictures.frame(with(1, false, Some(1)));
        assert!(masks(&pictures).is_empty(), "there is no key frame");
        pictures.frame(with(2, true, None));
        assert_eq!(masks(&pictures), [Some(1)]);
        // The decoder falls behind until frames are let go; only one of those has a mask.
        let mut id = 3;
        while waiting(&pictures).last() == Some(&(id - 1)) {
            pictures.frame(with(id, false, None));
            id += 1;
        }
        pictures.frame(with(id, false, Some(7)));
        let stuck = masks(&pictures);
        assert!(stuck[1..].iter().all(Option::is_none), "{stuck:?}");
        // A key frame flushes what waits, and takes the newest mask over.
        pictures.frame(with(id + 1, true, None));
        assert_eq!(masks(&pictures), [Some(7)]);
        pictures.frame(with(id + 2, true, Some(8)));
        assert_eq!(masks(&pictures).last(), Some(&Some(8)));
        assert!(pictures.0.queue.lock().mask.is_none());
    }

    #[test]
    fn a_stripe_that_is_left_out_leaves_its_mask_to_the_next() {
        let stripe = |id: u16, width: Option<u16>| EncodedJpegStripe {
            frame_id: id,
            stripe_y: 0,
            payload: Bytes::new(),
            chop: width.map(|width| Arc::new(ChopMask::full(width, 9))),
        };
        let (pictures, _told) = Pictures::idle();
        for id in 0..WAITING_STRIPES {
            pictures.stripe(stripe(u16::try_from(id).unwrap(), None));
        }
        pictures.stripe(stripe(900, Some(3)));
        pictures.stripe(stripe(901, None));
        assert!(masks(&pictures).iter().all(Option::is_none));
        pictures.0.queue.lock().waiting.pop_front();
        pictures.stripe(stripe(902, None));
        assert_eq!(masks(&pictures).last(), Some(&Some(3)));
    }

    #[test]
    fn a_decoder_behind_lets_frames_go_and_says_which() {
        let plain = StreamFormat::plain(VideoCodec::H264);
        let (pictures, mut told) = Pictures::idle();
        pictures.frame(frame(1, false, plain));
        assert_eq!(told.try_recv(), Ok(Told::KeyFrame), "there is no key frame");
        let after = |id: u16, reference_frame_id| EncodedVideoFrame {
            reference_frame_id,
            ..frame(id, false, plain)
        };
        pictures.frame(frame(2, true, plain));
        for id in 3..12 {
            pictures.frame(after(id, id - 1));
        }
        assert_eq!(waiting(&pictures), (2..12).collect::<Vec<_>>(), "a burst");
        std::thread::sleep(Duration::from_millis(300));
        pictures.frame(after(12, 11));
        assert_eq!(told.try_recv(), Ok(Told::Lost(12)));
        assert!(!waiting(&pictures).contains(&12));
        pictures.frame(frame(13, true, plain));
        assert_eq!(waiting(&pictures), [13], "a key frame takes their place");
    }

    #[test]
    fn what_the_server_is_told_is_in_its_words() {
        assert_eq!(Told::Lost(7).verb().as_deref(), Some("LOST_FRAME 7"));
        assert_eq!(
            Told::Pace(Some(37)).verb().as_deref(),
            Some("DECODE_PACE 37")
        );
        assert_eq!(Told::Pace(None).verb().as_deref(), Some("DECODE_PACE 0"));
    }

    #[test]
    fn a_picture_is_shown_and_told() {
        let (shown, pictures_shown) = std::sync::mpsc::channel();
        let (pictures, mut told) = Pictures::begin(move |picture| {
            let _ = shown.send(picture.frame_id);
        });
        pictures.frame(frame(7, true, StreamFormat::plain(VideoCodec::H264)));
        let id = pictures_shown.recv_timeout(Duration::from_secs(10));
        assert_eq!(id, Ok(7));
        let said = told.blocking_recv();
        assert!(
            matches!(said, Some(Told::Decoded { frame_id: 7, .. })),
            "{said:?}"
        );
        drop(pictures);
        assert!(told.blocking_recv().is_none(), "its thread ends");
    }
}
