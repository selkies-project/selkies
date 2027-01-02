/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Display plumbing shared by the WebSocket and WebRTC transports.
//!
//! Covers X11 RandR display management (resolution modes, extended-desktop outputs and
//! logical monitors, framebuffer sizing), per-desktop-environment DPI application, Wayland
//! output-id mapping and output management through `pixelflux::Compositor`, the socket
//! `selkies resize` reaches a Wayland server's screen through (`control`), the
//! `pixelflux::CaptureSettings` population both transports share, and the cursor payload
//! helpers.
//!
//! Every RandR operation runs natively on a retained `x11rb` connection (`x11`); the
//! `xrandr` subprocess each one degrades to when the native call fails lives in `xrandr`. Blocking X work runs on `tokio::task::spawn_blocking` under one lock so the
//! runtime's workers never wait on the X server. A helper drops the cached connection on
//! any failure other than an X protocol error: a protocol error leaves the connection
//! healthy, while a broken connection also frees this session's RandR modes. Every
//! mutation reads its result back before claiming success.
//!
//! An extended desktop is laid out one of two ways, decided by what the server offers
//! (`apply_extended_layout`). Where it has pluggable outputs -- spare RandR outputs
//! carrying a `Connected` property, each with a CRTC of its own, which the Xvfb the
//! images build provides -- every display is a real output: a secondary is plugged in,
//! given its exact mode and a position, and unplugged when its client leaves, so window
//! managers and toolkits meet what hardware would show them and need no knowledge of the
//! framebuffer (`x11::apply_output_layout`). A layout that both adds a display and moves
//! the primary publishes the move first (`geometry::output_layout_stage`). Anywhere else
//! the server has one CRTC covering the framebuffer and each display is a RandR 1.5
//! logical monitor over it, which consumers that build their screens from CRTCs do not
//! follow; that layout, the window-manager restart it needs, and the subprocess fallbacks
//! are `monitors` and `xrandr`, reached only at the point the output layout falls back.
//!
//! Either way RandR moves a screen and leaves every window at its root coordinates: the
//! primary moves back to the origin when the display on its left leaves, or aside when one
//! is added there, and takes none of its windows along, so they end up beyond the screen
//! or on the other display. Openbox and xfwm4 carry an unmaximized window along with its
//! monitor by themselves; Marco, Metacity, and KWin leave it where it was, and xfwm4
//! maximizes a window again on the monitor its restored geometry falls on. Every layout
//! change therefore reads the manager's client list before it moves anything and asks the
//! manager afterwards, through `_NET_MOVERESIZE_WINDOW`, to move each window by its own
//! display's move and each window of a display that is gone onto the primary
//! (`geometry::window_moves`, `x11::follow_display_moves`), once the framebuffer holds the
//! layout, since a manager constrains a move against the screen it has; the desktop
//! window and panels place themselves and are left alone, except that a desktop window
//! its manager left reaching past the screen is asked back to the origin
//! (`x11::seat_desktop_windows`).
//!
//! DPI handling here is X11-only by design: on the Wayland backend a DPI is an output
//! scale on the session compositor (applied in-process through wlr-output-management),
//! never Xft resources -- XWayland runs in the compositor's logical space and is scaled
//! with it, so Xft resources merged there would scale applications twice. On X11 a density
//! or cursor size reaches only the session on this display: the daemons told to reload and
//! the settings stores written through a session bus are found by the DISPLAY their
//! processes run with (`dpi::pids_on_display`, `dpi::session_env`), never through whatever
//! bus Selkies inherited, since another display's session may share the home and would
//! apply the change live.
//!
//! On Windows the displays are the host's monitors, those a virtual display driver adds among
//! them (`win32_display`): `dpi_win.rs`, `monitors_win.rs`, and `resize_win.rs` answer the same
//! calls through Win32, and `manager` lists the monitors and changes the driver's (`vdd`) for
//! `/api/displays`. Where SudoVDA is installed, the primary display is a monitor made to the size of
//! the page (`sudovda`).

