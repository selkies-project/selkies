/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The exact pixels of a still screen, on their way to the picture they are laid over.
//!
//! The server sends them as lossless tiles once the screen holds still, and says where it changed
//! since. A tile may come in parts ([`Joiner`]), so that little of it stands ahead of a frame on a
//! slow link. A thread of its own decodes the tiles ([`Stills`]), as one takes milliseconds, and
//! hands over those of one refresh together: the exact picture replaces the lossy one at once, not
//! tile by tile down the screen. A change is told at once all the same, before the tiles ahead of
//! it are decoded, and again in its turn, for them.
//!
//! A tile of a few kilobytes may be a whole screen of one color, so what is drawn and not shown yet
//! has a bound ([`Ready`]), and so has what waits to be drawn: past it a tile is left out, and the
//! lossy picture stands in its place.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use bytes::{Bytes, BytesMut};
use parking_lot::{Condvar, Mutex};

use crate::decode::still::DrawnTile;
use crate::types::{ClientCoreError, Result, StillTileUpdate};
use crate::ws::protocol::{
    OPCODE_STILL, STILL_KIND_END as KIND_END, STILL_KIND_PART as KIND_PART, parse_still_update,
};

/// The flags of a part.
const FIRST: u8 = 1;
const LAST: u8 = 2;
/// The most a tile's parts may come to.
const LONGEST: usize = 64 * 1024 * 1024;
/// The bytes of tiles that may wait to be drawn.
const MOST_WAITING: usize = LONGEST;
/// The bytes of pixels that may be drawn and not shown yet, which is more than a screen of 8K has.
const MOST_DRAWN: usize = 256 * 1024 * 1024;

/// Puts the messages of still tiles together.
#[derive(Debug, Default)]
pub struct Joiner(Option<BytesMut>);

impl Joiner {
    /// Takes a message; returns the update it is or completes.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Protocol`] for one that is cut short or unknown.
    pub fn take(&mut self, message: &Bytes) -> Result<Option<StillTileUpdate>> {
        match **message {
            [OPCODE_STILL, KIND_PART, flags, ..] => {
                if flags & FIRST != 0 {
                    self.0 = Some(BytesMut::new());
                }
                // A part whose message began before this connection did.
                let Some(joined) = &mut self.0 else {
                    return Ok(None);
                };
                joined.extend_from_slice(&message[3..]);
                if joined.len() > LONGEST {
                    self.0 = None;
                    let why = "a still tile larger than any picture".to_owned();
                    return Err(ClientCoreError::Protocol(why));
                }
                if flags & LAST == 0 {
                    return Ok(None);
                }
                let whole = self.0.take().unwrap_or_default().freeze();
                parse_still_update(&whole).map(Some)
            }
            [OPCODE_STILL, KIND_END, a, b, c, d] => Ok(Some(StillTileUpdate::End {
                stamp: u32::from_be_bytes([a, b, c, d]),
            })),
            _ => parse_still_update(message).map(Some),
        }
    }
}

/// What to do to the still picture, in the order it comes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StillChange {
    Tile(DrawnTile),
    /// A clear or a reset.
    Without(StillTileUpdate),
}

/// The bytes of pixels that were handed over and are not shown yet.
#[derive(Debug)]
struct Drawn {
    most: usize,
    bytes: Mutex<usize>,
    shown: Condvar,
}

/// Changes to be shown at a time. No more tiles are drawn than have room beside these until this is
/// dropped.
#[derive(Debug)]
pub struct Ready {
    changes: Vec<StillChange>,
    held: Option<(Arc<Drawn>, usize)>,
}

impl std::ops::Deref for Ready {
    type Target = [StillChange];

    fn deref(&self) -> &[StillChange] {
        &self.changes
    }
}

impl From<StillChange> for Ready {
    fn from(change: StillChange) -> Self {
        Self {
            changes: vec![change],
            held: None,
        }
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        if let Some((drawn, bytes)) = &self.held {
            *drawn.bytes.lock() -= bytes;
            drawn.shown.notify_all();
        }
    }
}

/// The tiles of one display. Its thread ends as it is dropped.
#[derive(Debug)]
pub struct Stills {
    updates: mpsc::Sender<StillTileUpdate>,
    /// The bytes of the tiles that wait to be drawn.
    waiting: Arc<AtomicUsize>,
}

impl Stills {
    /// Starts the thread. What it hands to `show` at a time is to be seen at a time.
    #[must_use]
    pub fn begin(show: impl FnMut(Ready) + Send + 'static) -> Self {
        Self::within(MOST_DRAWN, show)
    }

    fn within(most: usize, show: impl FnMut(Ready) + Send + 'static) -> Self {
        let (updates, taken) = mpsc::channel();
        let waiting = Arc::<AtomicUsize>::default();
        let drawing = Arc::clone(&waiting);
        let started = std::thread::Builder::new()
            .name("selkies-still-tiles".to_owned())
            .spawn(move || decode(&taken, &drawing, most, show));
        if let Err(err) = started {
            log::error!(target: "decode", "no thread decodes still tiles: {err}");
        }
        Self { updates, waiting }
    }

