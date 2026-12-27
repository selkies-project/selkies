/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Seamless mode without a window toolkit: the session's window list as the server tells it, and
//! each window's pixels cut from the one picture of the desktop.
//!
//! [`RemoteDesktop`] follows the server's `windows` messages, a whole list and then numbered
//! changes. [`WindowPixels`] keeps the pixels of one window and takes from each picture only what
//! shows of it, so a window another one covers in the session keeps what was last seen of it, and
//! the user may lay the windows out as they like.
//!
//! The list and the picture travel apart, and the list is the faster: it arrives while the
//! pictures still show the desktop as it was. A window that moved is therefore cut where the
//! picture holds it, found by comparing it with the pixels known of it at each place it has been
//! told at since, and one that has just opened is held back until its place in the picture
//! changes. Both waits end after [`PICTURE_WAIT`], since a picture need not change.
//!
//! What the server sends is bounded here as well: a client holds no more windows than
//! [`MAX_WINDOWS`], none larger than the picture.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use selkies_ui::contract::{Rect, SeamlessWindowMeta};
use serde::Deserialize;

use crate::chop::ChopMask;

/// The most windows followed; a longer list is cut to its topmost ones.
pub const MAX_WINDOWS: usize = 128;

/// The most characters kept of a title or an application's name.
const MAX_TEXT: usize = 256;

/// How long a picture may lag behind the window list before the list is believed alone.
pub const PICTURE_WAIT: Duration = Duration::from_millis(300);

/// The most places a moving window is looked for at.
const MAX_PLACES: usize = 32;

/// Points compared along each side of a window to find where the picture holds it.
const SAMPLES: i32 = 48;

/// An edge or a corner a resize pulls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DragEdge {
    /// The top side.
    Top,
    /// The bottom side.
    Bottom,
    /// The left side.
    Left,
    /// The right side.
    Right,
    /// The top left corner.
    TopLeft,
    /// The top right corner.
    TopRight,
    /// The bottom left corner.
    BottomLeft,
    /// The bottom right corner.
    BottomRight,
}

/// A move or a resize the pointer holds in the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Drag {
    /// The window dragged.
    pub id: u32,
    /// What a resize pulls; `None` for a move.
    pub edge: Option<DragEdge>,
}

/// One `windows` message.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Message {
    Full {
        frame_seq: u64,
        size: [i32; 2],
        windows: Vec<SeamlessWindowMeta>,
        drag: Option<Drag>,
    },
    Delta {
        frame_seq: u64,
        upsert: Vec<SeamlessWindowMeta>,
        remove: Vec<u32>,
        drag: Option<Drag>,
    },
    Chop {
        available: bool,
    },
    Mask {
        after: u16,
        data: String,
    },
    Unavailable {
        reason: String,
    },
}

/// The mask a control message tells of by itself, as no frame came to carry it, and the frame
/// after which it is the picture's; `None` for every other message.
#[must_use]
pub fn late_mask(text: &str) -> Option<(u16, ChopMask)> {
    use base64::Engine as _;
    #[derive(Deserialize)]
    struct System {
        action: String,
    }
    let json = text.strip_prefix("system,")?;
    // Most of what comes is something else, and long.
    if !json.contains("windows,") || !json.contains("mask") {
        return None;
    }
    let system: System = serde_json::from_str(json).ok()?;
    let Ok(Message::Mask { after, data }) =
        serde_json::from_str(system.action.strip_prefix("windows,")?)
    else {
        return None;
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(data);
    let mask = bytes
        .map_err(|e| e.to_string())
        .and_then(|bytes| ChopMask::decode(&bytes));
    match mask {
        Ok(mask) => Some((after, mask)),
        Err(error) => {
            log::warn!(target: "decode", "a mask is not understood: {error}");
            None
        }
    }
}

/// What a message came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The list stands as the server has it.
    Current,
    /// Frame-attached chop mode was confirmed by the server.
    Chop(bool),
    /// A change is missing: the whole list has to be asked for again.
    Lost,
    /// The session's windows are not to be had; the server's key for why.
    Unavailable(String),
}

/// The session's windows as last told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteDesktop {
    size: (i32, i32),
    windows: BTreeMap<u32, SeamlessWindowMeta>,
    drag: Option<Drag>,
    seq: u64,
    known: bool,
}