#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

pub mod capture;
#[cfg(target_os = "linux")]
pub mod control;
#[cfg(target_os = "linux")]
pub mod desktops;
#[cfg_attr(windows, path = "dpi_win.rs")]
pub mod dpi;
pub mod geometry;
#[cfg(windows)]
pub mod manager;
pub mod modes;
#[cfg_attr(windows, path = "monitors_win.rs")]
pub mod monitors;
#[cfg(windows)]
#[path = "privacy_win.rs"]
pub mod privacy;
#[cfg_attr(windows, path = "resize_win.rs")]
pub mod resize;
#[cfg(any(windows, test))]
pub mod sudovda;
#[cfg(windows)]
pub mod sudovda_device;
#[cfg(any(windows, test))]
pub mod vdd;
#[cfg(windows)]
mod vdd_device;
#[cfg(windows)]
mod vdd_driver;
pub mod wayland;
#[cfg(windows)]
pub mod win32_display;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "linux")]
pub mod xrandr;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub use capture::{
    CommonFrames, CursorPayload, DisplayCapture, FIRST_FRAME_WAIT_S, FRAME_ANCHOR, FRAME_NUM_WRAP,
    LOST_FRAME_MEMORY, cursor_content_handle, format_cursor, no_first_frame,
    populate_capture_settings, structurally_same,
};
pub use dpi::{applied_dpi, desktop_dpi, restore_dpi, set_cursor_size, set_dpi};
pub use geometry::{
    AGENT_DISPLAY_ID, AGENT_SCREEN_DEAD_ZONE, AGENT_SCREEN_MAX_ROOT, DPI_FOLLOWS_PRIMARY,
    RealizedFit, accepts_dpi_sync, align_dims_16, clamp_primary_feedback,
    compute_agent_screen_placement, crop_root_for_agent_screen, cursor_size_for_dpi, dpi_fixed,
    extended_layout, fit_res, is_duplicate_layout, layout_extent, layouts_literal,
    outer_edge_barriers, output_layout_stage, parse_agent_screen_dims, parse_resize_dims,
    reconcile_realized_layout, select_agent_output, validate_agent_screen_prop, window_moves,
};
pub use monitors::{
    MultiMonitorWindowManager, announce_monitor_change, apply_monitor_layout,
    clear_selkies_monitors, replace_selkies_monitors,
};
#[cfg(target_os = "linux")]
pub use monitors::{WindowSnapshot, follow_display_moves, window_snapshot};
pub use resize::{
    ResolutionInfo, apply_extended_layout, apply_output_layout, get_new_res, grow_framebuffer,
    has_pluggable_outputs, primary_crtc_size, read_realized_root, refresh_output_mode,
    resize_display, retire_displays, setup_agent_screen, user_extent_size,
};
pub use wayland::{WAYLAND_SCREEN_OUTPUT_ID, WaylandOutputs, wayland_output_id};

/// The host monitor a display id names, where the displays are the host's monitors: `primary` is
/// the first, 0, and `displayN` the one numbered N-1.
pub fn monitor_index(display_id: &str) -> u32 {
    wayland_output_id(Some(display_id)).saturating_sub(1)
}

/// The host monitor the capture of a display at `position` takes. A duplicate has no picture of its
/// own: the host shows one desktop on both.
pub fn captured_monitor(display_id: &str, position: &str) -> u32 {
    if position == "duplicate" {
        0
    } else {
        monitor_index(display_id)
    }
}

/// The displays among `ids` whose monitor a host with `count` of them no longer has; the primary
/// is never one.
pub fn displays_without_monitor<'a>(
    ids: impl Iterator<Item = &'a String>,
    count: usize,
) -> Vec<String> {
    ids.filter(|id| *id != crate::core::PRIMARY_DISPLAY)
        .filter(|id| usize::try_from(monitor_index(id)).is_ok_and(|at| at >= count))
        .cloned()
        .collect()
}

