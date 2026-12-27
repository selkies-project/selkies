/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native OS click-through input region management for transparent seamless overlay windows.
//!
//! When seamless overlay mode is active, a maximized transparent window covers each monitor and
//! renders only the pixels inside the frame-attached Y-X banded [`ChopMask`] (plus any visible
//! local HUD/chrome controls). [`ClickThrough`] pushes the exact same disjoint rectangles to the
//! host windowing system so clicks on transparent background pixels fall straight through to the
//! user's local desktop and local windows underneath:
//!
//! - **Linux X11**: `XShape` (`ShapeInput`, `ClipOrdering::YX_BANDED`) via `x11rb`.
//! - **Linux Wayland**: `wl_surface::set_input_region` via `wayland-client` (logical coordinates).
//! - **Windows**: `SetWindowRgn` via `windows-sys` (clips both visual and hit-test area cleanly
//!   without breaking hardware WGL swapchains).
//! - **macOS**: Dynamically toggles `NSWindow::setIgnoresMouseEvents` based on whether the global
//!   pointer (`NSEvent::mouseLocation`) falls inside the active chop/UI rectangles, keeping the
//!   window interactive while dragging or when a modal/dashboard is open.
//!
//! Every update is deduplicated against the last applied rectangle list so stationary frames issue
//! zero OS calls.

use selkies_client_core::chop::ChopMask;
use winit::window::Window;

/// An `(x, y, w, h)` rectangle in physical pixels of the window.
type PixelRect = (i32, i32, i32, i32);

/// Tracks and applies the native OS input hit-test region for one overlay window.
#[derive(Debug, Default)]
pub struct ClickThrough {
    /// Last applied physical rectangle list; `None` means full-window input (normal mode).
    applied: Option<Vec<(i32, i32, i32, i32)>>,
    /// The window's size and the parts, not yet made one, that `applied` came of.
    parts: Option<((u32, u32), Vec<PixelRect>)>,
    #[cfg(target_os = "linux")]
    way: Option<Way>,
    #[cfg(target_os = "macos")]
    macos_ignoring: Option<bool>,
}

impl ClickThrough {
    /// Creates a new click-through controller starting in normal (full-window input) mode.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the window's OS input region to `rects` (physical pixel `(x, y, w, h)` tuples), or
    /// restores full-window input when `rects` is `None`.
    ///
    /// Skips the OS call whenever the requested region matches what was last applied. Returns
    /// `true` when a new region was submitted to the host windowing system (callers on Wayland
    /// should request a redraw so the draw thread's swap commits the double-buffered input region).
    pub fn apply(&mut self, window: &Window, rects: Option<&[(i32, i32, i32, i32)]>) -> bool {
        match (self.applied.as_deref(), rects) {
            (None, None) => return false,
            (Some(prev), Some(next)) if prev == next => return false,
            _ => {}
        }
        #[cfg(target_os = "linux")]
        let asked = apply_platform(window, rects, &mut self.way);
        #[cfg(not(target_os = "linux"))]
        let asked = apply_platform(window, rects);
        if let Err(err) = asked {
            self.parts = None;
            log::debug!(target: "desktop", "click-through input region not updated: {err}");
            return false;
        }
        self.applied = rects.map(<[(i32, i32, i32, i32)]>::to_vec);
        #[cfg(target_os = "macos")]
        if self.applied.is_none() {
            set_macos_ignores_mouse_events(window, false, &mut self.macos_ignoring);
        }
        true
    }

    /// Updates the input region to what `parts` cover together in a window of `size`. The union is
    /// made anew only for other parts than the last time: the event loop asks at every turn, many
    /// times a frame.
    pub fn apply_parts(
        &mut self,
        window: &Window,
        size: (u32, u32),
        parts: Vec<PixelRect>,
    ) -> bool {
        let Some(union) = self.new_union(size, parts) else {
            return false;
        };
        self.apply(window, Some(&union))
    }

    /// What `parts` cover together, where they are not those of the last time.
    fn new_union(&mut self, size: (u32, u32), parts: Vec<PixelRect>) -> Option<Vec<PixelRect>> {
        if self
            .parts
            .as_ref()
            .is_some_and(|(at, last)| *at == size && *last == parts)
        {
            return None;
        }
        let side = |pixels: u32| u16::try_from(pixels).unwrap_or(u16::MAX);
        let union = ChopMask::from_rects(side(size.0), side(size.1), &parts)
            .iter_rects()
            .map(|r| {
                (
                    i32::from(r.x),
                    i32::from(r.y),
                    i32::from(r.w),
                    i32::from(r.h),
                )
            })
            .collect();
        self.parts = Some((size, parts));
        Some(union)
    }

