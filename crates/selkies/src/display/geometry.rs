/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The arithmetic a resize or a layout change passes through before any display is
//! touched: fitting a size into the server's bounds, snapping it to the encoder's
//! macroblocks, placing a second display beside the first, fitting a layout to the root
//! the server realized, deciding which windows move with their displays, and which
//! arrangement is published ahead of a layout that both adds a display and moves the
//! primary. Pure, shared by the X11 and Wayland paths and by both transports.

use std::collections::BTreeMap;

use super::{Layout, Layouts, Rect};
use crate::core::PRIMARY_DISPLAY;

/// Fit `w` by `h` inside the given bounds, preserving aspect, rounded down to even.
pub fn fit_res(w: i32, h: i32, max_w: i32, max_h: i32) -> (i32, i32) {
    if w <= max_w && h <= max_h {
        return (w, h);
    }
    let aspect = f64::from(w) / f64::from(h);
    let (mut w, mut h) = (w, h);
    if w > max_w {
        w = max_w;
        h = (f64::from(w) / aspect) as i32;
    }
    if h > max_h {
        h = max_h;
        w = (f64::from(h) * aspect) as i32;
    }
    (w - (w % 2), h - (h % 2))
}

/// Round dimensions down to multiples of 16 for `force_aligned_resolution`: encoder
/// macroblock alignment, refusing to shrink either side below 16, in which case the
/// originals come back unchanged.
pub fn align_dims_16(w: i32, h: i32) -> (i32, i32) {
    let (aw, ah) = (w - (w % 16), h - (h % 16));
    if aw >= 16 && ah >= 16 {
        (aw, ah)
    } else {
        (w, h)
    }
}

/// Parse a client resize request `WxH`, capped to the 8K ceiling a client may drive the
/// server to and rounded down to even (YUV 4:2:0 chroma alignment); `None` when
/// malformed or non-positive.
pub fn parse_resize_dims(res_str: &str) -> Option<(i32, i32)> {
    let (w, h) = res_str.split_once('x')?;
    let w: i64 = w.trim().parse().ok()?;
    let h: i64 = h.trim().parse().ok()?;
    let (w, h) = (w.min(7680) & !1, h.min(4320) & !1);
    if w <= 0 || h <= 0 {
        return None;
    }
    Some((w as i32, h as i32))
}

/// Dead-zone gap in pixels between the user displays' bounding box and the reserved headless agent
/// output, preventing a user pointer confined to user CRTCs from crossing onto the agent monitor.
pub const AGENT_SCREEN_DEAD_ZONE: i32 = 8;

/// Horizontal anchor past the 8K (`7680`) single-display ceiling plus the dead zone (`7688`),
/// so single-display and `<= 7680`-wide multi-display resizes never move `screen_2`.
pub const AGENT_SCREEN_ANCHOR_X: i32 = 7680 + AGENT_SCREEN_DEAD_ZONE;

/// Maximum X11 root framebuffer dimension when placing the reserved agent screen.
pub const AGENT_SCREEN_MAX_ROOT: i32 = 16_384;

/// Synthetic display id representing the reserved agent output in `window_moves`.
pub use selkies_rtc::signaling::AGENT_DISPLAY_ID;

/// Parse `--agent-screen` (`WxH`, rounded down to even, capped at [`AGENT_SCREEN_MAX_ROOT`]);
/// `None` when empty, disabled, or malformed.
pub fn parse_agent_screen_dims(raw: &str) -> Option<(i32, i32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (w, h) = lower.split_once('x')?;
    let w: i64 = w.trim().parse().ok()?;
    let h: i64 = h.trim().parse().ok()?;
    let max_root = i64::from(AGENT_SCREEN_MAX_ROOT);
    let (w, h) = (w.min(max_root) & !1, h.min(max_root) & !1);
    if w < 2 || h < 2 {
        return None;
    }
    Some((w as i32, h as i32))
}

/// Validate a raw `_SELKIES_AGENT_SCREEN` `CARDINAL[4]` property `[x, y, w, h]` against the
/// display's current framebuffer bounds `(screen_w, screen_h)`.
pub fn validate_agent_screen_prop(vals: &[u32], screen_w: i32, screen_h: i32) -> Option<Rect> {
    if vals.len() < 4 || screen_w <= 0 || screen_h <= 0 {
        return None;
    }
    let x = i32::try_from(vals[0]).ok()?;
    let y = i32::try_from(vals[1]).ok()?;
    let w = i32::try_from(vals[2]).ok()?;
    let h = i32::try_from(vals[3]).ok()?;
    if x < 0
        || y < 0
        || w < 2
        || h < 2
        || x.saturating_add(w) > screen_w
        || y.saturating_add(h) > screen_h
    {
        return None;
    }
    Some((x, y, w, h))
}

/// Choose the dedicated pluggable RandR output for `--agent-screen`: prefer `"screen_2"` so
/// `"screen_1"` remains free for `#display2` and `"screen_3"` stays spare, falling back to the
/// last pluggable output when `"screen_2"` is absent.
pub fn select_agent_output(pluggable: &[(u32, String)]) -> Option<u32> {
    pluggable
        .iter()
        .find(|(_, name)| name == "screen_2")
        .or_else(|| pluggable.last())
        .map(|(id, _)| *id)
}

/// Compute the non-moving rectangle `(ax, ay, aw, ah)` for the reserved agent screen and the
/// required X11 root dimensions `(root_w, root_h)` given the user displays' bounding box
/// `(user_w, user_h)` and requested agent size `(agent_w, agent_h)`.
///
/// Anchors the agent screen horizontally past the 8K single-display ceiling at
/// `((7680 + 8).max(user_w + 8), 0)` = `(7688, 0)` for `user_w <= 7680`, so single-display and
/// `<= 7680`-wide multi-display resizes never move `screen_2` or its windows. Rounds root width up
/// to an 8-pixel boundary, sets `root_h = user_h.max(ah)`, and caps root dimensions within
/// `16384x16384` and `most`, the largest root the X server takes. One that ends sooner than the
/// anchor allows has the agent screen at its right end, where it does not move either.
pub fn compute_agent_screen_placement(
    user_w: i32,
    user_h: i32,
    agent_w: i32,
    agent_h: i32,
    most: (i32, i32),
) -> Option<(Rect, (i32, i32))> {
    if user_w <= 0 || user_h <= 0 || agent_w <= 0 || agent_h <= 0 {
        return None;
    }
    let (aw, ah) = (agent_w & !1, agent_h & !1);
    if aw < 2 || ah < 2 {
        return None;
    }
    let max_root_w = AGENT_SCREEN_MAX_ROOT.min(most.0) & !7;
    let max_root_h = AGENT_SCREEN_MAX_ROOT.min(most.1);
    let anchor = AGENT_SCREEN_ANCHOR_X.min((max_root_w - aw) & !7);
    let ax = anchor.max(user_w.saturating_add(AGENT_SCREEN_DEAD_ZONE));
    let ay = 0;
    let root_w = (i64::from(ax) + i64::from(aw) + 7) & !7;
    let root_h = user_h.max(ah);
    if root_w > i64::from(max_root_w) || root_h > max_root_h {
        return None;
    }
    Some(((ax, ay, aw, ah), (root_w as i32, root_h)))
}