/// How many displays a session may have, the primary counted: `max_displays`, and no more than
/// the outputs or monitors of a host whose own they are (`host`). Windows' monitors are there
/// whatever a page opens, so the setting counts there only where the operator gave it
/// (`monitors`).
pub fn display_limit(host: Option<usize>, monitors: bool) -> usize {
    let s = crate::settings::settings();
    let configured = usize::try_from(s.max_displays()).unwrap_or(1);
    let limit = limit_of(configured, s.was_provided("max_displays"), host, monitors);
    if !monitors && agent_screen_rect().is_some() {
        limit.saturating_sub(1).max(1)
    } else {
        limit
    }
}

/// [`display_limit`] of the setting's value and whether the operator gave it. A Windows host of
/// one monitor counts as two: the second page's is made once that page is let in.
fn limit_of(configured: usize, given: bool, host: Option<usize>, monitors: bool) -> usize {
    match host {
        Some(count) if monitors && !given => count,
        Some(count) if monitors => configured.min(count.max(2)),
        Some(count) => configured.min(count),
        None => configured,
    }
    .max(1)
}

/// Why a session of at most `limit` displays is not extended.
pub fn display_refusal(limit: usize) -> String {
    let plural = if limit == 1 { "" } else { "s" };
    format!("This server allows {limit} display{plural}.")
}

/// Admit a page to `asked`, the one place both transports count a session's displays in.
///
/// The caller holds the lock its displays are under from here until `asked` is among them, or
/// among the ones it chains to `present` as arriving, so that of two pages asking at once the
/// second is counted against the first. A display the session has already takes no further place.
///
/// # Errors
/// What the page is told where the session has `limit` displays without it.
pub fn admit_display<'a>(
    asked: &str,
    present: impl Iterator<Item = &'a String>,
    limit: usize,
) -> Result<(), String> {
    let effective_limit = limit.max(1);
    let others: BTreeSet<&String> = present
        .filter(|id| *id != crate::core::PRIMARY_DISPLAY && *id != asked)
        .collect();
    if others.len() + 2 > effective_limit {
        return Err(display_refusal(effective_limit));
    }
    Ok(())
}

/// Why a page's display is refused or dropped where the displays are the host's monitors.
pub const NO_MONITOR: &str = "The host has no monitor for this display.";

/// How many displays a Windows host has room for past the monitors it has: one, whose monitor is
/// made once its page is let in, and two more that wait for the layout, which drops those it finds
/// no monitor for.
const MONITORS_TO_COME: usize = 3;

/// [`admit_display`] where the displays are the host's monitors, `count` of them, whatever limit
/// the operator set beside it. `present` is every display there is, one its page left among them.
///
/// The display has to be named by its monitor's number, `displayN`: every other name stands for the
/// second monitor ([`monitor_index`]), so pages under many names would each stream it.
///
/// # Errors
/// What the page is told where the host has no monitor for it.
pub fn admit_monitor<'a>(
    asked: &str,
    present: impl Iterator<Item = &'a String>,
    count: Option<usize>,
) -> Result<(), String> {
    let room = count.unwrap_or(1).max(1) + MONITORS_TO_COME;
    let named = asked == format!("display{}", monitor_index(asked) + 1);
    if !named || admit_display(asked, present, room).is_err() {
        return Err(NO_MONITOR.into());
    }
    Ok(())
}

/// The log's line for the size a display's running capture came to, one text on both transports:
/// the e2e suites wait for it on Wayland, and read the scale out of it. A capture that says its
/// size off Wayland is another machine's screen.
pub fn realized_line(wayland: bool, display_id: &str, (w, h, scale): (i32, i32, f64)) -> String {
    let source = if wayland { "Wayland" } else { "Remote" };
    format!("{source} realized geometry for '{display_id}': {w}x{h} @ scale {scale}")
}

/// A display's rectangle, `(x, y, w, h)` in root coordinates.
pub type Rect = (i32, i32, i32, i32);