/// Keeps a window's text to what a title bar shows and its rectangle to numbers that add up.
fn tame(mut window: SeamlessWindowMeta) -> SeamlessWindowMeta {
    for text in [&mut window.title, &mut window.app_id] {
        *text = text
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TEXT)
            .collect();
    }
    let r = &mut window.rect;
    for at in [&mut r.x, &mut r.y] {
        *at = (*at).clamp(-65_536, 65_536);
    }
    for length in [&mut r.w, &mut r.h] {
        *length = (*length).clamp(1, 16_384);
    }
    window
}

impl RemoteDesktop {
    /// Applies the JSON of one `windows` message.
    ///
    /// # Errors
    ///
    /// Returns the parser's words for a message that is none.
    pub fn apply(&mut self, json: &str) -> Result<Applied, String> {
        match serde_json::from_str::<Message>(json).map_err(|e| e.to_string())? {
            Message::Full {
                frame_seq,
                size,
                windows,
                drag,
            } => {
                self.size = (size[0].clamp(1, 16_384), size[1].clamp(1, 16_384));
                self.windows = windows.into_iter().map(|w| (w.id, tame(w))).collect();
                self.drag = drag;
                self.seq = frame_seq;
                self.known = true;
            }
            Message::Delta {
                frame_seq,
                upsert,
                remove,
                drag,
            } => {
                if !self.known || Some(frame_seq) != self.seq.checked_add(1) {
                    return Ok(Applied::Lost);
                }
                for id in remove {
                    self.windows.remove(&id);
                }
                self.windows
                    .extend(upsert.into_iter().map(|w| (w.id, tame(w))));
                self.drag = drag;
                self.seq = frame_seq;
            }
            Message::Chop { available } => {
                return Ok(Applied::Chop(available));
            }
            // The picture's, which takes it ahead of this: [`late_mask`].
            Message::Mask { .. } => return Ok(Applied::Current),
            Message::Unavailable { reason } => {
                *self = Self::default();
                return Ok(Applied::Unavailable(reason));
            }
        }
        while self.windows.len() > MAX_WINDOWS {
            let lowest = self
                .windows
                .values()
                .min_by_key(|w| w.z_order)
                .map(|w| w.id);
            let Some(lowest) = lowest else { break };
            self.windows.remove(&lowest);
        }
        Ok(Applied::Current)
    }

    /// Whether a whole list has been applied.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        self.known
    }

    /// The width and height the rectangles count in.
    #[must_use]
    pub const fn size(&self) -> (i32, i32) {
        self.size
    }

    /// The window `id`, while it is open.
    #[must_use]
    pub fn window(&self, id: u32) -> Option<&SeamlessWindowMeta> {
        self.windows.get(&id)
    }

    /// Every window, bottom first.
    #[must_use]
    pub fn stacked(&self) -> Vec<&SeamlessWindowMeta> {
        let mut all: Vec<_> = self.windows.values().collect();
        all.sort_by_key(|w| (w.z_order, w.id));
        all
    }

    /// The window that has the session's keyboard.
    #[must_use]
    pub fn focus(&self) -> Option<u32> {
        self.windows.values().find(|w| w.focused).map(|w| w.id)
    }

    /// The drag in progress in the session.
    #[must_use]
    pub const fn drag(&self) -> Option<Drag> {
        self.drag
    }
}

/// The part of `a` that lies in `b`, empty where they are apart.
#[must_use]
pub fn overlap(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    Rect::new(x, y, (right - x).max(0), (bottom - y).max(0))
}

/// What is left of `rect` with every rectangle of `covers` taken away, as rectangles apart from
/// one another.
#[must_use]
pub fn uncovered(rect: Rect, covers: &[Rect]) -> Vec<Rect> {
    let mut left = vec![rect];
    for cover in covers {
        let mut next = Vec::with_capacity(left.len());
        for piece in left {
            let hit = overlap(piece, *cover);
            if hit.is_empty() {
                next.push(piece);
                continue;
            }
            let below = hit.y + hit.h;
            let after = hit.x + hit.w;
            next.extend(
                [
                    Rect::new(piece.x, piece.y, piece.w, hit.y - piece.y),
                    Rect::new(piece.x, below, piece.w, piece.y + piece.h - below),
                    Rect::new(piece.x, hit.y, hit.x - piece.x, hit.h),
                    Rect::new(after, hit.y, piece.x + piece.w - after, hit.h),
                ]
                .into_iter()
                .filter(|r| !r.is_empty()),
            );
        }
        left = next;
    }
    left
}