/// Subtract `cover` intervals `[start, end)` from `[a, b)`, returning remaining non-empty spans.
fn subtract_spans(a: i32, b: i32, covers: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut spans = vec![(a, b)];
    for &(ca, cb) in covers {
        if cb <= ca {
            continue;
        }
        let mut next = Vec::with_capacity(spans.len());
        for (sa, sb) in spans {
            if cb <= sa || ca >= sb {
                next.push((sa, sb));
            } else {
                if sa < ca {
                    next.push((sa, ca));
                }
                if cb < sb {
                    next.push((cb, sb));
                }
            }
        }
        spans = next;
    }
    spans
}

/// Outer-edge XFixes pointer barriers `(x1, y1, x2, y2, dir_mask)` confining the pointer to
/// `user_rects` without blocking movement across shared internal edges between user displays.
///
/// `dir_mask` bits match XFixes `BarrierDirections` (permitted crossing directions): `1` = `+X`
/// (left outer edge, blocks `-X`), `2` = `+Y` (top outer edge, blocks `-Y`), `4` = `-X` (right
/// outer edge, blocks `+X`), `8` = `-Y` (bottom outer edge, blocks `+Y`).
pub fn outer_edge_barriers(user_rects: &[Rect]) -> Vec<(i32, i32, i32, i32, u8)> {
    let mut unique: Vec<Rect> = Vec::with_capacity(user_rects.len());
    for &r in user_rects {
        if r.2 > 0 && r.3 > 0 && !unique.contains(&r) {
            unique.push(r);
        }
    }
    let mut barriers = Vec::new();
    for (i, &(rx, ry, rw, rh)) in unique.iter().enumerate() {
        let (rx2, ry2) = (rx + rw, ry + rh);
        let mut left_cov = Vec::new();
        let mut right_cov = Vec::new();
        let mut top_cov = Vec::new();
        let mut bottom_cov = Vec::new();
        for (j, &(ox, oy, ow, oh)) in unique.iter().enumerate() {
            if i == j {
                continue;
            }
            let (ox2, oy2) = (ox + ow, oy + oh);
            if ox < rx && ox2 >= rx {
                left_cov.push((oy, oy2));
            }
            if ox <= rx2 && ox2 > rx2 {
                right_cov.push((oy, oy2));
            }
            if oy < ry && oy2 >= ry {
                top_cov.push((ox, ox2));
            }
            if oy <= ry2 && oy2 > ry2 {
                bottom_cov.push((ox, ox2));
            }
        }
        for (y1, y2) in subtract_spans(ry, ry2, &left_cov) {
            barriers.push((rx, y1, rx, y2, 1));
        }
        for (y1, y2) in subtract_spans(ry, ry2, &right_cov) {
            barriers.push((rx2, y1, rx2, y2, 4));
        }
        for (x1, x2) in subtract_spans(rx, rx2, &top_cov) {
            barriers.push((x1, ry, x2, ry, 2));
        }
        for (x1, x2) in subtract_spans(rx, rx2, &bottom_cov) {
            barriers.push((x1, ry2, x2, ry2, 8));
        }
    }
    barriers
}

/// Recover the primary display's bounding size from a full X11 `root` size when `agent` is active
/// and no per-CRTC query is available.
pub fn crop_root_for_agent_screen(root: (i32, i32), agent: Option<Rect>) -> (i32, i32) {
    match agent {
        Some((ax, ..)) if ax > AGENT_SCREEN_DEAD_ZONE && root.0 >= ax => {
            (ax - AGENT_SCREEN_DEAD_ZONE, root.1)
        }
        _ => root,
    }
}

/// Cursor pixel size scaled from its 96-DPI base; both transports derive the X cursor
/// size from the desktop DPI with this.
pub fn cursor_size_for_dpi(dpi: f64, base_size: i32) -> i32 {
    ((dpi / 96.0 * f64::from(base_size)).round() as i32).max(1)
}

/// What a secondary display's DPI sync is refused with on X11.
pub const DPI_FOLLOWS_PRIMARY: &str = "the desktop DPI follows the primary display";

/// Why no page's DPI sync reaches the desktop, where none does: the operator set the density, or the
/// desktop is Windows', whose user sets it for each monitor and which gives a program no way to.
pub fn dpi_fixed() -> Option<&'static str> {
    if cfg!(windows) {
        Some("Windows' own settings scale each monitor")
    } else if crate::settings::settings().was_provided("scaling_dpi") {
        Some("scaling_dpi is operator-overridden")
    } else {
        None
    }
}

/// Whether a DPI sync from `display_id` reaches the desktop.
///
/// On X11 one desktop carries one DPI and the primary display's page owns it; a
/// secondary's has to stop, or two windows on screens of different densities rescale the
/// whole session at every restore. On Wayland each display's screen carries its own
/// scale, so the verb passes with the display that sent it.
pub fn accepts_dpi_sync(is_wayland: bool, display_id: &str) -> bool {
    is_wayland || display_id == PRIMARY_DISPLAY
}

/// The extended desktop of a primary and the other displays, as both transports lay it out: a
/// lone one that asks to be a `duplicate` lies over the primary, which it mirrors, so that the
/// desktop does not grow; any others stand around it ([`surrounding_layout`], whose arguments and
/// result these are), a `duplicate` among several to the right.
pub fn extended_layout(
    primary_wh: (i32, i32),
    others: &[(String, (i32, i32), String)],
) -> (Layouts, i32, i32) {
    match others {
        [(id, _, side)] if side == "duplicate" => {
            let (w, h) = primary_wh;
            let over = Layout::new(0, 0, w, h);
            let ids = [PRIMARY_DISPLAY.to_string(), id.clone()];
            (ids.into_iter().map(|id| (id, over)).collect(), w, h)
        }
        _ => surrounding_layout(primary_wh, others),
    }
}

/// Whether a display of a layout mirrors the primary.
pub fn is_duplicate_layout(layouts: &Layouts) -> bool {
    layouts.get(PRIMARY_DISPLAY).is_some_and(|primary| {
        layouts
            .iter()
            .any(|(id, layout)| id != PRIMARY_DISPLAY && layout == primary)
    })
}