static AGENT_SCREEN_RECT: std::sync::Mutex<Option<pixelflux::wm::Rect>> =
    std::sync::Mutex::new(None);

/// Active dedicated agent screen rectangle in root/layout pixel coordinates, if realized
/// in this process.
pub fn agent_screen_rect() -> Option<pixelflux::wm::Rect> {
    *AGENT_SCREEN_RECT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Active realized local-X11 `--agent-screen` rectangle `(x, y, w, h)`, `None` on Wayland,
/// host monitors, remote sessions, or when no agent screen is realized.
pub fn active_agent_screen_rect(wayland: bool, host_monitors: bool, remote: bool) -> Option<Rect> {
    if wayland || host_monitors || remote {
        return None;
    }
    agent_screen_rect().map(|r| (r.x, r.y, r.w, r.h))
}

/// Update the in-process active agent screen rectangle, also the one Computer Use acts on in place of
/// the root window's property.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn set_agent_screen_rect(rect: Option<Rect>) {
    #[cfg(target_os = "linux")]
    pixelflux::x11::computer_use::set_agent_screen_rect(rect);
    let wm_rect = rect.map(|(x, y, w, h)| pixelflux::wm::Rect::new(x, y, w, h));
    *AGENT_SCREEN_RECT.lock().unwrap_or_else(|e| e.into_inner()) = wm_rect;
    #[cfg(target_os = "linux")]
    let _ = crate::wm::notify_agent_screen(wm_rect);
}

/// One display's rectangle in an extended layout, as the transports keep it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Layout {
    /// A layout at `(x, y)` of `w` by `h`.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Layout {
        Layout { x, y, w, h }
    }

    /// The layout as a rectangle tuple.
    pub const fn rect(&self) -> Rect {
        (self.x, self.y, self.w, self.h)
    }

    /// Whether `(px, py)` lies inside the rectangle.
    pub const fn contains(&self, px: i32, py: i32) -> bool {
        self.x <= px && px < self.x + self.w && self.y <= py && py < self.y + self.h
    }

    /// Whether the two rectangles share any pixel.
    pub const fn overlaps(&self, other: &Layout) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }
}

impl From<Rect> for Layout {
    fn from((x, y, w, h): Rect) -> Layout {
        Layout { x, y, w, h }
    }
}

/// Display id to rectangle, the table every layout change is expressed in.
pub type Layouts = BTreeMap<String, Layout>;

/// Why a display operation failed, kept apart so the connection discipline can tell a
/// protocol error (the connection stays healthy) from a broken connection (dropped and
/// reopened on the next call).
#[derive(Debug)]
pub enum DisplayError {
    /// The X server refused a request; the connection is still good.
    Protocol(String),
    /// The connection to the X server failed or timed out.
    Connection(String),
    /// The server has no connected RandR output, so there is no mode to set.
    NoOutput,
    /// A request was carried out but the server did not realize it.
    Refused(String),
    /// An argument that cannot be acted on.
    Invalid(String),
}

impl DisplayError {
    /// Whether the error leaves the connection usable.
    pub fn is_protocol(&self) -> bool {
        !matches!(self, DisplayError::Connection(_))
    }