    /// Lets every click through, as the window does not show what it would take them for.
    pub fn let_through(&mut self, window: &Window) {
        self.parts = None;
        self.apply(window, Some(&[]));
    }

    /// Resets the window back to full-window input if a click-through mask is active.
    pub fn clear(&mut self, window: &Window) -> bool {
        self.parts = None;
        self.apply(window, None)
    }

    /// Synchronizes dynamic pointer pass-through on platforms whose hardware compositor layers do
    /// not expose a shape-mask API (macOS `CAMetalLayer` inside a transparent `NSWindow`).
    ///
    /// While `dragging` is `true` or no chop mask is active (`applied == None`), the window keeps
    /// mouse events enabled. Otherwise, toggles `NSWindow::setIgnoresMouseEvents` based on whether
    /// the global pointer currently lies inside any rectangle of `self.applied`.
    pub fn sync_pointer_passthrough(&mut self, window: &Window, dragging: bool) {
        #[cfg(target_os = "macos")]
        {
            if dragging || self.applied.is_none() {
                set_macos_ignores_mouse_events(window, false, &mut self.macos_ignoring);
                return;
            }
            if let Some(rects) = self.applied.as_deref() {
                let hit = macos_pointer_hits_rects(window, rects);
                set_macos_ignores_mouse_events(window, !hit, &mut self.macos_ignoring);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (window, dragging);
    }
}

/// Over what a window's region is asked for, kept as long as the window is there: a region changes
/// with each picture while a window of the session is moved, a new connection is waited for each time,
/// and a new registry of Wayland's stays with the compositor until the program ends.
#[cfg(target_os = "linux")]
enum Way {
    X11(Box<x11rb::rust_connection::RustConnection>, u32),
    Wayland(
        Box<crate::compositor::Asked>,
        wayland_client::protocol::wl_compositor::WlCompositor,
    ),
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for Way {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::X11(..) => "X11",
            Self::Wayland(..) => "Wayland",
        })
    }
}

#[cfg(target_os = "linux")]
impl Way {
    /// The way to `window`, or none where its system has no such regions.
    fn to(window: &Window) -> Result<Option<Self>, String> {
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        let handle = window
            .window_handle()
            .map_err(|err| err.to_string())?
            .as_raw();
        match handle {
            RawWindowHandle::Xlib(h) => {
                let xid = u32::try_from(h.window).map_err(|_| "invalid Xlib window id")?;
                Self::to_x11(None, xid).map(Some)
            }
            RawWindowHandle::Xcb(h) => Self::to_x11(None, h.window.get()).map(Some),
            RawWindowHandle::Wayland(_) => {
                let asked = crate::compositor::Asked::of(window)?;
                let compositor = asked.bind()?;
                Ok(Some(Self::Wayland(Box::new(asked), compositor)))
            }
            _ => Ok(None),
        }
    }

    fn to_x11(server: Option<&str>, xid: u32) -> Result<Self, String> {
        let (connection, _) = x11rb::connect(server).map_err(|err| err.to_string())?;
        Ok(Self::X11(Box::new(connection), xid))
    }

    fn ask(&mut self, rects: Option<&[PixelRect]>, scale: f64) -> Result<(), String> {
        match self {
            Self::X11(connection, xid) => ask_x11(connection, *xid, rects),
            Self::Wayland(asked, compositor) => ask_wayland(asked, compositor, rects, scale),
        }
    }
}

#[cfg(target_os = "linux")]
fn apply_platform(
    window: &Window,
    rects: Option<&[PixelRect]>,
    way: &mut Option<Way>,
) -> Result<(), String> {
    if way.is_none() {
        *way = Way::to(window)?;
    }
    let Some(there) = way else {
        return Ok(());
    };
    let asked = there.ask(rects, window.scale_factor().max(0.1));
    if asked.is_err() {
        *way = None;
    }
    asked
}

#[cfg(target_os = "linux")]
fn ask_x11(
    conn: &x11rb::rust_connection::RustConnection,
    xid: u32,
    rects: Option<&[PixelRect]>,
) -> Result<(), String> {
    use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
    use x11rb::protocol::xproto::{ClipOrdering, Rectangle};

    let asked = match rects {
        None => conn.shape_mask(SO::SET, SK::INPUT, xid, 0, 0, x11rb::NONE),
        Some(slice) => {
            let xrects: Vec<Rectangle> = slice
                .iter()
                .filter_map(|&(x, y, w, h)| {
                    if w <= 0 || h <= 0 {
                        return None;
                    }
                    Some(Rectangle {
                        x: i16::try_from(x.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).ok()?,
                        y: i16::try_from(y.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).ok()?,
                        width: u16::try_from(w.min(i32::from(u16::MAX))).ok()?,
                        height: u16::try_from(h.min(i32::from(u16::MAX))).ok()?,
                    })
                })
                .collect();
            conn.shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::YX_BANDED,
                xid,
                0,
                0,
                &xrects,
            )
        }
    };
    // The answer is waited for: the server leaves undone what a program asks as it hangs up.
    let asked = asked.map_err(|err| err.to_string())?;
    asked.check().map_err(|err| err.to_string())
}