/// Lay the other displays out around the primary, with the layout's corner at the origin: the one
/// placement model of both transports and every backend, so a display looks identical over any.
///
/// Each display starts at its side of the primary, level with the primary's origin, and moves
/// outward past every display placed before it that it would overlap. Those of one side so stand
/// in a row, and a wide display below clears a tall one to the right: a compositor refuses an
/// output that overlaps another, and a framebuffer would show both the same pixels.
///
/// # Arguments
/// * `primary_wh` - The primary's size.
/// * `others` - Each other display's id, size, and side (`left`, `up`, `down`, else the right),
///   in the order they are placed.
///
/// # Returns
/// The layout and its extent, the width rounded up to a multiple of 8 (xrandr framebuffer
/// alignment).
fn surrounding_layout(
    primary_wh: (i32, i32),
    others: &[(String, (i32, i32), String)],
) -> (Layouts, i32, i32) {
    let (p_w, p_h) = primary_wh;
    let mut layouts = Layouts::new();
    layouts.insert(PRIMARY_DISPLAY.into(), Layout::new(0, 0, p_w, p_h));
    for (id, (w, h), side) in others {
        let (w, h) = (*w, *h);
        let mut at = match side.as_str() {
            "left" => Layout::new(-w, 0, w, h),
            "up" => Layout::new(0, -h, w, h),
            "down" => Layout::new(0, p_h, w, h),
            _ => Layout::new(p_w, 0, w, h),
        };
        while let Some(placed) = layouts.values().find(|placed| placed.overlaps(&at)) {
            match side.as_str() {
                "left" => at.x = placed.x - w,
                "up" => at.y = placed.y - h,
                "down" => at.y = placed.y + placed.h,
                _ => at.x = placed.x + placed.w,
            }
        }
        layouts.insert(id.clone(), at);
    }
    let left = layouts.values().map(|l| l.x).min().unwrap_or(0);
    let top = layouts.values().map(|l| l.y).min().unwrap_or(0);
    for layout in layouts.values_mut() {
        layout.x -= left;
        layout.y -= top;
    }
    let (total_w, total_h) = layout_extent(&layouts);
    (layouts, (total_w + 7) & !7, total_h)
}

/// Move the displays of `layouts` together so that the primary lies at the origin, where Windows has
/// it whatever stands left of it or above it: those have negative places there.
#[cfg(any(windows, test))]
pub fn count_from_primary(layouts: &mut Layouts) {
    let Some(primary) = layouts.get(PRIMARY_DISPLAY).copied() else {
        return;
    };
    for layout in layouts.values_mut() {
        layout.x -= primary.x;
        layout.y -= primary.y;
    }
}

/// Layouts as the log states them, a literal the suites read back: `{'primary': {'x': 0, 'y': 0,
/// 'w': 1280, 'h': 720}}`.
pub fn layouts_literal(layouts: &Layouts) -> String {
    let rects: Vec<String> = layouts
        .iter()
        .map(|(id, l)| {
            format!(
                "'{id}': {{'x': {}, 'y': {}, 'w': {}, 'h': {}}}",
                l.x, l.y, l.w, l.h
            )
        })
        .collect();
    format!("{{{}}}", rects.join(", "))
}

/// Size of the region the laid-out displays cover together: the furthest right and
/// bottom edge over all entries, either 0 when nothing bounds that axis.
pub fn layout_extent(layouts: &Layouts) -> (i32, i32) {
    layouts
        .values()
        .fold((0, 0), |(w, h), l| (w.max(l.x + l.w), h.max(l.y + l.h)))
}

/// The width and the height the laid-out displays span together. A host's monitor left of the
/// primary or above it has a negative place, which the furthest edges alone leave out.
fn layout_span(layouts: &Layouts) -> (i32, i32) {
    let left = layouts.values().map(|l| l.x).min().unwrap_or(0);
    let top = layouts.values().map(|l| l.y).min().unwrap_or(0);
    let (right, bottom) = layout_extent(layouts);
    (right - left.min(0), bottom - top.min(0))
}

/// Guard the extended-desktop layout against auto-resize feedback.
///
/// After the extend, a maximized primary client reports the full extended screen;
/// re-cropping the primary to that would span both monitors and grow the framebuffer
/// without bound. When the primary's reported size fills the current extended screen
/// along an axis one of the other displays' `sides` extends, the established primary-monitor
/// size is kept instead.
pub fn clamp_primary_feedback<'a>(
    primary_wh: (i32, i32),
    layouts: Option<&Layouts>,
    sides: impl IntoIterator<Item = &'a str>,
) -> (i32, i32) {
    let Some(prev) = layouts.and_then(|l| l.get(PRIMARY_DISPLAY)) else {
        return primary_wh;
    };
    let (p_w, p_h) = primary_wh;
    let (cur_w, cur_h) = layout_span(layouts.unwrap_or(&Layouts::new()));
    let (mut sideways, mut stacked) = (false, false);
    for side in sides {
        sideways |= matches!(side, "right" | "left");
        stacked |= matches!(side, "up" | "down");
    }
    if (sideways && p_w >= cur_w) || (stacked && p_h >= cur_h) {
        return (prev.w, prev.h);
    }
    primary_wh
}

/// What fitting a layout to the realized root changed: `dropped` displays are gone from
/// the layout, `clamped` ones kept a smaller rectangle, and `reanchored` means the primary
/// moved back to the origin (which voids the arrangement, so every secondary is dropped).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RealizedFit {
    pub dropped: Vec<String>,
    pub reanchored: bool,
    pub clamped: Vec<String>,
}

/// Fit `layouts` to the root the server actually realized, in place.
///
/// The X server, not the request, is the authority on the realized geometry: a driver can
/// reject the mode or framebuffer size and leave the root at its old dimensions, and a
/// capture region outside the root fails or grabs garbage while a pointer warp cannot
/// reach it. Rectangles are clamped inside the root; a primary that no longer fits at its
/// offset is re-anchored at the origin, which voids the arrangement and drops every
/// secondary with it. Callers own the side effects the result implies: stopping captures,
/// telling the client, and re-swapping the logical monitors.
pub fn reconcile_realized_layout(
    layouts: &mut Layouts,
    realized_w: i32,
    realized_h: i32,
) -> RealizedFit {
    let reanchored = layouts.get(PRIMARY_DISPLAY).is_some_and(|p| {
        (p.x > 0 && p.x + p.w > realized_w) || (p.y > 0 && p.y + p.h > realized_h)
    });
    if reanchored && let Some(p) = layouts.get_mut(PRIMARY_DISPLAY) {
        p.x = 0;
        p.y = 0;
    }
    let mut fit = RealizedFit {
        reanchored,
        ..RealizedFit::default()
    };
    let ids: Vec<_> = layouts.keys().cloned().collect();
    for did in ids {
        let layout = layouts[&did];
        if did != PRIMARY_DISPLAY
            && (reanchored || layout.x >= realized_w || layout.y >= realized_h)
        {
            layouts.remove(&did);
            fit.dropped.push(did);
            continue;
        }
        let fit_w = (layout.w.min(realized_w - layout.x) & !1).max(2);
        let fit_h = (layout.h.min(realized_h - layout.y) & !1).max(2);
        if (fit_w, fit_h) != (layout.w, layout.h) {
            let entry = layouts.get_mut(&did).expect("display present");
            entry.w = fit_w;
            entry.h = fit_h;
            fit.clamped.push(did);
        }
    }
    fit
}

