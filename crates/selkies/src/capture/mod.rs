/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pixelflux glue both transports share: one `DisplayCapture` per display, holding a
//! `pixelflux::ScreenCapture` whose frames arrive on pixelflux's deliver thread through a
//! `FrameSink` and fan out over a tokio broadcast channel to every relay that subscribed,
//! each stripe's bytes shared with the encoder's buffer and never copied.
//!
//! The exact pixels of a still screen (`pixelflux::still`) ride the same channel, as batches of
//! their own ahead of the frame whose stamp they carry, so a page is told a part of its picture
//! went stale no later than it is sent the frame that changed it.
//!
//! The channel never blocks the deliver thread: a subscriber that falls behind loses the
//! oldest frames from its own view of the channel and learns it did (`Lagged`), which is
//! what a per-client relay uses to resynchronize, so one slow client can never back
//! pressure the shared pipeline. The capture's live controls (bitrate, link rate, frame
//! rate, tunables, reference reports) pass straight through to pixelflux, and what the
//! capture runs on is read from pixelflux's report (`stream_info`) rather than inferred.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use log::debug;
use pixelflux::sink::{Frame, FrameSink, StillUpdate};
use pixelflux::{CaptureSettings, Error, LiveTunables, ScreenCapture, StreamInfo, StreamStats};
use tokio::sync::broadcast;

use crate::core::DisplayId;

/// Every stripe of one encoded frame, in capture order, as pixelflux delivered it, or the still
/// screen's updates handed over ahead of one, in a batch with no frames.
pub struct FrameBatch {
    pub frames: Vec<Frame>,
    pub still: Vec<StillUpdate>,
}

impl FrameBatch {
    /// The frame id every stripe of the batch carries.
    pub fn frame_id(&self) -> Option<i32> {
        self.frames.first().map(|f| f.frame_id)
    }

    /// The total encoded bytes of the batch.
    pub fn len(&self) -> usize {
        self.frames.iter().map(|f| f.data.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// The encoder's buffer behind a stripe, as the owner a `Bytes` borrows from.
#[expect(
    clippy::rc_buffer,
    reason = "the encoder's buffer as it hands it over; an `Arc<[u8]>` would copy every frame"
)]
struct SharedBuffer(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// A stripe's bytes as a `Bytes` sharing the encoder's buffer, for a socket write.
pub fn frame_bytes(frame: &Frame) -> Bytes {
    Bytes::from_owner(SharedBuffer(frame.data.clone()))
}

/// Frames the channel holds for a subscriber before it is told it lagged: about a second at
/// 60 fps, more than any relay's own budget, so lagging is decided by the relay's policy and
/// never by the channel.
const CHANNEL_DEPTH: usize = 64;

/// The sink pixelflux calls on its deliver thread: one `send` per batch, never blocking.
struct Fanout {
    tx: broadcast::Sender<Arc<FrameBatch>>,
}

impl FrameSink for Fanout {
    fn frames(&self, frames: Vec<Frame>) {
        // No receiver is an ordinary moment (a capture outliving its last client); the
        // batch is dropped with it.
        let _ = self.tx.send(Arc::new(FrameBatch {
            frames,
            still: Vec::new(),
        }));
    }

    fn still(&self, still: Vec<StillUpdate>) {
        let _ = self.tx.send(Arc::new(FrameBatch {
            frames: Vec::new(),
            still,
        }));
    }
}

/// The most tiles queued for one page, in bytes: four of the largest refreshes
/// (`pixelflux::still`).
const TILES_MAX: usize = 16 << 20;

/// A page's still tiles waiting for room on its path, which one writer per page takes in turn, so a
/// frame waits behind one tile at most; both transports' writers share it.
#[derive(Default)]
pub struct StillTiles {
    queue: parking_lot::Mutex<VecDeque<Bytes>>,
    wake: tokio::sync::Notify,
}

impl StillTiles {
    /// Queue a tile, or, `None`, drop every queued one (a reset made them stale). A page that has
    /// not taken [`TILES_MAX`] of them is left the video in the place of those that wait.
    pub fn push(&self, tile: Option<Bytes>) {
        let mut queue = self.queue.lock();
        match tile {
            Some(tile) => {
                let queued: usize = queue.iter().map(Bytes::len).sum();
                if queued + tile.len() > TILES_MAX {
                    queue.clear();
                }
                queue.push_back(tile);
            }
            None => queue.clear(),
        }
        drop(queue);
        self.wake.notify_one();
    }

    /// The next tile, waiting for one; `None` once `open` says the page's path closed.
    pub async fn next(&self, open: impl Fn() -> bool) -> Option<Bytes> {
        loop {
            if let Some(tile) = self.queue.lock().pop_front() {
                return Some(tile);
            }
            if !open() {
                return None;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), self.wake.notified()).await;
        }
    }
}

/// One display's capture: the pixelflux handle and the channel its frames fan out on.
pub struct DisplayCapture {
    display_id: DisplayId,
    capture: Arc<ScreenCapture>,
    tx: broadcast::Sender<Arc<FrameBatch>>,
}

impl DisplayCapture {
    /// A capture for `display_id`, not yet started.
    pub fn new(display_id: DisplayId) -> Self {
        let (tx, _) = broadcast::channel(CHANNEL_DEPTH);
        Self {
            display_id,
            capture: Arc::new(ScreenCapture::new()),
            tx,
        }
    }