    /// Takes an update; returns what of it is to be seen without waiting for the tiles before it.
    pub fn take(&self, mut update: StillTileUpdate) -> Option<Ready> {
        let without = matches!(
            update,
            StillTileUpdate::Clear { .. } | StillTileUpdate::Reset { .. }
        );
        let at_once = without.then(|| StillChange::Without(update.clone()));
        if let StillTileUpdate::Tile {
            stamp, more, png, ..
        } = &update
        {
            let waiting = self.waiting.fetch_add(png.len(), Ordering::AcqRel);
            if waiting > 0 && waiting + png.len() > MOST_WAITING {
                self.waiting.fetch_sub(png.len(), Ordering::AcqRel);
                log::debug!(target: "decode", "a still tile is left out: {waiting} bytes wait");
                if *more {
                    return None;
                }
                update = StillTileUpdate::End { stamp: *stamp };
            }
        }
        let _ = self.updates.send(update);
        at_once.map(Ready::from)
    }
}

/// How many bytes the pixels of a PNG take that was drawn, by the size in its header.
fn pixels_of(png: &[u8]) -> usize {
    let side = |at: usize| {
        let side = png.get(at..at + 4).and_then(|side| side.first_chunk());
        side.map_or(0, |side| u32::from_be_bytes(*side) as usize)
    };
    side(16).saturating_mul(side(20)).saturating_mul(4)
}

/// Hands changes over once there is room for the pixels in them.
fn hand_over(
    drawn: &Arc<Drawn>,
    (changes, bytes): (Vec<StillChange>, usize),
    show: &mut impl FnMut(Ready),
) {
    let mut held = drawn.bytes.lock();
    while *held > 0 && *held + bytes > drawn.most {
        drawn.shown.wait(&mut held);
    }
    *held += bytes;
    drop(held);
    show(Ready {
        changes,
        held: Some((Arc::clone(drawn), bytes)),
    });
}