#[cfg(target_os = "linux")]
mod wayland_input {
    use wayland_client::delegate_noop;
    use wayland_client::protocol::wl_compositor::WlCompositor;
    use wayland_client::protocol::wl_region::WlRegion;

    use crate::compositor::Deaf;

    delegate_noop!(Deaf: ignore WlCompositor);
    delegate_noop!(Deaf: ignore WlRegion);
}

#[cfg(target_os = "linux")]
fn ask_wayland(
    asked: &mut crate::compositor::Asked,
    compositor: &wayland_client::protocol::wl_compositor::WlCompositor,
    rects: Option<&[PixelRect]>,
    scale: f64,
) -> Result<(), String> {
    // `wl_surface.set_input_region` is double-buffered state latched by the next surface commit.
    // Never call `wl_surface.commit()` from the main thread: the Canvas draw thread owns EGL swaps
    // on this surface, and a concurrent commit races with `wp_linux_drm_syncobj_surface_v1`
    // explicit-sync acquire/release points inside `eglSwapBuffers`.
    match rects {
        None => {
            asked.surface.set_input_region(None);
        }
        Some(slice) => {
            let region = compositor.create_region(&asked.queue.handle(), ());
            for &(x, y, w, h) in slice {
                if w <= 0 || h <= 0 {
                    continue;
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Wayland surface input coordinates fit well within i32"
                )]
                let lx0 = (f64::from(x) / scale).floor() as i32;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Wayland surface input coordinates fit well within i32"
                )]
                let ly0 = (f64::from(y) / scale).floor() as i32;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Wayland surface input coordinates fit well within i32"
                )]
                let lx1 = (f64::from(x.saturating_add(w)) / scale).ceil() as i32;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Wayland surface input coordinates fit well within i32"
                )]
                let ly1 = (f64::from(y.saturating_add(h)) / scale).ceil() as i32;
                if lx1 > lx0 && ly1 > ly0 {
                    region.add(lx0, ly0, lx1 - lx0, ly1 - ly0);
                }
            }
            asked.surface.set_input_region(Some(&region));
            region.destroy();
        }
    }
    asked.flush()
}