/// The display whose rectangle holds `(cx, cy)`.
fn display_holding(rects: &BTreeMap<String, Rect>, cx: i32, cy: i32) -> Option<&str> {
    rects
        .iter()
        .find(|(_, r)| {
            let (bx, by, bw, bh) = **r;
            bx <= cx && cx < bx + bw && by <= cy && cy < by + bh
        })
        .map(|(did, _)| did.as_str())
}

/// Where each window goes when the displays move from `before` to `after`.
///
/// A window belongs to the display whose old rectangle holds its center. One whose display
/// moved goes with it, by the display's own move, so it keeps its place on that screen;
/// one whose display is gone goes onto the primary, at the same place within it. Either
/// is brought inside its new screen where it would poke out of it, so no title bar ends
/// up beyond an edge. A window on no display, or on one that stayed, keeps its place.
///
/// `windows` are `(window, x, y, w, h)` in root coordinates; the result is `(window, x,
/// y)` for every window that moves.
pub fn window_moves<W: Clone>(
    windows: &[(W, i32, i32, i32, i32)],
    before: &BTreeMap<String, Rect>,
    after: &BTreeMap<String, Rect>,
) -> Vec<(W, i32, i32)> {
    let primary = after.get(PRIMARY_DISPLAY);
    let mut moves = Vec::new();
    for (win, x, y, w, h) in windows {
        let (cx, cy) = (x + w / 2, y + h / 2);
        let Some(home) = display_holding(before, cx, cy) else {
            continue;
        };
        let old = before[home];
        let Some(new) = after.get(home).or(primary) else {
            continue;
        };
        let nx = (x + new.0 - old.0).clamp(new.0, new.0 + (new.2 - w).max(0));
        let ny = (y + new.1 - old.1).clamp(new.1, new.1 + (new.3 - h).max(0));
        if (nx, ny) != (*x, *y) {
            moves.push((win.clone(), nx, ny));
        }
    }
    moves
}

/// The arrangement to publish ahead of `layouts`, where it both moves the primary and
/// adds a display.
///
/// A desktop takes in a new screen at once and a moved one later: Qt announces an added
/// screen synchronously and a changed geometry through its event queue, so whatever reacts
/// to the new screen still holds the primary's old rectangle. plasmashell drops a primary
/// that a new display covers as redundant, takes it back a moment later, and its desktop
/// view never follows its screen again. Moving the primary first, on its own, gives every
/// desktop a pass in which nothing is added, and a display arriving beside a primary that
/// is already in place is an ordinary hotplug. Removing a display needs no such step.
///
/// `primary_at` is where the primary's CRTC is now (`None` when it is off) and `live` the
/// secondary displays that are outputs now. Returns the displays already live at their
/// new rectangles, or `None` when the layout adds nothing or leaves the primary where it
/// is.
pub fn output_layout_stage(
    primary_at: Option<(i32, i32)>,
    live: &[String],
    layouts: &Layouts,
) -> Option<Layouts> {
    let new = layouts.get(PRIMARY_DISPLAY)?;
    let primary_at = primary_at?;
    let is_live = |did: &str| did == PRIMARY_DISPLAY || live.iter().any(|l| l == did);
    if layouts.keys().all(|did| is_live(did)) || primary_at == (new.x, new.y) {
        return None;
    }
    Some(
        layouts
            .iter()
            .filter(|(did, _)| is_live(did))
            .map(|(d, l)| (d.clone(), *l))
            .collect(),
    )
}

/// A monitor by the name of its display, and where on the desktop its upper left corner is.
#[cfg(any(windows, test))]
pub(crate) type Placed = (String, (i32, i32));

/// The monitors a host has of its own, looked at from time to time, and whether one that was made
/// for a page is gone: while Windows arranges the displays anew a monitor may be missing for a
/// moment, so what a look finds counts once the next one finds the same.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct MonitorWatch {
    known: Option<Vec<Placed>>,
    last: Vec<Placed>,
    /// Looks in a row that missed a page's monitor.
    missed: u32,
}