    /// Whether the server reported no connected RandR output.
    pub fn is_no_output(&self) -> bool {
        matches!(self, DisplayError::NoOutput)
    }
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisplayError::Protocol(m) => write!(f, "X error {m}"),
            DisplayError::Connection(m) => write!(f, "X connection failed: {m}"),
            DisplayError::NoOutput => f.write_str("no connected RandR output"),
            DisplayError::Refused(m) | DisplayError::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for DisplayError {}

#[cfg(target_os = "linux")]
impl From<x11rb::errors::ReplyError> for DisplayError {
    fn from(e: x11rb::errors::ReplyError) -> DisplayError {
        match e {
            x11rb::errors::ReplyError::X11Error(x) => {
                DisplayError::Protocol(format!("{:?} (bad value {})", x.error_kind, x.bad_value))
            }
            x11rb::errors::ReplyError::ConnectionError(c) => {
                DisplayError::Connection(c.to_string())
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl From<x11rb::errors::ConnectionError> for DisplayError {
    fn from(e: x11rb::errors::ConnectionError) -> DisplayError {
        DisplayError::Connection(e.to_string())
    }
}

#[cfg(target_os = "linux")]
impl From<x11rb::errors::ConnectError> for DisplayError {
    fn from(e: x11rb::errors::ConnectError) -> DisplayError {
        DisplayError::Connection(e.to_string())
    }
}

impl From<tokio::task::JoinError> for DisplayError {
    fn from(e: tokio::task::JoinError) -> DisplayError {
        DisplayError::Connection(format!("X worker failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_captures_its_monitor_while_the_host_has_it() {
        assert_eq!(captured_monitor("primary", "right"), 0);
        assert_eq!(captured_monitor("display3", "right"), 2);
        assert_eq!(captured_monitor("display3", "duplicate"), 0);
        let ids = ["primary", "display2", "display3"].map(String::from);
        assert_eq!(displays_without_monitor(ids.iter(), 2), ["display3"]);
        assert_eq!(
            displays_without_monitor(ids.iter(), 0),
            ["display2", "display3"]
        );
    }

    /// The operator's limit lets a second page in to a Windows host of one monitor, which is where
    /// it is given a monitor of its own.
    #[test]
    fn a_host_of_one_monitor_has_room_for_the_page_it_makes_one_for() {
        assert_eq!(limit_of(2, true, Some(1), true), 2);
        assert_eq!(limit_of(1, true, Some(1), true), 1);
        assert_eq!(limit_of(4, true, Some(3), true), 3);
        assert_eq!(
            limit_of(4, false, Some(1), true),
            1,
            "what is there is told"
        );
        assert_eq!(limit_of(4, true, Some(1), false), 1, "a Wayland host");
        assert_eq!(limit_of(4, false, None, false), 4);
    }

    /// A Windows host takes a page for each of its monitors, one more, whose monitor is made then,
    /// and two that wait for the layout; and none by a name that is no monitor's.
    #[test]
    fn a_host_takes_few_more_displays_than_it_has_monitors() {
        let there: Vec<String> = (2..=5).map(|n| format!("display{n}")).collect();
        let admit = |asked: &str, count| admit_monitor(asked, there.iter(), count).is_ok();
        assert!(admit("display6", Some(3)));
        assert!(!admit("display6", Some(2)));
        assert!(admit("display5", Some(2)), "there already");
        assert!(!admit("display6", None), "as many as with one monitor");
        let long = format!("display{}", "7".repeat(25));
        for name in [
            "display",
            "display1",
            "display02",
            "Display2",
            "a2",
            "x",
            &long,
        ] {
            assert!(!admit(name, Some(8)), "{name}");
        }
    }

    #[test]
    fn a_suite_finds_the_size_realized_in_the_log() {
        assert_eq!(
            realized_line(true, "primary", (1242, 694, 1.5)),
            "Wayland realized geometry for 'primary': 1242x694 @ scale 1.5",
            "tests/e2e/matrix.spec.ts and cross_display_drag.spec.ts read this line"
        );
        assert_eq!(
            realized_line(false, "display2", (800, 600, 1.0)),
            "Remote realized geometry for 'display2': 800x600 @ scale 1"
        );
    }

    #[test]
    fn agent_screen_reduces_non_host_display_limit_consistently() {
        if crate::http::testing::rerun_alone(
            "display::tests::agent_screen_reduces_non_host_display_limit_consistently",
        ) {
            return;
        }
        crate::ws::testkit::settings_installed();
        set_agent_screen_rect(Some((1928, 1088, 1920, 1080)));
        let limit = display_limit(None, false);
        set_agent_screen_rect(None);
        assert_eq!(limit, 3);
        let present = ["primary", "display2", "display3"].map(String::from);
        assert!(admit_display("display4", present.iter(), limit).is_err());
    }
}