    pub fn display_id(&self) -> &str {
        &self.display_id
    }

    /// Start (or reconfigure in place, where pixelflux can) with `settings`; frames flow to
    /// every subscriber from here on.
    pub fn start(&self, settings: CaptureSettings) -> Result<(), Error> {
        debug!(target: "display", "Starting capture of {}: {}x{} {} at {} fps",
            self.display_id, settings.width, settings.height, settings.codec.name(), settings.target_fps);
        let sink: Arc<dyn FrameSink> = Arc::new(Fanout {
            tx: self.tx.clone(),
        });
        self.capture.start_capture(sink, settings)
    }

    /// Stop the capture; subscribers see no more frames but keep their receivers.
    pub fn stop(&self) -> Result<(), Error> {
        debug!(target: "display", "Capture stopping for {}", self.display_id);
        self.capture.stop_capture()
    }

    /// A receiver of every batch from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<FrameBatch>> {
        self.tx.subscribe()
    }

    /// How many relays receive this capture.
    pub fn receivers(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn is_capturing(&self) -> bool {
        self.capture.is_capturing()
    }

    /// The pixelflux handle, for the controls not wrapped here (injection, outputs).
    pub fn inner(&self) -> &Arc<ScreenCapture> {
        &self.capture
    }

    pub fn request_idr_frame(&self) -> Result<(), Error> {
        self.capture.request_idr_frame()
    }

    /// A frame a client could not decode: taken out of the encoder's references, so the
    /// stream predicts past it without a key frame (AGENTS.md invariant).
    pub fn invalidate_reference(&self, frame_id: u16, withheld: bool) -> Result<(), Error> {
        self.capture.invalidate_reference(frame_id, withheld)
    }

    pub fn acknowledge_reference(&self, frame_id: u16, held: bool) -> Result<(), Error> {
        self.capture.acknowledge_reference(frame_id, held)
    }

    pub fn update_video_bitrate(&self, kbps: i32) -> Result<(), Error> {
        self.capture.update_video_bitrate(kbps)
    }

    pub fn update_link_rate(&self, kbps: i32) -> Result<(), Error> {
        self.capture.update_link_rate(kbps)
    }

    pub fn update_framerate(&self, fps: f64) -> Result<(), Error> {
        self.capture.update_framerate(fps)
    }

    pub fn update_display_rate(&self, fps: f64) -> Result<(), Error> {
        self.capture.update_display_rate(fps)
    }

    pub fn update_vbv_multiplier(&self, multiplier: f64) -> Result<(), Error> {
        self.capture.update_vbv_multiplier(multiplier)
    }

    pub fn update_tunables(&self, settings: &CaptureSettings) -> Result<(), Error> {
        self.capture.update_tunables(settings)
    }

    /// The live tunables a settings value carries, for a reconfigure without a restart.
    pub fn live_tunables(settings: &CaptureSettings) -> LiveTunables {
        LiveTunables::from_settings(settings)
    }

    pub fn update_capture_region(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), Error> {
        self.capture.update_capture_region(x, y, width, height)
    }

    pub fn stream_info(&self) -> Option<StreamInfo> {
        self.capture.stream_info()
    }

    pub fn stream_stats(&self) -> Option<StreamStats> {
        self.capture.stream_stats()
    }

    pub fn active_codec(&self) -> Option<String> {
        self.capture.active_codec().ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pixelflux::encoders::Codec;
    use pixelflux::sink::{FrameTiming, Reference};

    /// A page that takes its tiles slower than the screen draws new ones is left the video, not
    /// queued for without end.
    #[tokio::test]
    async fn a_page_far_behind_the_screen_is_queued_a_bounded_amount() {
        let tiles = StillTiles::default();
        for n in 0..100 {
            tiles.push(Some(Bytes::from(vec![n; 1 << 20])));
            let queued: usize = tiles.queue.lock().iter().map(Bytes::len).sum();
            assert!(queued <= TILES_MAX, "{queued} bytes after {n}");
        }
        assert_eq!(tiles.queue.lock().back().unwrap()[0], 99);
        assert_eq!(tiles.next(|| true).await.unwrap()[0], 96);
    }

    #[test]
    fn fanout_shares_the_buffer_and_tells_a_lagging_subscriber() {
        let cap = DisplayCapture::new("primary".into());
        let mut rx = cap.subscribe();
        let sink = Fanout { tx: cap.tx };
        let data = Arc::new(vec![1u8, 2, 3]);
        sink.frames(vec![Frame {
            data: data.clone(),
            codec: Codec::H264,
            stripe_y_start: 0,
            stripe_height: 0,
            frame_id: 7,
            timing: FrameTiming::default(),
            reference: Reference::None,
        }]);
        let batch = rx.try_recv().unwrap();
        assert!(batch.still.is_empty());
        assert_eq!(batch.frame_id(), Some(7));
        let bytes = frame_bytes(&batch.frames[0]);
        assert_eq!(bytes.as_ptr(), data.as_ptr());
        for i in 0..(CHANNEL_DEPTH + 2) {
            sink.frames(vec![Frame {
                data: data.clone(),
                codec: Codec::H264,
                stripe_y_start: 0,
                stripe_height: 0,
                frame_id: i as i32,
                timing: FrameTiming::default(),
                reference: Reference::None,
            }]);
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
    }
}