fn decode(
    updates: &mpsc::Receiver<StillTileUpdate>,
    waiting: &AtomicUsize,
    most: usize,
    mut show: impl FnMut(Ready),
) {
    let drawn = Arc::new(Drawn {
        most,
        bytes: Mutex::default(),
        shown: Condvar::new(),
    });
    let mut show = |ready| hand_over(&drawn, ready, &mut show);
    // The refresh whose tiles come, and what is to be done once its last one is there, with the
    // bytes of its pixels.
    let mut refresh: Option<(u32, (Vec<StillChange>, usize))> = None;
    while let Ok(update) = updates.recv() {
        if let StillTileUpdate::Tile { png, .. } = &update {
            waiting.fetch_sub(png.len(), Ordering::AcqRel);
        }
        let ends = match &update {
            StillTileUpdate::Tile {
                stamp, more, png, ..
            } => {
                // A tile of another refresh ends the one whose end never came.
                if refresh.as_ref().is_some_and(|(of, _)| of != stamp)
                    && let Some((_, ready)) = refresh.take()
                {
                    show(ready);
                }
                let (_, ready) = refresh.get_or_insert_with(|| (*stamp, Default::default()));
                match DrawnTile::decode(&update) {
                    Ok(tile) => {
                        let bytes = pixels_of(png);
                        // Those of one refresh cover the screen once; more are not waited for.
                        if ready.1 > 0 && ready.1 + bytes > most {
                            show(std::mem::take(ready));
                        }
                        ready.1 += bytes;
                        ready.0.push(StillChange::Tile(tile));
                    }
                    Err(err) => {
                        log::debug!(target: "decode", "a still tile is not shown: {err}");
                    }
                }
                !more
            }
            StillTileUpdate::End { stamp } => refresh.as_ref().is_some_and(|(of, _)| of == stamp),
            StillTileUpdate::Reset { .. } => {
                refresh = None;
                show((vec![StillChange::Without(update)], 0));
                false
            }
            StillTileUpdate::Clear { .. } => {
                match &mut refresh {
                    Some((_, ready)) => ready.0.push(StillChange::Without(update)),
                    None => show((vec![StillChange::Without(update)], 0)),
                }
                false
            }
        };
        if ends && let Some((_, ready)) = refresh.take() {
            show(ready);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::decode::StillOverlayCompositor;
    use crate::ws::protocol::encode_still_update;

    fn tile(stamp: u32, x: u16, more: bool) -> StillTileUpdate {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 16, 16);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("a header");
        writer
            .write_image_data(&[200; 16 * 16 * 3])
            .expect("its pixels");
        drop(writer);
        StillTileUpdate::Tile {
            stamp,
            frame_width: 64,
            frame_height: 16,
            rect: [x, 0, 16, 16],
            more,
            png: png.into(),
        }
    }

    fn clear(stamp: u32, x: u16) -> StillTileUpdate {
        StillTileUpdate::Clear {
            stamp,
            frame_width: 64,
            frame_height: 16,
            rects: vec![[x, 0, 16, 16]],
        }
    }

    #[test]
    fn a_tile_in_parts_is_the_tile() {
        let wanted = tile(7, 16, false);
        let whole = encode_still_update(&wanted);
        let mut joiner = Joiner::default();
        let mut take = |message: &Bytes| joiner.take(message).expect("it is sound");
        let part =
            |flags: u8, of: &[u8]| Bytes::from([&[OPCODE_STILL, KIND_PART, flags], of].concat());
        let (a, rest) = whole.split_at(20);
        let (b, c) = rest.split_at(9);
        assert_eq!(take(&part(0, b)), None, "it began before");
        assert_eq!(take(&part(FIRST, a)), None);
        assert_eq!(take(&part(FIRST, a)), None, "again from the start");
        assert_eq!(take(&part(0, b)), None);
        assert_eq!(take(&part(LAST, c)), Some(wanted.clone()));
        assert_eq!(take(&whole), Some(wanted.clone()), "in one piece");
        assert_eq!(take(&part(FIRST | LAST, &whole)), Some(wanted));
        let end = Bytes::from_static(&[OPCODE_STILL, KIND_END, 0, 0, 0, 7]);
        let ends = StillTileUpdate::End { stamp: 7 };
        assert_eq!(take(&end), Some(ends));
        assert!(joiner.take(&end.slice(..4)).is_err(), "cut short");
    }

    #[test]
    fn the_tiles_of_a_refresh_come_together_and_a_change_at_once() {
        let (shown, changes) = mpsc::channel();
        let stills = Stills::begin(move |ready| {
            let _ = shown.send(ready);
        });
        let next = || {
            let ready = changes.recv_timeout(Duration::from_secs(10));
            ready.expect("something to show")
        };
        assert!(stills.take(tile(1, 0, true)).is_none());
        assert!(stills.take(tile(1, 16, true)).is_none());
        let at_once = stills.take(clear(2, 0));
        let at_once = at_once.expect("a change is told at once");
        assert_eq!(at_once[..], [StillChange::Without(clear(2, 0))]);
        stills.take(tile(1, 32, false));
        let ready = next();
        assert_eq!(ready.len(), 4, "three tiles and the clear between them");
        let mut picture = StillOverlayCompositor::new();
        for change in &*ready {
            picture.change(change).expect("it fits");
        }
        assert_eq!(picture.active_pixel_count(), 2 * 16 * 16);

        stills.take(tile(3, 0, true));
        stills.take(StillTileUpdate::End { stamp: 3 });
        assert_eq!(next().len(), 1, "its last tile was not sent");
        stills.take(tile(4, 0, true));
        stills.take(tile(5, 0, false));
        assert_eq!((next().len(), next().len()), (1, 1), "its end never came");
        stills.take(tile(6, 0, true));
        stills.take(StillTileUpdate::Reset {
            stamp: 7,
            frame_width: 64,
            frame_height: 16,
        });
        let ready = next();
        assert!(
            matches!(ready[..], [StillChange::Without(_)]),
            "nothing of before a reset: {ready:?}"
        );
    }

    /// A tile of one color as large as `side` allows, a few kilobytes on the wire.
    fn blank(stamp: u32, side: u16, more: bool) -> StillTileUpdate {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, side.into(), side.into());
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        let mut writer = encoder.write_header().expect("a header");
        let row = vec![0; usize::from(side) * usize::from(side)];
        writer.write_image_data(&row).expect("its pixels");
        drop(writer);
        StillTileUpdate::Tile {
            stamp,
            frame_width: side,
            frame_height: side,
            rect: [0, 0, side, side],
            more,
            png: png.into(),
        }
    }

    #[test]
    fn what_is_drawn_and_not_shown_has_a_bound() {
        let (shown, changes) = mpsc::channel();
        let most = 4 * 1024 * 1024;
        let stills = Stills::within(most, move |ready| {
            let _ = shown.send(ready);
        });
        // Every one says that more of its refresh comes, and none is the last.
        let tile = blank(1, 512, true);
        for _ in 0..40 {
            stills.take(tile.clone());
        }
        let wait = |long| changes.recv_timeout(long).ok();
        let first = wait(Duration::from_secs(60)).expect("handed over before its end");
        assert_eq!(first.len() * 512 * 512 * 4, most);
        assert!(
            wait(Duration::from_secs(1)).is_none(),
            "no more while these are not shown"
        );
        drop(first);
        assert!(
            wait(Duration::from_secs(60)).is_some(),
            "and then it goes on"
        );
    }

    #[test]
    fn a_tile_too_many_is_left_out_and_its_refresh_ends_all_the_same() {
        let (updates, taken) = mpsc::channel();
        let stills = Stills {
            updates,
            waiting: Arc::default(),
        };
        let sized = |stamp, more, bytes| StillTileUpdate::Tile {
            stamp,
            frame_width: 64,
            frame_height: 16,
            rect: [0, 0, 16, 16],
            more,
            png: vec![0; bytes].into(),
        };
        stills.take(sized(1, true, MOST_WAITING));
        stills.take(sized(1, true, 1));
        stills.take(sized(1, false, 1));
        let left: Vec<_> = taken.try_iter().collect();
        assert_eq!(
            left[1..],
            [StillTileUpdate::End { stamp: 1 }],
            "{}",
            left.len()
        );
    }
}