#[cfg(any(windows, test))]
impl MonitorWatch {
    /// Take in the monitors a look found, in the order that says which display each is, and whether
    /// it `misses` a page's. Whether one of them came, went, or has another turn or place since the
    /// first look, or since the last time this was so, or a page's went. None at all is a desktop
    /// that is not shown, and says nothing.
    pub(crate) fn changed(&mut self, monitors: Vec<Placed>, misses: bool) -> bool {
        self.missed = if misses { self.missed + 1 } else { 0 };
        let settled = !monitors.is_empty() && monitors == self.last;
        self.last = monitors;
        let moved = settled && {
            let before = self.known.replace(self.last.clone());
            before.is_some_and(|before| before != self.last)
        };
        moved || self.missed == 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Layout {
        Layout::new(x, y, w, h)
    }

    fn layouts(entries: &[(&str, Layout)]) -> Layouts {
        entries.iter().map(|(d, l)| (d.to_string(), *l)).collect()
    }

    /// The monitors of a look, each by its name and place.
    type Monitors<'a> = &'a [(&'a str, (i32, i32))];

    fn look(watch: &mut MonitorWatch, monitors: Monitors) -> bool {
        let placed = |(name, at): &(&str, (i32, i32))| (name.to_string(), *at);
        watch.changed(monitors.iter().map(placed).collect(), false)
    }

    #[test]
    fn a_pages_monitor_that_is_gone_is_told_once_and_a_gap_is_not() {
        let mut watch = MonitorWatch::default();
        // With no monitor of the host's own the other looks find none.
        let mut misses = |misses| watch.changed(Vec::new(), misses);
        assert!(!misses(false) && !misses(true) && !misses(false), "a gap");
        assert!(!misses(true) && misses(true) && !misses(true), "it is gone");
        assert!(!misses(false), "it was made again");
        assert!(!misses(true) && misses(true), "and is gone again");
    }

    #[test]
    fn a_monitor_that_came_or_went_is_told_once_and_a_gap_is_not() {
        let mut watch = MonitorWatch::default();
        let mut looks = |monitors: Monitors| look(&mut watch, monitors);
        let two: Monitors = &[("A", (0, 0)), ("B", (1920, 0))];
        let one = &two[..1];
        assert!(!looks(two) && !looks(two), "what was there at first");
        assert!(!looks(one) && !looks(two) && !looks(two), "a gap");
        assert!(!looks(&[]) && !looks(&[]) && !looks(two) && !looks(two));
        assert!(!looks(one) && looks(one) && !looks(one), "one went");
        assert!(!looks(two) && looks(two) && !looks(two), "and came back");
    }

    #[test]
    fn another_primary_display_or_another_place_is_told_once() {
        let mut watch = MonitorWatch::default();
        let mut looks = |monitors: Monitors| look(&mut watch, monitors);
        let first: Monitors = &[("A", (0, 0)), ("B", (1920, 0))];
        assert!(!looks(first) && !looks(first));
        let swapped: Monitors = &[("B", (0, 0)), ("A", (-1920, 0))];
        assert!(!looks(swapped) && looks(swapped), "B is the primary");
        assert!(!looks(swapped) && !looks(swapped));
        let right: Monitors = &[("B", (0, 0)), ("A", (1024, 0))];
        assert!(!looks(right) && looks(right), "A is on the other side");
        assert!(!looks(right) && !looks(right));
        assert!(
            !looks(swapped) && !looks(right) && !looks(right),
            "a moment"
        );
        let above: Monitors = &[("B", (0, 0)), ("A", (1024, -768))];
        assert!(!looks(above) && looks(above), "A is over B");
        assert!(!looks(above) && !looks(above));
    }

    #[test]
    fn fits_inside_bounds_untouched() {
        assert_eq!(fit_res(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit_res(1279, 721, 1920, 1080), (1279, 721));
        assert_eq!(fit_res(1920, 1080, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn fits_scale_keeping_aspect() {
        assert_eq!(fit_res(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(fit_res(1920, 1080, 1280, 1280), (1280, 720));
        assert_eq!(fit_res(1000, 2000, 1920, 1080), (540, 1080));
        assert_eq!(fit_res(4000, 1000, 1920, 900), (1920, 480));
        let (w, h) = fit_res(4000, 3000, 1920, 1200);
        assert_eq!((w, h), (1600, 1200));
        assert!(((f64::from(w) / f64::from(h)) - 4000.0 / 3000.0).abs() < 0.001);
        assert_eq!(fit_res(1000, 1001, 999, 1000), (998, 998));
    }

    #[test]
    fn aligns_to_macroblocks() {
        assert_eq!(align_dims_16(1920, 1080), (1920, 1072));
        assert_eq!(align_dims_16(1920, 1088), (1920, 1088));
        assert_eq!(align_dims_16(16, 16), (16, 16));
        assert_eq!(align_dims_16(15, 300), (15, 300));
        assert_eq!(align_dims_16(1920, 15), (1920, 15));
    }

    #[test]
    fn parses_resize_requests() {
        assert_eq!(parse_resize_dims("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_resize_dims("1921x1081"), Some((1920, 1080)));
        assert_eq!(parse_resize_dims("9000x9000"), Some((7680, 4320)));
        assert_eq!(parse_resize_dims("0x100"), None);
        assert_eq!(parse_resize_dims("axb"), None);
        assert_eq!(parse_resize_dims("1920"), None);
    }

    #[test]
    fn one_display_goes_to_its_side() {
        let primary = (1000, 700);
        let secondary = (900, 600);
        let beside = |side: &str| {
            let other = ("secondary".to_string(), secondary, side.to_string());
            surrounding_layout(primary, &[other])
        };
        let cases: [(&str, Layouts); 4] = [
            (
                "right",
                layouts(&[
                    ("primary", rect(0, 0, 1000, 700)),
                    ("secondary", rect(1000, 0, 900, 600)),
                ]),
            ),
            (
                "left",
                layouts(&[
                    ("secondary", rect(0, 0, 900, 600)),
                    ("primary", rect(900, 0, 1000, 700)),
                ]),
            ),
            (
                "up",
                layouts(&[
                    ("secondary", rect(0, 0, 900, 600)),
                    ("primary", rect(0, 600, 1000, 700)),
                ]),
            ),
            (
                "down",
                layouts(&[
                    ("primary", rect(0, 0, 1000, 700)),
                    ("secondary", rect(0, 700, 900, 600)),
                ]),
            ),
        ];
        for (position, want) in &cases {
            let (got, total_w, total_h) = beside(position);
            assert_eq!(&got, want, "{position}");
            let side_by_side = matches!(*position, "left" | "right");
            assert!(
                total_w >= if side_by_side { 1900 } else { 1000 },
                "{position}"
            );
            assert!(
                total_h >= if side_by_side { 700 } else { 1300 },
                "{position}"
            );
        }
        let (got, _, _) = beside("sideways");
        assert_eq!(got["secondary"].x, 1000);
        assert_eq!(got["primary"].x, 0);
        let (_, total_w, total_h) = beside("right");
        assert_eq!((total_w, total_h), (1904, 700));
        let (_, stacked_w, stacked_h) = beside("down");
        assert_eq!((stacked_w, stacked_h), (1000, 1300));
    }

    #[test]
    fn the_primary_is_where_windows_has_it() {
        for (side, primary, other) in [
            ("right", rect(0, 0, 1280, 720), rect(1280, 0, 800, 600)),
            ("left", rect(0, 0, 1280, 720), rect(-800, 0, 800, 600)),
            ("up", rect(0, 0, 1280, 720), rect(0, -600, 800, 600)),
            ("down", rect(0, 0, 1280, 720), rect(0, 720, 800, 600)),
        ] {
            let beside = ("display2".to_string(), (800, 600), side.to_string());
            let (mut l, _, _) = extended_layout((1280, 720), &[beside]);
            count_from_primary(&mut l);
            assert_eq!((l["primary"], l["display2"]), (primary, other), "{side}");
        }
        for (side, wider, whole) in [
            ("left", (1600, 720), (2080, 720)),
            ("up", (1280, 900), (1280, 1320)),
        ] {
            let beside = ("display2".to_string(), (800, 600), side.to_string());
            let (mut l, _, _) = extended_layout((1280, 720), &[beside]);
            count_from_primary(&mut l);
            assert_eq!(clamp_primary_feedback(wider, Some(&l), [side]), wider);
            let kept = clamp_primary_feedback(whole, Some(&l), [side]);
            assert_eq!(
                kept,
                (1280, 720),
                "the whole desktop is no size of a page's"
            );
        }
        let alone = layouts(&[("display2", rect(5, 6, 800, 600))]);
        let mut l = alone.clone();
        count_from_primary(&mut l);
        assert_eq!(l, alone, "no primary to count from");
    }

    #[test]
    fn a_duplicate_mirrors_the_primary() {
        let other = ("display2".to_string(), (800, 600), "duplicate".to_string());
        let (l, w, h) = extended_layout((1280, 720), &[other]);
        assert_eq!((w, h), (1280, 720));
        assert_eq!(l["primary"], rect(0, 0, 1280, 720));
        assert_eq!(l["display2"], l["primary"]);
        assert!(is_duplicate_layout(&l));
        let extended = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("display2", rect(1280, 0, 800, 600)),
        ]);
        assert!(!is_duplicate_layout(&extended));
        assert!(!is_duplicate_layout(&Layouts::new()));
    }

    #[test]
    fn several_displays_surround_the_primary() {
        let at = |id: &str, w: i32, h: i32, side: &str| (id.to_string(), (w, h), side.to_string());
        let (l, w, h) = surrounding_layout(
            (1280, 720),
            &[
                at("display2", 800, 600, "right"),
                at("display3", 640, 480, "right"),
                at("display4", 1024, 768, "left"),
                at("display5", 300, 200, "up"),
                at("display6", 400, 100, "down"),
            ],
        );
        assert_eq!(l["primary"], rect(1024, 200, 1280, 720));
        assert_eq!(l["display2"], rect(2304, 200, 800, 600));
        assert_eq!(l["display3"], rect(3104, 200, 640, 480));
        assert_eq!(l["display4"], rect(0, 200, 1024, 768));
        assert_eq!(l["display5"], rect(1024, 0, 300, 200));
        assert_eq!(l["display6"], rect(1024, 920, 400, 100));
        assert_eq!((w, h), (3744, 1020));
    }

    #[test]
    fn no_displays_overlap_whatever_their_sides_and_sizes() {
        let sides = ["right", "left", "up", "down"];
        let sizes = [(1920, 1080), (800, 600), (600, 1600)];
        for case in 0..(4 * 3_usize).pow(3) {
            let others: Vec<(String, (i32, i32), String)> = (0..3_u32)
                .map(|n| {
                    let pick = case / 12_usize.pow(n) % 12;
                    let side = sides[pick % 4].to_string();
                    (format!("display{}", n + 2), sizes[pick / 4], side)
                })
                .collect();
            let (l, w, h) = surrounding_layout((1280, 720), &others);
            let placed: Vec<Layout> = l.values().copied().collect();
            for (at, one) in placed.iter().enumerate() {
                assert!(one.x >= 0 && one.y >= 0, "{others:?}");
                assert!(one.x + one.w <= w && one.y + one.h <= h, "{others:?}");
                assert!(
                    placed[at + 1..].iter().all(|other| !one.overlaps(other)),
                    "{others:?}: {l:?}"
                );
            }
        }
    }

    #[test]
    fn a_wide_display_below_clears_a_tall_one_to_the_right() {
        let at = |id: &str, side: &str| (id.to_string(), (1920, 1080), side.to_string());
        let (l, w, h) = surrounding_layout(
            (1280, 720),
            &[at("display2", "right"), at("display3", "down")],
        );
        assert_eq!(l["display2"], rect(1280, 0, 1920, 1080));
        assert_eq!(l["display3"], rect(0, 1080, 1920, 1080));
        assert_eq!((w, h), (3200, 2160));
    }

    #[test]
    fn extent_and_feedback_clamp() {
        let l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(1280, 0, 800, 600)),
        ]);
        assert_eq!(layout_extent(&l), (2080, 720));
        assert_eq!(layout_extent(&Layouts::new()), (0, 0));
        assert_eq!(
            clamp_primary_feedback((2080, 720), Some(&l), ["right"]),
            (1280, 720)
        );
        assert_eq!(
            clamp_primary_feedback((1000, 720), Some(&l), ["right"]),
            (1000, 720)
        );
        assert_eq!(
            clamp_primary_feedback((2080, 720), None, ["right"]),
            (2080, 720)
        );
        assert_eq!(
            clamp_primary_feedback((1280, 720), Some(&l), ["down"]),
            (1280, 720)
        );
    }

    #[test]
    fn stage_added_beside_moving_primary() {
        let left = layouts(&[
            ("display2", rect(0, 0, 2560, 1334)),
            ("primary", rect(2560, 0, 2560, 1280)),
        ]);
        assert_eq!(
            output_layout_stage(Some((0, 0)), &[], &left),
            Some(layouts(&[("primary", rect(2560, 0, 2560, 1280))]))
        );
        let right = layouts(&[
            ("primary", rect(0, 0, 2560, 1280)),
            ("display2", rect(2560, 0, 1920, 1046)),
        ]);
        assert_eq!(output_layout_stage(Some((0, 0)), &[], &right), None);
        assert_eq!(
            output_layout_stage(Some((0, 0)), &["display2".into()], &left),
            None
        );
        let removed = layouts(&[("primary", rect(0, 0, 2560, 1280))]);
        assert_eq!(
            output_layout_stage(Some((2560, 0)), &["display2".into()], &removed),
            None
        );
        assert_eq!(output_layout_stage(None, &[], &left), None);
        let three = layouts(&[
            ("primary", rect(1920, 0, 2560, 1280)),
            ("display3", rect(4480, 0, 1920, 1046)),
            ("display2", rect(0, 0, 1920, 1046)),
        ]);
        assert_eq!(
            output_layout_stage(Some((0, 0)), &["display3".into()], &three),
            Some(layouts(&[
                ("primary", three["primary"]),
                ("display3", three["display3"])
            ]))
        );
    }

    const PRIMARY: Rect = (0, 0, 1280, 720);

    fn rects(entries: &[(&str, Rect)]) -> BTreeMap<String, Rect> {
        entries.iter().map(|(d, r)| (d.to_string(), *r)).collect()
    }

    #[test]
    fn windows_follow_their_displays() {
        let left = rects(&[
            ("display2", (0, 0, 1024, 768)),
            ("primary", (1024, 0, 1280, 720)),
        ]);
        let up = rects(&[
            ("display2", (0, 0, 1280, 720)),
            ("primary", (0, 720, 1280, 720)),
        ]);
        let right = rects(&[("primary", PRIMARY), ("display2", (1280, 0, 1024, 768))]);
        let only_primary = rects(&[("primary", PRIMARY)]);
        let plain = ("plain", 200, 150, 400, 300);
        assert_eq!(
            window_moves(&[plain], &only_primary, &left),
            vec![("plain", 1224, 150)]
        );
        assert_eq!(
            window_moves(&[plain], &only_primary, &up),
            vec![("plain", 200, 870)]
        );
        assert_eq!(window_moves(&[plain], &only_primary, &right), vec![]);
        let moved = ("plain", 1224, 150, 400, 300);
        assert_eq!(
            window_moves(&[moved], &left, &only_primary),
            vec![("plain", 200, 150)]
        );
        let mut shrunk = left.clone();
        shrunk.insert("display2".into(), (0, 0, 800, 600));
        assert_eq!(window_moves(&[moved], &left, &shrunk), vec![]);
        let home = ("home", 100, 100, 300, 200);
        assert_eq!(window_moves(&[home], &right, &only_primary), vec![]);
        let guest = ("guest", 1380, 100, 300, 200);
        assert_eq!(
            window_moves(&[guest], &right, &only_primary),
            vec![("guest", 100, 100)]
        );
        let far = ("far", 1280 + 800, 600, 300, 200);
        assert_eq!(
            window_moves(&[far], &right, &only_primary),
            vec![("far", 800, 520)]
        );
        let stray = ("stray", 5000, 5000, 100, 100);
        assert_eq!(window_moves(&[stray], &left, &only_primary), vec![]);
        let straddling = ("straddling", 900, 100, 400, 300);
        assert_eq!(
            window_moves(&[straddling], &left, &only_primary),
            vec![("straddling", 0, 100)]
        );
    }

    #[test]
    fn realized_root_fits_layout() {
        let mut l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(1280, 0, 800, 600)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 2080, 720);
        assert_eq!(fit, RealizedFit::default());
        assert_eq!(l["d2"], rect(1280, 0, 800, 600));

        let mut l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(1280, 0, 1280, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 1920, 720);
        assert!(fit.dropped.is_empty() && fit.clamped == ["d2"]);
        assert_eq!(l["d2"], rect(1280, 0, 640, 720));

        let mut l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(1280, 0, 800, 600)),
        ]);
        reconcile_realized_layout(&mut l, 1965, 720);
        assert_eq!(l["d2"].w, 684);

        let mut l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(1280, 0, 1280, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 1280, 720);
        assert!(fit.dropped == ["d2"] && !l.contains_key("d2"));

        let mut l = layouts(&[
            ("primary", rect(0, 0, 1280, 720)),
            ("d2", rect(0, 720, 1280, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 1280, 720);
        assert!(fit.dropped == ["d2"] && !l.contains_key("d2"));

        let mut l = layouts(&[
            ("primary", rect(1280, 0, 1280, 720)),
            ("d2", rect(0, 0, 1280, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 1280, 720);
        assert!(fit.reanchored && l["primary"].x == 0 && l["primary"].y == 0);
        assert!(fit.dropped == ["d2"] && !l.contains_key("d2"));

        let mut l = layouts(&[
            ("primary", rect(0, 900, 1280, 720)),
            ("d2", rect(0, 0, 1280, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 1280, 1000);
        assert!(fit.reanchored && fit.dropped == ["d2"]);

        let mut l = layouts(&[("primary", rect(0, 0, 1920, 1080))]);
        let fit = reconcile_realized_layout(&mut l, 1024, 768);
        assert!(fit.dropped.is_empty() && !fit.reanchored);
        assert_eq!(l["primary"], rect(0, 0, 1024, 768));

        let mut l = layouts(&[
            ("primary", rect(800, 0, 1280, 720)),
            ("d2", rect(0, 0, 800, 720)),
        ]);
        let fit = reconcile_realized_layout(&mut l, 2080, 720);
        assert!(!fit.reanchored && l["primary"].x == 800);

        let mut l = layouts(&[("primary", rect(0, 0, 1280, 720))]);
        reconcile_realized_layout(&mut l, 1, 1);
        assert!(l["primary"].w >= 2 && l["primary"].h >= 2);
    }

    #[test]
    fn cursor_size_scales_from_96() {
        assert_eq!(cursor_size_for_dpi(96.0, 32), 32);
        assert_eq!(cursor_size_for_dpi(192.0, 32), 64);
        assert_eq!(cursor_size_for_dpi(1.0, 1), 1);
    }

    #[test]
    fn dpi_sync_owner() {
        assert!(accepts_dpi_sync(false, "primary"));
        assert!(!accepts_dpi_sync(false, "display2"));
        assert!(accepts_dpi_sync(true, "display2"));
    }

    #[test]
    fn agent_screen_setting_and_parsing() {
        use crate::settings::Settings;
        use std::collections::HashMap;

        let default_s = Settings::parse(&[], &|_| None);
        assert_eq!(default_s.agent_screen(), "");
        assert!(!default_s.client_payload().contains_key("agent_screen"));
        assert_eq!(parse_agent_screen_dims(default_s.agent_screen()), None);

        let cli_s = Settings::parse(&["--agent-screen=1920x1080".into()], &|_| None);
        assert_eq!(cli_s.agent_screen(), "1920x1080");
        assert!(!cli_s.client_payload().contains_key("agent_screen"));
        assert_eq!(
            parse_agent_screen_dims(cli_s.agent_screen()),
            Some((1920, 1080))
        );

        let env_map: HashMap<String, String> =
            [("SELKIES_AGENT_SCREEN".into(), "1921X1081".into())]
                .into_iter()
                .collect();
        let env_s = Settings::parse(&[], &|k| env_map.get(k).cloned());
        assert_eq!(
            parse_agent_screen_dims(env_s.agent_screen()),
            Some((1920, 1080))
        );

        assert_eq!(parse_agent_screen_dims("   "), None);
        assert_eq!(parse_agent_screen_dims("off"), None);
        assert_eq!(parse_agent_screen_dims("0x1080"), None);
        assert_eq!(parse_agent_screen_dims("1x1"), None);
        assert_eq!(parse_agent_screen_dims("10000x6000"), Some((10000, 6000)));
        assert_eq!(
            parse_agent_screen_dims("99999x99999"),
            Some((AGENT_SCREEN_MAX_ROOT, AGENT_SCREEN_MAX_ROOT))
        );
    }

    #[test]
    fn agent_screen_prop_validation_enforces_bounds() {
        assert_eq!(
            validate_agent_screen_prop(&[1928, 1088, 1920, 1080], 3848, 2168),
            Some((1928, 1088, 1920, 1080))
        );
        assert_eq!(
            validate_agent_screen_prop(&[1928, 1088, 1920], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[u32::MAX, 0, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[0, u32::MAX, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[0, 0, 0, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[0, 0, 1, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[1929, 1088, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[1928, 1089, 1920, 1080], 3848, 2168),
            None
        );
        assert_eq!(
            validate_agent_screen_prop(&[i32::MAX as u32, 0, 100, 100], 3848, 2168),
            None
        );
    }

    #[test]
    fn agent_output_selection_prefers_screen_2() {
        let xvfb = vec![
            (10, "screen_1".into()),
            (20, "screen_2".into()),
            (30, "screen_3".into()),
        ];
        assert_eq!(select_agent_output(&xvfb), Some(20));

        let without_screen_2 = vec![(10, "DP-1".into()), (30, "DP-2".into())];
        assert_eq!(select_agent_output(&without_screen_2), Some(30));

        let empty: Vec<(u32, String)> = Vec::new();
        assert_eq!(select_agent_output(&empty), None);
    }

    #[test]
    fn agent_screen_anchored_placement_and_cap() {
        const MOST: (i32, i32) = (32767, 32767);
        assert_eq!(
            compute_agent_screen_placement(1920, 1080, 1920, 1080, MOST),
            Some(((7688, 0, 1920, 1080), (9608, 1080)))
        );
        assert_eq!(
            compute_agent_screen_placement(1600, 900, 1920, 1080, MOST),
            Some(((7688, 0, 1920, 1080), (9608, 1080)))
        );
        // Dual 2560x1404 + 1800x1080 -> anchored at (7688, 0) with 9488x1404 root.
        assert_eq!(
            compute_agent_screen_placement(5120, 1404, 1800, 1080, MOST),
            Some(((7688, 0, 1800, 1080), (9488, 1404)))
        );
        // Non-8-multiple total width rounds root width up to multiple of 8.
        assert_eq!(
            compute_agent_screen_placement(1366, 768, 1922, 1080, MOST),
            Some(((7688, 0, 1922, 1080), (9616, 1080)))
        );
        // User width past 7680 shifts agent horizontally past user_w + 8.
        assert_eq!(
            compute_agent_screen_placement(8000, 1080, 1920, 1080, MOST),
            Some(((8008, 0, 1920, 1080), (9928, 1080)))
        );
        // Clamped within 16384x16384 ceiling.
        assert_eq!(
            compute_agent_screen_placement(15000, 15500, 1920, 1080, MOST),
            None
        );
        assert_eq!(
            compute_agent_screen_placement(15000, 400, 1920, 1080, MOST),
            None
        );
        assert_eq!(
            compute_agent_screen_placement(16380, 1080, 1920, 1080, MOST),
            None
        );
        assert_eq!(
            compute_agent_screen_placement(1920, 16385, 1920, 1080, MOST),
            None
        );
        // A server that ends at 8192 has it at its right end, for as long as it fits there.
        for user_w in [1280, 1920, 6264] {
            assert_eq!(
                compute_agent_screen_placement(user_w, 1080, 1920, 1080, (8192, 8192)),
                Some(((6272, 0, 1920, 1080), (8192, 1080)))
            );
        }
        assert_eq!(
            compute_agent_screen_placement(6272, 1080, 1920, 1080, (8192, 8192)),
            None
        );
    }

    #[test]
    fn outer_edge_barriers_exclude_shared_internal_edges() {
        let single = outer_edge_barriers(&[(0, 0, 1920, 1080)]);
        assert_eq!(
            single,
            vec![
                (0, 0, 0, 1080, 1),
                (1920, 0, 1920, 1080, 4),
                (0, 0, 1920, 0, 2),
                (0, 1080, 1920, 1080, 8),
            ]
        );
        let dual = outer_edge_barriers(&[(0, 0, 1920, 1080), (1920, 0, 1280, 720)]);
        // Shared edge at x=1920, y=0..720 is excluded; only y=720..1080 remains on primary right.
        assert!(dual.contains(&(1920, 720, 1920, 1080, 4)));
        assert!(
            !dual
                .iter()
                .any(|&(x1, y1, x2, _, d)| x1 == 1920 && x2 == 1920 && y1 == 0 && d == 4)
        );
        assert!(
            !dual
                .iter()
                .any(|&(x1, y1, x2, _, d)| x1 == 1920 && x2 == 1920 && y1 == 0 && d == 1)
        );
        assert!(dual.contains(&(3200, 0, 3200, 720, 4)));
        // Identical overlapping ("duplicate") rects still produce outer perimeter barriers.
        let dup = outer_edge_barriers(&[(0, 0, 1920, 1080), (0, 0, 1920, 1080)]);
        assert_eq!(dup, single);
    }

    #[test]
    fn agent_screen_windows_shift_by_delta_and_primary_crops() {
        let before = rects(&[
            ("primary", (0, 0, 1920, 1080)),
            (AGENT_DISPLAY_ID, (7688, 0, 1920, 1080)),
        ]);
        let after_single = rects(&[
            ("primary", (0, 0, 1600, 900)),
            (AGENT_DISPLAY_ID, (7688, 0, 1920, 1080)),
        ]);
        let user_win = ("user", 100, 120, 800, 600);
        let agent_win = ("agent", 7688 + 150, 200, 640, 480);
        // <= 7680-wide single-display and dual-display resizes keep screen_2 fixed at (7688, 0).
        assert_eq!(
            window_moves(&[user_win, agent_win], &before, &after_single),
            vec![]
        );

        let after_dual = rects(&[
            ("primary", (0, 0, 1600, 900)),
            ("display2", (1600, 0, 1280, 720)),
            (AGENT_DISPLAY_ID, (7688, 0, 1920, 1080)),
        ]);
        assert_eq!(
            window_moves(&[user_win, agent_win], &after_single, &after_dual),
            vec![]
        );

        // Fallback: user_w > 7680 shifts agent window by delta.
        let wide_before = rects(&[
            ("primary", (0, 0, 8000, 1080)),
            (AGENT_DISPLAY_ID, (8008, 0, 1920, 1080)),
        ]);
        let wide_after = rects(&[
            ("primary", (0, 0, 9000, 1080)),
            (AGENT_DISPLAY_ID, (9008, 0, 1920, 1080)),
        ]);
        let wide_agent_win = ("agent", 8008 + 150, 200, 640, 480);
        assert_eq!(
            window_moves(&[user_win, wide_agent_win], &wide_before, &wide_after),
            vec![("agent", 9008 + 150, 200)]
        );

        assert_eq!(
            crop_root_for_agent_screen((9608, 1080), Some((7688, 0, 1920, 1080))),
            (7680, 1080)
        );
        assert_eq!(
            crop_root_for_agent_screen((9928, 1080), Some((8008, 0, 1920, 1080))),
            (8000, 1080)
        );
        assert_eq!(crop_root_for_agent_screen((1920, 1080), None), (1920, 1080));
    }
}