/// One picture of the whole desktop: tightly packed RGBA rows.
#[derive(Clone, Copy, Debug)]
pub struct Picture<'a> {
    rgba: &'a [u8],
    width: i32,
    height: i32,
}

impl<'a> Picture<'a> {
    /// A picture over `rgba`, or `None` where the bytes are not `width * height * 4`.
    #[must_use]
    pub fn new(rgba: &'a [u8], width: u32, height: u32) -> Option<Self> {
        let (w, h) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
        let bytes = usize::try_from(width)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?
            .checked_mul(4)?;
        (rgba.len() == bytes).then_some(Self {
            rgba,
            width: w,
            height: h,
        })
    }

    /// The pixels of row `y` from `x` on, `w` of them; the caller keeps them inside the picture.
    fn row(&self, x: i32, y: i32, w: i32) -> &'a [u8] {
        let start = index(y, self.width, x) * 4;
        &self.rgba[start..start + index(0, 0, w) * 4]
    }

    /// The pixel at a point, `None` outside the picture.
    fn at(&self, x: i32, y: i32) -> Option<u32> {
        ((0..self.width).contains(&x) && (0..self.height).contains(&y))
            .then(|| xrgb(self.row(x, y, 1)))
    }
}

/// The index of a point in rows of `width`; the coordinates are never negative.
fn index(y: i32, width: i32, x: i32) -> usize {
    usize::try_from(i64::from(y) * i64::from(width) + i64::from(x)).unwrap_or(0)
}

/// An RGBA pixel as `0x00RRGGBB`, the form windows are presented in.
fn xrgb(p: &[u8]) -> u32 {
    (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2])
}

/// How far two pixels are apart.
fn apart(a: u32, b: u32) -> u32 {
    [16, 8, 0]
        .into_iter()
        .map(|shift| ((a >> shift) & 0xFF).abs_diff((b >> shift) & 0xFF))
        .sum()
}

/// The points of a window that are compared, relative to its corner: a grid over all of it.
fn sample_points(w: i32, h: i32) -> impl Iterator<Item = (i32, i32)> {
    let (dx, dy) = ((w / SAMPLES).max(1), (h / SAMPLES).max(1));
    (dy / 2..h)
        .step_by(usize::try_from(dy).unwrap_or(1))
        .flat_map(move |y| {
            (dx / 2..w)
                .step_by(usize::try_from(dx).unwrap_or(1))
                .map(move |x| (x, y))
        })
}

/// The pixels of one window.
#[derive(Clone, Debug)]
pub struct WindowPixels {
    /// Where the picture holds the window.
    cut: Rect,
    /// Where the window has been told to be since, oldest first, and when it was last told.
    places: VecDeque<Rect>,
    told: Instant,
    /// What the picture held in its place as it was told of, until something else is there.
    before: Option<Vec<Option<u32>>>,
    pixels: Vec<u32>,
}

impl WindowPixels {
    /// A window told of at `rect` while `picture` was the last one seen.
    #[must_use]
    pub fn new(rect: Rect, picture: Option<Picture<'_>>, now: Instant) -> Self {
        Self {
            cut: rect,
            places: VecDeque::new(),
            told: now,
            before: Some(Self::sampled(rect, picture)),
            pixels: vec![0; index(rect.h, rect.w, 0)],
        }
    }

    fn sampled(rect: Rect, picture: Option<Picture<'_>>) -> Vec<Option<u32>> {
        sample_points(rect.w, rect.h)
            .map(|(x, y)| picture.and_then(|p| p.at(rect.x + x, rect.y + y)))
            .collect()
    }

    /// Whether the window has been seen, so that it can be shown.
    #[must_use]
    pub const fn seen(&self) -> bool {
        self.before.is_none()
    }

    /// Where the picture holds the window.
    #[must_use]
    pub const fn cut(&self) -> Rect {
        self.cut
    }

    /// The width, the height, and the pixels, `0x00RRGGBB`, row by row.
    #[must_use]
    pub fn pixels(&self) -> (i32, i32, &[u32]) {
        (self.cut.w, self.cut.h, &self.pixels)
    }