#[cfg(windows)]
fn apply_platform(window: &Window, rects: Option<&[(i32, i32, i32, i32)]>) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        ClientToScreen, CombineRgn, CreateRectRgn, DeleteObject, RGN_OR, SetWindowRgn,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

    let handle = window
        .window_handle()
        .map_err(|err| err.to_string())?
        .as_raw();
    let RawWindowHandle::Win32(h) = handle else {
        return Ok(());
    };
    let hwnd = h.hwnd.get() as windows_sys::Win32::Foundation::HWND;

    match rects {
        None => {
            // SAFETY: `hwnd` is owned by `window` for the duration of this call.
            unsafe {
                SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
            }
        }
        Some(slice) => {
            // SAFETY: Every `HRGN` handle created below is either combined and deleted or
            // transferred to Windows via `SetWindowRgn`.
            unsafe {
                // A region counts from the window's corner, the rectangles from the picture's.
                let (mut frame, mut origin) = (RECT::default(), POINT::default());
                if GetWindowRect(hwnd, &raw mut frame) != 0
                    && ClientToScreen(hwnd, &raw mut origin) != 0
                {
                    origin.x -= frame.left;
                    origin.y -= frame.top;
                }
                let total = CreateRectRgn(0, 0, 0, 0);
                if total.is_null() {
                    return Err("CreateRectRgn failed".to_owned());
                }
                for &(x, y, w, h) in slice {
                    if w <= 0 || h <= 0 {
                        continue;
                    }
                    let (x, y) = (x.saturating_add(origin.x), y.saturating_add(origin.y));
                    let piece = CreateRectRgn(x, y, x.saturating_add(w), y.saturating_add(h));
                    if !piece.is_null() {
                        CombineRgn(total, total, piece, RGN_OR);
                        DeleteObject(piece);
                    }
                }
                if SetWindowRgn(hwnd, total, 1) == 0 {
                    DeleteObject(total);
                    return Err("SetWindowRgn failed".to_owned());
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_ns_window(window: &Window) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

    let handle = window.window_handle().ok()?.as_raw();
    let RawWindowHandle::AppKit(h) = handle else {
        return None;
    };
    // SAFETY: `ns_view` is a valid `NSView` owned by `window` on the main thread.
    let view: &objc2_app_kit::NSView =
        unsafe { h.ns_view.cast::<objc2_app_kit::NSView>().as_ref() };
    view.window()
}

#[cfg(target_os = "macos")]
fn set_macos_ignores_mouse_events(window: &Window, ignore: bool, cached: &mut Option<bool>) {
    if *cached == Some(ignore) {
        return;
    }
    if let Some(ns_win) = macos_ns_window(window) {
        ns_win.setAcceptsMouseMovedEvents(true);
        ns_win.setIgnoresMouseEvents(ignore);
        *cached = Some(ignore);
    }
}

#[cfg(target_os = "macos")]
fn macos_pointer_hits_rects(window: &Window, rects: &[(i32, i32, i32, i32)]) -> bool {
    let Some(ns_win) = macos_ns_window(window) else {
        return true;
    };
    let mouse = objc2_app_kit::NSEvent::mouseLocation();
    let frame = ns_win.frame();
    let lx = mouse.x - frame.origin.x;
    let ly = (frame.origin.y + frame.size.height) - mouse.y;
    if lx < 0.0 || ly < 0.0 || lx > frame.size.width || ly > frame.size.height {
        return false;
    }
    let scale = window.scale_factor().max(0.1);
    let px = (lx * scale).round() as i32;
    let py = (ly * scale).round() as i32;
    rects
        .iter()
        .any(|&(x, y, w, h)| w > 0 && h > 0 && px >= x && py >= y && px < x + w && py < y + h)
}

/// Resizes and positions a macOS borderless seamless overlay window flush against its screen's
/// `visibleFrame` (directly under the macOS menu bar and above the Dock) instead of relying on
/// `NSWindow::zoom:`, which leaves a titlebar gap on borderless windows.
#[cfg(target_os = "macos")]
pub fn fit_macos_visible_frame(window: &Window) {
    if let Some(ns_win) = macos_ns_window(window)
        && let Some(screen) = ns_win.screen()
    {
        let visible = screen.visibleFrame();
        ns_win.setHasShadow(false);
        ns_win.setFrame_display(visible, true);
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn apply_platform(_window: &Window, _rects: Option<&[(i32, i32, i32, i32)]>) -> Result<(), String> {
    // macOS click-through is synchronized dynamically via `sync_pointer_passthrough` using
    // `NSWindow::setIgnoresMouseEvents`; mobile platforms do not expose desktop seamless mode.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One that is lost leaves the clicks to whatever the window covers.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_region_is_lost_on_the_way_to_the_x_server() {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::shape::{ConnectionExt as _, SK};
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};

        let Some(server) = crate::x11_server::Server::start() else {
            return;
        };
        let (to, screen) = x11rb::connect(Some(&server.name)).unwrap();
        let root = to.setup().roots[screen].root;
        let window = to.generate_id().unwrap();
        let (only, how) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
        to.create_window(0, window, root, 0, 0, 500, 500, 0, only, 0, &how)
            .unwrap()
            .check()
            .unwrap();
        let parts = [(10, 10, 20, 20), (50, 50, 20, 20), (90, 90, 9, 9)];
        let mut way = Way::to_x11(Some(&server.name), window).unwrap();
        for turn in 0..200 {
            let rects = (turn % 2 == 0).then_some(&parts[..]);
            way.ask(rects, 1.0).unwrap();
            let region = to.shape_get_rectangles(window, SK::INPUT).unwrap();
            let has = region.reply().unwrap().rectangles.len();
            assert_eq!(has, rects.map_or(1, <[_]>::len), "turn {turn}");
        }
    }

    #[test]
    fn a_union_is_made_for_other_parts_alone() {
        let mut region = ClickThrough::new();
        let size = (100, 80);
        let parts = vec![(0, 0, 40, 40), (20, 0, 40, 40)];
        assert_eq!(
            region.new_union(size, parts.clone()),
            Some(vec![(0, 0, 60, 40)])
        );
        assert_eq!(region.new_union(size, parts.clone()), None, "the same turn");
        assert!(region.new_union((50, 80), parts.clone()).is_some());
        assert_eq!(region.new_union(size, parts), Some(vec![(0, 0, 60, 40)]));
        assert_eq!(region.new_union(size, vec![]), Some(vec![]));
    }
}