    /// Notes that the window has been told of at `rect`. One of another size is cut there from
    /// the next picture on, since its pixels are not the ones known; the known ones stay in the
    /// corner they were in.
    pub fn tell(&mut self, rect: Rect, now: Instant) {
        if self.places.back().unwrap_or(&self.cut) == &rect {
            return;
        }
        self.told = now;
        if (rect.w, rect.h) == (self.cut.w, self.cut.h) {
            if self.places.len() == MAX_PLACES {
                self.places.pop_front();
            }
            self.places.push_back(rect);
            return;
        }
        let mut pixels = vec![0; index(rect.h, rect.w, 0)];
        let shared = index(0, 0, rect.w.min(self.cut.w));
        for y in 0..rect.h.min(self.cut.h) {
            let (to, from) = (index(y, rect.w, 0), index(y, self.cut.w, 0));
            pixels[to..to + shared].copy_from_slice(&self.pixels[from..from + shared]);
        }
        self.pixels = pixels;
        self.places.clear();
        self.cut = rect;
    }

    /// Finds the window in a new picture; call it for every window before
    /// [`WindowPixels::take`], which needs to know where the others lie.
    pub fn find(&mut self, picture: Picture<'_>, now: Instant) {
        let waited = now.saturating_duration_since(self.told) >= PICTURE_WAIT;
        if let Some(before) = &self.before
            && (waited || *before != Self::sampled(self.cut, Some(picture)))
        {
            self.before = None;
        }
        if self.places.is_empty() {
            return;
        }
        if waited || self.before.is_some() {
            self.cut = self.places.pop_back().unwrap_or(self.cut);
            self.places.clear();
            return;
        }
        let distance = |place: Rect| -> u64 {
            sample_points(place.w, place.h)
                .filter_map(|(x, y)| {
                    let there = picture.at(place.x + x, place.y + y)?;
                    Some(u64::from(apart(
                        there,
                        self.pixels[index(y, self.cut.w, x)],
                    )))
                })
                .sum()
        };
        // Of places equally like it the last told is taken.
        let mut best = (distance(self.cut), None);
        for (i, place) in self.places.iter().enumerate() {
            let d = distance(*place);
            if d <= best.0 {
                best = (d, Some(i));
            }
        }
        if let Some(i) = best.1 {
            self.cut = self.places[i];
            self.places.drain(..=i);
        }
    }

    /// Whether the window waits for a picture that shows it where it was told to be.
    #[must_use]
    pub fn waits(&self) -> bool {
        self.before.is_some() || !self.places.is_empty()
    }

    /// Takes what `picture` shows of the window past the windows over it, `covers`, and says
    /// whether any pixel changed.
    pub fn take(&mut self, picture: Picture<'_>, covers: &[Rect]) -> bool {
        let shown = overlap(self.cut, Rect::new(0, 0, picture.width, picture.height));
        if shown.is_empty() {
            return false;
        }
        let mut changed = false;
        for piece in uncovered(shown, covers) {
            for y in piece.y..piece.y + piece.h {
                let from = picture.row(piece.x, y, piece.w);
                let at = index(y - self.cut.y, self.cut.w, piece.x - self.cut.x);
                let to = &mut self.pixels[at..at + from.len() / 4];
                let mut differs = 0;
                for (to, from) in to.iter_mut().zip(from.as_chunks::<4>().0) {
                    let pixel = xrgb(from);
                    differs |= *to ^ pixel;
                    *to = pixel;
                }
                changed |= differs != 0;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (64, 48);

    /// A picture of a plain desktop with the given windows on it, each a pattern of its own.
    fn paint(windows: &[(u8, Rect)]) -> Vec<u8> {
        let mut rgba = Vec::new();
        for y in 0..48 {
            for x in 0..64 {
                let hit = windows
                    .iter()
                    .rev()
                    .find(|(_, r)| x >= r.x && y >= r.y && x < r.x + r.w && y < r.y + r.h);
                rgba.extend(match hit {
                    Some((seed, r)) => {
                        let (lx, ly) = (
                            u8::try_from(x - r.x).unwrap(),
                            u8::try_from(y - r.y).unwrap(),
                        );
                        [*seed, lx.wrapping_mul(11), ly.wrapping_mul(17), 255]
                    }
                    None => [0, 0, 0, 255],
                });
            }
        }
        rgba
    }

    fn picture(rgba: &[u8]) -> Picture<'_> {
        Picture::new(rgba, SIZE.0, SIZE.1).unwrap()
    }

    fn json_window(id: u32, x: i32, z: u32) -> String {
        format!(
            r#"{{"id":{id},"parent":null,"kind":"toplevel","rect":{{"x":{x},"y":0,"w":10,"h":10}},"z_order":{z},"title":"t","app_id":"a","icon_hash":null,"focused":{},"minimized":false,"maximized":false,"fullscreen":false,"undecorated":false}}"#,
            id == 2
        )
    }

    #[test]
    fn a_mask_is_told_by_itself() {
        use base64::Engine as _;
        let mask = ChopMask::from_rects(640, 360, &[(10, 20, 30, 40)]);
        let told = |bytes: &[u8]| {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            let action = format!(r#"windows,{{"kind":"mask","after":7,"data":"{data}"}}"#);
            format!("system,{}", serde_json::json!({ "action": action }))
        };
        let bytes = mask.encode().unwrap();
        assert_eq!(late_mask(&told(&bytes)), Some((7, mask)));
        assert_eq!(late_mask(&told(&bytes[1..])), None);
        assert_eq!(
            late_mask(r#"system,{"action":"apps_state,windows,mask"}"#),
            None
        );
        let chop = r#"windows,{"kind":"chop","available":true,"x":"mask"}"#;
        let chop = format!("system,{}", serde_json::json!({ "action": chop }));
        assert_eq!(late_mask(&chop), None);
    }

    #[test]
    fn a_list_and_its_changes_are_followed_and_a_gap_is_noticed() {
        let mut desktop = RemoteDesktop::default();
        let delta = |seq: u64, upsert: &str, remove: &str, drag: &str| {
            format!(
                r#"{{"kind":"delta","frame_seq":{seq},"upsert":[{upsert}],"remove":[{remove}],"drag":{drag}}}"#
            )
        };
        assert_eq!(desktop.apply(&delta(1, "", "", "null")), Ok(Applied::Lost));
        let full = format!(
            r#"{{"kind":"full","frame_seq":1,"size":[1280,720],"windows":[{},{}],"drag":null}}"#,
            json_window(1, 0, 1),
            json_window(2, 5, 0)
        );
        assert_eq!(desktop.apply(&full), Ok(Applied::Current));
        assert_eq!(desktop.size(), (1280, 720));
        assert_eq!(
            desktop.stacked().iter().map(|w| w.id).collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(desktop.focus(), Some(2));
        let next = delta(
            2,
            &json_window(2, 9, 2),
            "1",
            r#"{"id":2,"edge":"bottom-right"}"#,
        );
        assert_eq!(desktop.apply(&next), Ok(Applied::Current));
        assert_eq!(desktop.window(2).unwrap().rect.x, 9);
        assert_eq!(desktop.window(1), None);
        assert_eq!(
            desktop.drag(),
            Some(Drag {
                id: 2,
                edge: Some(DragEdge::BottomRight)
            })
        );
        assert_eq!(desktop.apply(&delta(4, "", "", "null")), Ok(Applied::Lost));
        assert_eq!(desktop.apply(&delta(5, "", "", "null")), Ok(Applied::Lost));
        assert_eq!(desktop.apply(&full), Ok(Applied::Current));
        assert_eq!(
            desktop.apply(r#"{"kind":"unavailable","reason":"no_window_manager"}"#),
            Ok(Applied::Unavailable("no_window_manager".into()))
        );
        assert!(desktop.stacked().is_empty());
        assert!(desktop.apply("{}").is_err());
    }

    #[test]
    fn a_server_cannot_make_a_client_hold_more_than_the_bound() {
        let windows: Vec<String> = (1..=500).map(|id| json_window(id, i32::MAX, id)).collect();
        let full = format!(
            r#"{{"kind":"full","frame_seq":{},"size":[-4,2147483647],"windows":[{}],"drag":null}}"#,
            u64::MAX,
            windows.join(",")
        );
        let mut desktop = RemoteDesktop::default();
        assert_eq!(desktop.apply(&full), Ok(Applied::Current));
        assert_eq!(desktop.stacked().len(), MAX_WINDOWS);
        assert!(desktop.window(500).is_some());
        assert_eq!(desktop.size(), (1, 16_384));
        assert_eq!(desktop.window(500).unwrap().rect.x, 65_536);
        let more = r#"{"kind":"delta","frame_seq":0,"upsert":[],"remove":[],"drag":null}"#;
        assert_eq!(desktop.apply(more), Ok(Applied::Lost));
    }

    #[test]
    fn what_covers_a_window_is_taken_from_it_once() {
        let rect = Rect::new(0, 0, 10, 10);
        let area = |pieces: &[Rect]| pieces.iter().map(|r| r.w * r.h).sum::<i32>();
        assert_eq!(uncovered(rect, &[]), [rect]);
        assert_eq!(uncovered(rect, &[Rect::new(20, 0, 5, 5)]), [rect]);
        assert!(uncovered(rect, &[Rect::new(-1, -1, 20, 20)]).is_empty());
        let holes = [Rect::new(2, 2, 4, 4), Rect::new(4, 4, 4, 4)];
        let left = uncovered(rect, &holes);
        assert_eq!(area(&left), 100 - 16 - 16 + 4);
        for (i, a) in left.iter().enumerate() {
            assert!(holes.iter().all(|h| overlap(*a, *h).is_empty()));
            assert!(left[i + 1..].iter().all(|b| overlap(*a, *b).is_empty()));
        }
    }

    #[test]
    fn a_covered_window_keeps_what_was_last_seen_of_it() {
        let now = Instant::now();
        let (low, high) = (Rect::new(4, 4, 20, 20), Rect::new(12, 12, 20, 20));
        let alone = paint(&[(90, low)]);
        let mut window = WindowPixels::new(low, None, now);
        window.find(picture(&alone), now);
        assert!(window.seen());
        assert!(window.take(picture(&alone), &[]));
        let whole = window.pixels().2.to_vec();
        let covered = paint(&[(90, low), (200, high)]);
        assert!(
            !window.take(picture(&covered), &[high]),
            "nothing that shows has changed"
        );
        assert_eq!(window.pixels().2, whole);
        assert!(
            window.take(picture(&covered), &[]),
            "without the cover the other one shows"
        );
    }

    #[test]
    fn a_moved_window_is_cut_where_the_picture_still_holds_it() {
        let now = Instant::now();
        let at = |x| Rect::new(x, 6, 16, 12);
        let mut window = WindowPixels::new(at(4), None, now);
        let old = paint(&[(90, at(4))]);
        window.find(picture(&old), now);
        window.take(picture(&old), &[]);
        let whole = window.pixels().2.to_vec();
        for x in [8, 14, 20] {
            window.tell(at(x), now);
        }
        window.find(picture(&old), now);
        assert_eq!(window.cut(), at(4), "the picture is behind the list");
        let between = paint(&[(90, at(14))]);
        window.find(picture(&between), now);
        assert_eq!(window.cut(), at(14));
        assert!(!window.take(picture(&between), &[]) && window.pixels().2 == whole);
        assert!(window.waits());
        let last = paint(&[(90, at(20))]);
        window.find(picture(&last), now);
        assert_eq!(window.cut(), at(20));
        assert!(!window.waits());
        // One whose picture never comes is believed after a while.
        window.tell(at(30), now);
        window.find(picture(&last), now);
        assert_eq!(window.cut(), at(20));
        window.find(picture(&last), now + PICTURE_WAIT);
        assert_eq!(window.cut(), at(30));
    }

    #[test]
    fn a_new_window_waits_for_the_picture_that_shows_it() {
        let now = Instant::now();
        let rect = Rect::new(10, 10, 20, 20);
        let empty = paint(&[]);
        let mut window = WindowPixels::new(rect, Some(picture(&empty)), now);
        window.find(picture(&empty), now);
        assert!(!window.seen());
        window.find(picture(&paint(&[(7, rect)])), now);
        assert!(window.seen());
        let mut plain = WindowPixels::new(rect, Some(picture(&empty)), now);
        plain.find(picture(&empty), now + PICTURE_WAIT);
        assert!(
            plain.seen(),
            "a window as black as the desktop is shown all the same"
        );
    }

    #[test]
    fn a_resized_window_keeps_its_pixels_and_one_past_the_edge_is_safe() {
        let now = Instant::now();
        let mut window = WindowPixels::new(Rect::new(50, 40, 20, 20), None, now);
        let shot = paint(&[(90, Rect::new(50, 40, 20, 20))]);
        window.find(picture(&shot), now);
        assert!(window.take(picture(&shot), &[]));
        let corner = window.pixels().2[0];
        window.tell(Rect::new(-5, -5, 30, 8), now);
        assert_eq!(window.pixels().2.len(), 240);
        assert_eq!(window.pixels().2[0], corner);
        window.take(picture(&shot), &[]);
        window.tell(Rect::new(500, 500, 30, 8), now);
        assert!(!window.take(picture(&shot), &[]));
        assert!(Picture::new(&shot, 64, 47).is_none());
    }
}
