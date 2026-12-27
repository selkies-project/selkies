/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Dynamic host OS workarea strut reservation for seamless mode's remote panel bar.
//!
//! When the remote session's desktop shell (`selkies-desktop`) reserves space along a monitor edge
//! (reported per frame via [`selkies_client_core::chop::ChopMask::insets`]), [`BarStrut`] mirrors
//! that exact dynamic reservation into the host OS so local maximized windows stop cleanly beside
//! the remote bar instead of overlapping it:
//!
//! - **Linux Wayland (`zwlr_layer_shell_v1`)**: creates a `Layer::Top` panel surface anchored to
//!   the active edge (`Top` or `Bottom`) with `set_exclusive_zone(height)` and presents the
//!   alpha-trimmed bar strip of the decoded stream inside it, forwarding pointer events back to
//!   the remote session. Compositors without `zwlr_layer_shell_v1` (such as GNOME Mutter)
//!   degrade gracefully to a no-op so single-window seamless mode continues unaffected.
//! - **Linux X11 (`_NET_WM_STRUT_PARTIAL`)**: maintains an invisible dock-typed strut window that
//!   updates `_NET_WM_STRUT_PARTIAL` dynamically per monitor.
//! - **Windows (`SHAppBarMessage`)**: registers a hidden AppBar window (`ABM_NEW` / `ABM_SETPOS`
//!   / `ABM_REMOVE`) on the monitor's edge.
//! - **macOS**: no public OS workarea-reservation API exists; degrades cleanly to a no-op.
//!
//! Changes to bar height, float margin, top/bottom edge, or auto-hide (`0`) apply dynamically at
//! runtime, and closing the client or exiting seamless mode immediately releases the host workarea.

use winit::window::Window;

/// Screen edge where the remote desktop bar reserves host workarea.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarEdge {
    Top,
    Bottom,
}

/// Requested dynamic workarea reservation derived from [`ChopMask::insets`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarReserve {
    /// Active edge (`None` when the bar is auto-hidden or reserves 0 pixels).
    pub edge: Option<BarEdge>,
    /// Reserved thickness in physical stream pixels.
    pub thickness_px: u32,
}

impl BarReserve {
    /// Extracts the primary horizontal bar reservation from `[top, bottom, left, right]` physical
    /// pixel insets.
    #[must_use]
    pub const fn from_insets(insets: [u16; 4]) -> Self {
        if insets[0] > 0 {
            Self {
                edge: Some(BarEdge::Top),
                thickness_px: insets[0] as u32,
            }
        } else if insets[1] > 0 {
            Self {
                edge: Some(BarEdge::Bottom),
                thickness_px: insets[1] as u32,
            }
        } else {
            Self {
                edge: None,
                thickness_px: 0,
            }
        }
    }

    /// Returns `true` when an edge with positive thickness is reserved.
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.edge.is_some() && self.thickness_px > 0
    }
}

/// Left, top, right and bottom, in physical pixels of the desktop.
#[cfg(any(windows, test))]
type Room = (i32, i32, i32, i32);

/// The strip of `thickness` at an edge of `within`.
#[cfg(any(windows, test))]
fn bar_room((left, top, right, bottom): Room, edge: BarEdge, thickness: u32) -> Room {
    let thickness = i32::try_from(thickness).unwrap_or(i32::MAX);
    match edge {
        BarEdge::Top => (left, top, right, top.saturating_add(thickness).min(bottom)),
        BarEdge::Bottom => (
            left,
            bottom.saturating_sub(thickness).max(top),
            right,
            bottom,
        ),
    }
}

/// What a monitor has free, `work`, with the room the bar was given of it: that part is the
/// client's own.
#[cfg(any(windows, test))]
fn whole_room(work: Room, bar: Option<Room>) -> Room {
    let Some(bar) = bar else { return work };
    let beside = bar.0 < work.2 && work.0 < bar.2 && bar.1 <= work.3 && work.1 <= bar.3;
    if !beside {
        // It is on another monitor by now, or the shell has not made room yet.
        return work;
    }
    (work.0, work.1.min(bar.1), work.2, work.3.max(bar.3))
}

/// Pointer input received on a Wayland layer-shell bar surface, in logical bar coordinates.
#[derive(Clone, Debug)]
pub enum BarPointerEvent {
    /// Pointer moved over the bar strip at `(x, y)` logical pixels.
    Motion { x: f32, y: f32 },
    /// Pointer button pressed or released (`button`: 1 = left, 2 = middle, 3 = right).
    Button {
        x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    },
    /// Vertical/horizontal wheel scroll over the bar strip.
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
    /// Wayland `xdg_activation_v1` token issued for a user click on the bar, used to raise the
    /// seamless overlay window above host native windows so menus and focused remote apps appear
    /// in front.
    Activate(String),
}

/// Dynamic host workarea reservation controller attached to one seamless monitor window.
pub struct BarStrut {
    applied: BarReserve,
    applied_monitor: Option<String>,
    #[cfg(not(target_os = "windows"))]
    applied_scale: i32,
    #[cfg(target_os = "linux")]
    backend: LinuxBackend,
    #[cfg(target_os = "windows")]
    backend: win::WinAppBar,
}

impl std::fmt::Debug for BarStrut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BarStrut")
            .field("applied", &self.applied)
            .field("applied_monitor", &self.applied_monitor)
            .field("splits_bar", &self.splits_bar())
            .finish()
    }
}

impl Default for BarStrut {
    fn default() -> Self {
        Self::new()
    }
}

impl BarStrut {
    /// Creates an inactive strut controller; native resources are initialized lazily when seamless
    /// mode first requests a non-zero reservation.
    #[must_use]
    pub fn new() -> Self {
        Self {
            applied: BarReserve::default(),
            applied_monitor: None,
            #[cfg(not(target_os = "windows"))]
            applied_scale: 1,
            #[cfg(target_os = "linux")]
            backend: LinuxBackend::Uninitialized,
            #[cfg(target_os = "windows")]
            backend: win::WinAppBar::default(),
        }
    }

    /// Returns the bar `(edge, physical_thickness_px)` whenever the Wayland layer-shell backend
    /// wants bar strip pixels uploaded (including before the first buffer maps the surface).
    #[must_use]
    pub fn wants_bar_strip(&self) -> Option<(BarEdge, u32)> {
        #[cfg(target_os = "linux")]
        {
            if let LinuxBackend::Wayland(wl) = &self.backend
                && wl.is_supported()
                && self.applied.is_active()
            {
                return Some((self.applied.edge?, self.applied.thickness_px));
            }
        }
        None
    }

    /// Returns `true` when the host backend has mapped its split layer-shell bar surface and
    /// reserved workarea on the compositor, so the main maximized overlay window should crop out
    /// the bar strip and shift pointer coordinates accordingly.
    #[must_use]
    pub fn splits_bar(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            if let LinuxBackend::Wayland(wl) = &self.backend {
                return wl.is_supported() && wl.is_mapped() && self.applied.is_active();
            }
        }
        false
    }

    /// Returns the currently active split bar `(edge, physical_thickness_px)` when
    /// [`Self::splits_bar`] is `true`.
    #[must_use]
    pub fn active_split(&self) -> Option<(BarEdge, u32)> {
        if self.splits_bar() {
            Some((self.applied.edge?, self.applied.thickness_px))
        } else {
            None
        }
    }

    /// Returns the compositor-configured logical width of the Wayland bar surface, or `0` if not
    /// configured yet.
    #[must_use]
    pub fn configured_logical_width(&self) -> u32 {
        #[cfg(target_os = "linux")]
        {
            if let LinuxBackend::Wayland(wl) = &self.backend {
                return wl.configured_width();
            }
        }
        0
    }

    /// Updates the host OS workarea reservation to match `reserve` on `window`'s current monitor.
    #[cfg(target_os = "windows")]
    pub fn sync(&mut self, window: &Window, reserve: BarReserve) {
        self.backend.sync(window, reserve);
        self.applied = reserve;
    }

    /// Lays `window` over all the room its monitor has, the bar's too, and keeps it there.
    #[cfg(target_os = "windows")]
    pub fn cover(&mut self, window: &Window) {
        self.backend.cover(window);
    }

    /// Puts `window` back where it was before [`Self::cover`].
    #[cfg(target_os = "windows")]
    pub fn uncover(&mut self, window: &Window) {
        self.backend.uncover(window);
    }

    /// Updates the host OS workarea reservation to match `reserve` on `window`'s current monitor.
    #[cfg(not(target_os = "windows"))]
    pub fn sync(&mut self, window: &Window, reserve: BarReserve) {
        let scale_f = window.scale_factor().max(0.5);
        let scale = scale_f.round().max(1.0) as i32;
        let monitor_name = window.current_monitor().and_then(|m| m.name());

        if self.applied == reserve
            && self.applied_monitor == monitor_name
            && self.applied_scale == scale
        {
            return;
        }

        #[cfg(target_os = "linux")]
        self.sync_linux(window, reserve, monitor_name.as_deref(), scale_f, scale);

        #[cfg(not(target_os = "linux"))]
        let _ = (window, scale_f);

        self.applied = reserve;
        self.applied_monitor = monitor_name;
        self.applied_scale = scale;
    }

    /// Releases any active host workarea reservation (for example on exiting seamless mode).
    pub fn clear(&mut self, window: &Window) {
        self.sync(window, BarReserve::default());
    }

    /// Returns a clonable handle allowing a dedicated draw thread to push fresh masked bar strips
    /// directly to the Wayland layer-shell bar surface without touching the main window thread.
    #[must_use]
    pub fn strip_sink(&self) -> Option<BarStripSink> {
        #[cfg(target_os = "linux")]
        if let LinuxBackend::Wayland(wl) = &self.backend
            && wl.is_supported()
            && self.applied.is_active()
        {
            return Some(BarStripSink {
                wl: wl.strip_sink(),
            });
        }
        None
    }

    /// Drains any pending pointer events received on a Wayland layer-shell bar surface.
    pub fn drain_pointer_events(&mut self) -> Vec<BarPointerEvent> {
        #[cfg(target_os = "linux")]
        if let LinuxBackend::Wayland(wl) = &self.backend {
            return wl.drain_events();
        }
        Vec::new()
    }
}

/// Thread-safe handle for pushing masked bar-strip frames from a draw thread to the active
/// Wayland layer-shell bar surface.
#[derive(Clone)]
pub struct BarStripSink {
    #[cfg(target_os = "linux")]
    wl: wl::WaylandBarStripSink,
}

impl BarStripSink {
    /// Sends one premultiplied `BGRA8888` bar strip and its logical-pixel input rectangles to the
    /// layer-shell bar thread.
    pub fn present(
        &self,
        width_px: u32,
        height_px: u32,
        scale: i32,
        bgra_premul: Vec<u8>,
        input_rects: Vec<(i32, i32, i32, i32)>,
    ) {
        #[cfg(target_os = "linux")]
        self.wl
            .present(width_px, height_px, scale, bgra_premul, input_rects);
        #[cfg(not(target_os = "linux"))]
        let _ = (width_px, height_px, scale, bgra_premul, input_rects);
    }
}

/// Returns the `(y_start, y_end)` stream-pixel slice rendered by the main overlay window when a
/// split layer-shell bar handles the top or bottom bar strip directly, or `None` when unsplit.
#[must_use]
pub fn split_crop_y(split: Option<(BarEdge, u32)>, stream_h: u32) -> Option<(u32, u32)> {
    let (edge, thickness_px) = split?;
    if thickness_px == 0 || thickness_px >= stream_h {
        return None;
    }
    match edge {
        BarEdge::Top => Some((thickness_px, stream_h)),
        BarEdge::Bottom => Some((0, stream_h - thickness_px)),
    }
}

/// Masked premultiplied `BGRA8888` bar strip bytes paired with logical-pixel input rectangles.
pub type MaskedBarStrip = (Vec<u8>, Vec<(i32, i32, i32, i32)>);

/// Converts a raw RGBA8 horizontal bar strip `[y_offset, y_offset + h)` into premultiplied
/// `BGRA8888` masked by `mask` (transparent alpha = 0 outside the mask so floating margins and
/// curved bar corners stay transparent) and returns the logical click-through `input_rects`.
#[must_use]
pub fn build_masked_bar_strip(
    rgba: &[u8],
    w: u32,
    h: u32,
    y_offset: u32,
    mask: &selkies_client_core::chop::ChopMask,
    scale: f64,
) -> MaskedBarStrip {
    let bw = w as usize;
    let bh = h as usize;
    let mut bgra = vec![0u8; bw.saturating_mul(bh).saturating_mul(4)];
    let mut input_rects = Vec::new();
    let y_end = y_offset.saturating_add(h);
    let scale = scale.max(0.5);

    for rect in mask.iter_rects() {
        let ry0 = u32::from(rect.y).max(y_offset);
        let ry1 = u32::from(rect.y.saturating_add(rect.h)).min(y_end);
        if ry1 <= ry0 {
            continue;
        }
        let rx0 = u32::from(rect.x).min(w);
        let rx1 = u32::from(rect.x.saturating_add(rect.w)).min(w);
        if rx1 <= rx0 {
            continue;
        }
        let ly0 = (ry0 - y_offset) as usize;
        let ly1 = (ry1 - y_offset) as usize;
        let lx0 = rx0 as usize;
        let lx1 = rx1 as usize;
        for row in ly0..ly1 {
            let row_off = row * bw * 4;
            for col in lx0..lx1 {
                let off = row_off + col * 4;
                if off + 4 <= rgba.len() && off + 4 <= bgra.len() {
                    bgra[off] = rgba[off + 2];
                    bgra[off + 1] = rgba[off + 1];
                    bgra[off + 2] = rgba[off];
                    bgra[off + 3] = 255;
                }
            }
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "logical bar input coordinates fit well within i32"
        )]
        let ix0 = (f64::from(rx0) / scale).floor() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "logical bar input coordinates fit well within i32"
        )]
        let iy0 = (f64::from(ry0 - y_offset) / scale).floor() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "logical bar input coordinates fit well within i32"
        )]
        let ix1 = (f64::from(rx1) / scale).ceil() as i32;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "logical bar input coordinates fit well within i32"
        )]
        let iy1 = (f64::from(ry1 - y_offset) / scale).ceil() as i32;
        if ix1 > ix0 && iy1 > iy0 {
            input_rects.push((ix0, iy0, ix1 - ix0, iy1 - iy0));
        }
    }
    (bgra, input_rects)
}

/// Raises `window` above host native windows using a Wayland `xdg_activation_v1` token obtained
/// from a pointer click on the layer-shell bar surface.
#[cfg(target_os = "linux")]
pub fn activate_window(window: &Window, token: &str) {
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

    let Ok(asked) = crate::compositor::Asked::of(window) else {
        return;
    };
    let Ok(activation) = asked.bind::<XdgActivationV1>() else {
        return;
    };
    activation.activate(token.to_owned(), &asked.surface);
    let _ = asked.sent();
}

/// No-op on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub fn activate_window(_window: &Window, _token: &str) {}

#[cfg(target_os = "linux")]
enum LinuxBackend {
    Uninitialized,
    Wayland(wl::WaylandBarStrut),
    X11(Box<x11::X11BarStrut>),
    Unsupported,
}

#[cfg(target_os = "linux")]
impl BarStrut {
    fn sync_linux(
        &mut self,
        window: &Window,
        reserve: BarReserve,
        monitor_name: Option<&str>,
        scale_f: f64,
        scale: i32,
    ) {
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

        if matches!(self.backend, LinuxBackend::Uninitialized) {
            if !reserve.is_active() {
                return;
            }
            let handle = window.window_handle().ok().map(|h| h.as_raw());
            self.backend = match handle {
                Some(RawWindowHandle::Wayland(_)) => match wl::WaylandBarStrut::start() {
                    Ok(wl_strut) => LinuxBackend::Wayland(wl_strut),
                    Err(err) => {
                        log::debug!(target: "desktop", "wayland bar strut unavailable: {err}");
                        LinuxBackend::Unsupported
                    }
                },
                Some(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)) => {
                    LinuxBackend::X11(Box::default())
                }
                _ => LinuxBackend::Unsupported,
            };
        }

        match &mut self.backend {
            LinuxBackend::Wayland(wl_strut) => {
                let thickness_logical = if reserve.is_active() {
                    ((f64::from(reserve.thickness_px)) / scale_f)
                        .round()
                        .max(1.0) as u32
                } else {
                    0
                };
                wl_strut.configure(monitor_name, reserve.edge, thickness_logical, scale);
            }
            LinuxBackend::X11(x11_strut) => {
                x11_strut.sync(window, reserve);
            }
            LinuxBackend::Uninitialized | LinuxBackend::Unsupported => {}
        }
    }
}

// ================================================================================================
// Linux Wayland (`zwlr_layer_shell_v1`) implementation
// ================================================================================================

#[cfg(target_os = "linux")]
mod wayland_activation {
    use wayland_client::delegate_noop;
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

    use crate::compositor::Deaf;

    delegate_noop!(Deaf: ignore XdgActivationV1);
}

#[cfg(target_os = "linux")]
mod wl {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};

    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
    use wayland_protocols::xdg::activation::v1::client::{
        xdg_activation_token_v1, xdg_activation_v1,
    };
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1, zwlr_layer_surface_v1,
    };

    use super::{BarEdge, BarPointerEvent};

    mod hands;

    struct PresentPayload {
        width: u32,
        height: u32,
        scale: i32,
        bgra: Vec<u8>,
        input_rects: Vec<(i32, i32, i32, i32)>,
    }

    enum Cmd {
        Configure {
            monitor_name: Option<String>,
            edge: Option<BarEdge>,
            thickness_logical: u32,
            scale: i32,
        },
        Present(PresentPayload),
        Shutdown,
    }

    #[derive(Clone)]
    pub(super) struct WaylandBarStripSink {
        tx: Sender<Cmd>,
        wake_write: Arc<OwnedFd>,
    }

    impl WaylandBarStripSink {
        pub(super) fn present(
            &self,
            width: u32,
            height: u32,
            scale: i32,
            bgra: Vec<u8>,
            input_rects: Vec<(i32, i32, i32, i32)>,
        ) {
            let _ = self.tx.send(Cmd::Present(PresentPayload {
                width,
                height,
                scale,
                bgra,
                input_rects,
            }));
            poke_pipe(&self.wake_write);
        }
    }

    pub(super) struct WaylandBarStrut {
        supported: Arc<AtomicBool>,
        mapped: Arc<AtomicBool>,
        configured_w: Arc<AtomicU32>,
        tx: Sender<Cmd>,
        wake_write: Arc<OwnedFd>,
        events_rx: Receiver<BarPointerEvent>,
        thread: Option<JoinHandle<()>>,
    }

    impl WaylandBarStrut {
        pub(super) fn start() -> Result<Self, String> {
            let conn = Connection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?;
            let (wake_read, wake_write) = make_nonblocking_pipe()?;
            let (tx, rx) = mpsc::channel::<Cmd>();
            let (events_tx, events_rx) = mpsc::channel::<BarPointerEvent>();
            let supported = Arc::new(AtomicBool::new(false));
            let mapped = Arc::new(AtomicBool::new(false));
            let configured_w = Arc::new(AtomicU32::new(0));
            let (ready_tx, ready_rx) = mpsc::channel::<bool>();

            let supported_bg = Arc::clone(&supported);
            let mapped_bg = Arc::clone(&mapped);
            let configured_w_bg = Arc::clone(&configured_w);
            let handle = thread::Builder::new()
                .name("selkies-bar-strut".to_owned())
                .spawn(move || {
                    run_thread(
                        conn,
                        wake_read,
                        rx,
                        events_tx,
                        supported_bg,
                        mapped_bg,
                        configured_w_bg,
                        ready_tx,
                    );
                })
                .map_err(|e| format!("spawn bar-strut thread: {e}"))?;

            // Wait briefly for the initial registry roundtrip so `is_supported()` is accurate
            // before the caller decides whether to crop its overlay window.
            let _ = ready_rx.recv_timeout(std::time::Duration::from_millis(500));

            Ok(Self {
                supported,
                mapped,
                configured_w,
                tx,
                wake_write: Arc::new(wake_write),
                events_rx,
                thread: Some(handle),
            })
        }

        pub(super) fn strip_sink(&self) -> WaylandBarStripSink {
            WaylandBarStripSink {
                tx: self.tx.clone(),
                wake_write: Arc::clone(&self.wake_write),
            }
        }

        pub(super) fn is_supported(&self) -> bool {
            self.supported.load(Ordering::Acquire)
        }

        pub(super) fn is_mapped(&self) -> bool {
            self.mapped.load(Ordering::Acquire)
        }

        pub(super) fn configured_width(&self) -> u32 {
            self.configured_w.load(Ordering::Acquire)
        }

        pub(super) fn configure(
            &self,
            monitor_name: Option<&str>,
            edge: Option<BarEdge>,
            thickness_logical: u32,
            scale: i32,
        ) {
            let _ = self.tx.send(Cmd::Configure {
                monitor_name: monitor_name.map(str::to_owned),
                edge,
                thickness_logical,
                scale,
            });
            poke_pipe(&self.wake_write);
        }

        pub(super) fn drain_events(&self) -> Vec<BarPointerEvent> {
            let mut out = Vec::new();
            while let Ok(ev) = self.events_rx.try_recv() {
                out.push(ev);
            }
            out
        }
    }

    impl Drop for WaylandBarStrut {
        fn drop(&mut self) {
            let _ = self.tx.send(Cmd::Shutdown);
            poke_pipe(&self.wake_write);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn make_nonblocking_pipe() -> Result<(OwnedFd, OwnedFd), String> {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: `pipe2` returned 0, so both file descriptors are valid and uniquely owned.
        let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: same as above.
        let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        Ok((r, w))
    }

    fn poke_pipe(fd: &OwnedFd) {
        let b = [1u8];
        // SAFETY: writing one byte to a valid non-blocking pipe fd.
        let _ = unsafe { libc::write(fd.as_raw_fd(), b.as_ptr().cast(), 1) };
    }

    fn drain_pipe(fd: &OwnedFd) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: reading into stack buffer from a valid non-blocking pipe fd.
            let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    struct ShmSlot {
        width: u32,
        height: u32,
        busy: Arc<AtomicBool>,
        buffer: wl_buffer::WlBuffer,
        pool: wl_shm_pool::WlShmPool,
        map: *mut u8,
        map_len: usize,
        _fd: OwnedFd,
    }

    impl ShmSlot {
        fn new(
            shm: &wl_shm::WlShm,
            qh: &QueueHandle<State>,
            width: u32,
            height: u32,
        ) -> Option<Self> {
            let stride = width.checked_mul(4)?;
            let len = usize::try_from(stride.checked_mul(height)?).ok()?;
            if len == 0 {
                return None;
            }
            let name = c"selkies-bar-strut";
            // glibc wraps it only from 2.27, and the packages are built on an older one.
            // SAFETY: `name` is a valid NUL-terminated C string.
            let raw_fd =
                unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), libc::MFD_CLOEXEC) }
                    as RawFd;
            if raw_fd < 0 {
                return None;
            }
            // SAFETY: `memfd_create` returned a valid owned fd.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            // SAFETY: setting size of our freshly created memfd.
            if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
                return None;
            }
            // SAFETY: mapping `len` bytes of our memfd read/write.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return None;
            }
            let pool = shm.create_pool(
                std::os::fd::AsFd::as_fd(&fd),
                i32::try_from(len).ok()?,
                qh,
                (),
            );
            let busy = Arc::new(AtomicBool::new(false));
            let buffer = pool.create_buffer(
                0,
                i32::try_from(width).ok()?,
                i32::try_from(height).ok()?,
                i32::try_from(stride).ok()?,
                wl_shm::Format::Argb8888,
                qh,
                Arc::clone(&busy),
            );
            Some(Self {
                width,
                height,
                busy,
                buffer,
                pool,
                map: ptr.cast::<u8>(),
                map_len: len,
                _fd: fd,
            })
        }

        fn write_pixels_fitted(&mut self, src_bgra: &[u8], src_w: u32, src_h: u32) {
            let dst_w = self.width as usize;
            let dst_h = self.height as usize;
            let sw = src_w as usize;
            let sh = src_h as usize;
            if sw == dst_w && sh == dst_h && src_bgra.len() >= self.map_len {
                // SAFETY: `self.map` is valid for `self.map_len` writable bytes and `src_bgra`
                // holds at least `self.map_len` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(src_bgra.as_ptr(), self.map, self.map_len);
                }
                return;
            }
            // SAFETY: `self.map` is valid for `self.map_len` writable bytes.
            let dst = unsafe { std::slice::from_raw_parts_mut(self.map, self.map_len) };
            dst.fill(0);
            if sw == 0 || sh == 0 || dst_w == 0 || dst_h == 0 {
                return;
            }
            let copy_h = sh.min(dst_h);
            for y in 0..copy_h {
                let src_row = y * sw * 4;
                let dst_row = y * dst_w * 4;
                if src_row + sw * 4 > src_bgra.len() || dst_row + dst_w * 4 > dst.len() {
                    break;
                }
                if sw == dst_w {
                    dst[dst_row..dst_row + dst_w * 4]
                        .copy_from_slice(&src_bgra[src_row..src_row + sw * 4]);
                } else {
                    for x in 0..dst_w {
                        let sx = (x * sw) / dst_w;
                        let so = src_row + sx * 4;
                        let doff = dst_row + x * 4;
                        dst[doff..doff + 4].copy_from_slice(&src_bgra[so..so + 4]);
                    }
                }
            }
        }
    }

    impl Drop for ShmSlot {
        fn drop(&mut self) {
            self.buffer.destroy();
            self.pool.destroy();
            // SAFETY: `self.map` was returned by `mmap` with length `self.map_len`.
            unsafe {
                let _ = libc::munmap(self.map.cast(), self.map_len);
            }
        }
    }

    struct OutputEntry {
        global_name: u32,
        output: wl_output::WlOutput,
        connector: Option<String>,
    }

    struct ActiveBar {
        wl_surface: wl_surface::WlSurface,
        /// Shows the strip in its own pixels at any scale, also one that is no whole number.
        viewport: Option<wp_viewport::WpViewport>,
        layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        monitor_name: Option<String>,
        edge: BarEdge,
        thickness_logical: u32,
        configured: bool,
        configured_w: u32,
        configured_h: u32,
        slots: [Option<ShmSlot>; 2],
    }

    impl ActiveBar {
        fn destroy(self) {
            if let Some(viewport) = &self.viewport {
                viewport.destroy();
            }
            self.layer.destroy();
            self.wl_surface.destroy();
        }
    }

    struct State {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        viewporter: Option<wp_viewporter::WpViewporter>,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        activation: Option<xdg_activation_v1::XdgActivationV1>,
        seat: Option<wl_seat::WlSeat>,
        pointer: Option<wl_pointer::WlPointer>,
        hands: hands::Hands,
        outputs: Vec<OutputEntry>,
        bar: Option<ActiveBar>,
        pointer_on_bar: bool,
        pointer_pos: (f32, f32),
        events_tx: Sender<BarPointerEvent>,
        pending_present: Option<PresentPayload>,
        mapped: Arc<AtomicBool>,
        configured_w: Arc<AtomicU32>,
    }

    impl State {
        /// The pointer is at `at` on the bar.
        fn move_to(&mut self, at: (f32, f32)) {
            self.pointer_pos = at;
            let (x, y) = at;
            let _ = self.events_tx.send(BarPointerEvent::Motion { x, y });
        }

        /// A button went down, or up, where the pointer is.
        fn turn(&self, button: u32, pressed: bool) {
            let (x, y) = self.pointer_pos;
            let _ = self.events_tx.send(BarPointerEvent::Button {
                x,
                y,
                button,
                pressed,
            });
        }

        /// Asks for the right to raise the window, by the press that has `serial`.
        fn ask_to_raise(&self, serial: u32, qh: &QueueHandle<Self>) {
            if let (Some(act), Some(seat), Some(bar)) = (&self.activation, &self.seat, &self.bar) {
                let token = act.get_activation_token(qh, ());
                token.set_serial(serial, seat);
                token.set_surface(&bar.wl_surface);
                token.commit();
            }
        }

        fn apply_configure(
            &mut self,
            qh: &QueueHandle<Self>,
            monitor_name: Option<String>,
            edge: Option<BarEdge>,
            thickness_logical: u32,
            scale: i32,
        ) {
            let Some(edge) = edge.filter(|_| thickness_logical > 0) else {
                if let Some(bar) = self.bar.take() {
                    bar.destroy();
                }
                self.pointer_on_bar = false;
                self.pending_present = None;
                self.mapped.store(false, Ordering::Release);
                self.configured_w.store(0, Ordering::Release);
                return;
            };

            let needs_recreate = match &self.bar {
                Some(bar) => bar.monitor_name != monitor_name,
                None => true,
            };
            if needs_recreate {
                if let Some(bar) = self.bar.take() {
                    bar.destroy();
                }
                self.mapped.store(false, Ordering::Release);
                self.configured_w.store(0, Ordering::Release);
                let (Some(comp), Some(shell)) = (&self.compositor, &self.layer_shell) else {
                    return;
                };
                let wl_surface = comp.create_surface(qh, ());
                let output = monitor_name
                    .as_deref()
                    .and_then(|name| {
                        self.outputs
                            .iter()
                            .find(|o| o.connector.as_deref() == Some(name))
                    })
                    .map(|o| &o.output);
                let layer = shell.get_layer_surface(
                    &wl_surface,
                    output,
                    zwlr_layer_shell_v1::Layer::Top,
                    "selkies-seamless-bar".to_owned(),
                    qh,
                    (),
                );
                layer
                    .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
                let viewporter = self.viewporter.as_ref();
                self.bar = Some(ActiveBar {
                    viewport: viewporter.map(|all| all.get_viewport(&wl_surface, qh, ())),
                    wl_surface,
                    layer,
                    monitor_name,
                    edge,
                    thickness_logical,
                    configured: false,
                    configured_w: 0,
                    configured_h: thickness_logical,
                    slots: [None, None],
                });
            }

            if let Some(bar) = self.bar.as_mut() {
                bar.edge = edge;
                bar.thickness_logical = thickness_logical;
                let anchor = match edge {
                    BarEdge::Top => {
                        zwlr_layer_surface_v1::Anchor::Top
                            | zwlr_layer_surface_v1::Anchor::Left
                            | zwlr_layer_surface_v1::Anchor::Right
                    }
                    BarEdge::Bottom => {
                        zwlr_layer_surface_v1::Anchor::Bottom
                            | zwlr_layer_surface_v1::Anchor::Left
                            | zwlr_layer_surface_v1::Anchor::Right
                    }
                };
                bar.layer.set_anchor(anchor);
                bar.layer.set_size(0, thickness_logical);
                bar.layer
                    .set_exclusive_zone(i32::try_from(thickness_logical).unwrap_or(0));
                if bar.viewport.is_none() {
                    bar.wl_surface.set_buffer_scale(scale.max(1));
                }
                bar.wl_surface.commit();
            }
        }

        fn apply_present(&mut self, qh: &QueueHandle<Self>, payload: PresentPayload) {
            let Some(bar) = self.bar.as_mut() else {
                return;
            };
            if !bar.configured {
                self.pending_present = Some(payload);
                return;
            }
            let PresentPayload {
                width,
                height,
                scale,
                bgra,
                input_rects,
            } = payload;
            let (Some(shm), Some(comp)) = (&self.shm, &self.compositor) else {
                return;
            };
            if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
                return;
            }
            let fitted = |side: u32, of_buffer: u32| {
                let scale = u32::try_from(scale.max(1)).unwrap_or(1);
                match side {
                    _ if bar.viewport.is_some() => of_buffer,
                    0 => of_buffer,
                    side => side.saturating_mul(scale),
                }
            };
            let target_w = fitted(bar.configured_w, width);
            let target_h = fitted(bar.configured_h, height);
            if target_w == 0 || target_h == 0 {
                return;
            }
            let slot_idx = if bar.slots[0]
                .as_ref()
                .is_none_or(|s| !s.busy.load(Ordering::Acquire))
            {
                0
            } else {
                1
            };
            let recreate = bar.slots[slot_idx]
                .as_ref()
                .is_none_or(|s| s.width != target_w || s.height != target_h);
            if recreate {
                bar.slots[slot_idx] = ShmSlot::new(shm, qh, target_w, target_h);
            }
            let Some(slot) = bar.slots[slot_idx].as_mut() else {
                return;
            };
            slot.write_pixels_fitted(&bgra, width, height);
            slot.busy.store(true, Ordering::Release);

            let region = comp.create_region(qh, ());
            let x_scale = if width > 0 && target_w != width {
                f64::from(target_w) / f64::from(width)
            } else {
                1.0
            };
            for &(x, y, w, h) in &input_rects {
                if w > 0 && h > 0 {
                    let rx = (f64::from(x) * x_scale).floor() as i32;
                    let rw = (f64::from(w) * x_scale).ceil().max(1.0) as i32;
                    region.add(rx, y, rw, h);
                }
            }
            bar.wl_surface.set_input_region(Some(&region));
            region.destroy();

            if let Some(viewport) = &bar.viewport {
                let side = |side: u32| i32::try_from(side).ok().filter(|side| *side > 0);
                if let Some((w, h)) = side(bar.configured_w).zip(side(bar.configured_h)) {
                    viewport.set_destination(w, h);
                }
            } else {
                bar.wl_surface.set_buffer_scale(scale.max(1));
            }
            bar.wl_surface.attach(Some(&slot.buffer), 0, 0);
            bar.wl_surface.damage_buffer(
                0,
                0,
                i32::try_from(target_w).unwrap_or(i32::MAX),
                i32::try_from(target_h).unwrap_or(i32::MAX),
            );
            bar.wl_surface.commit();
            self.mapped.store(true, Ordering::Release);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dedicated Wayland event-loop thread setup channels and state handles"
    )]
    fn run_thread(
        conn: Connection,
        wake_read: OwnedFd,
        rx: Receiver<Cmd>,
        events_tx: Sender<BarPointerEvent>,
        supported: Arc<AtomicBool>,
        mapped: Arc<AtomicBool>,
        configured_w: Arc<AtomicU32>,
        ready_tx: Sender<bool>,
    ) {
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        let mut state = State {
            compositor: None,
            shm: None,
            viewporter: None,
            layer_shell: None,
            activation: None,
            seat: None,
            pointer: None,
            hands: hands::Hands::default(),
            outputs: Vec::new(),
            bar: None,
            pointer_on_bar: false,
            pointer_pos: (0.0, 0.0),
            events_tx,
            pending_present: None,
            mapped,
            configured_w,
        };

        // Two roundtrips: first discovers globals, second receives wl_output names & seat caps.
        let _ = queue.roundtrip(&mut state);
        let _ = queue.roundtrip(&mut state);
        let ok = state.layer_shell.is_some() && state.compositor.is_some() && state.shm.is_some();
        supported.store(ok, Ordering::Release);
        let _ = ready_tx.send(ok);
        if !ok {
            return;
        }

        loop {
            if queue.dispatch_pending(&mut state).is_err() {
                return;
            }

            let mut shutdown = false;
            let mut latest_present: Option<PresentPayload> = None;
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Configure {
                        monitor_name,
                        edge,
                        thickness_logical,
                        scale,
                    } => {
                        state.apply_configure(&qh, monitor_name, edge, thickness_logical, scale);
                    }
                    Cmd::Present(payload) => {
                        // Coalesce burst frames to the freshest strip.
                        latest_present = Some(payload);
                    }
                    Cmd::Shutdown => {
                        shutdown = true;
                        break;
                    }
                }
            }
            if shutdown {
                if let Some(bar) = state.bar.take() {
                    bar.destroy();
                    let _ = conn.flush();
                }
                state.mapped.store(false, Ordering::Release);
                return;
            }
            if let Some(payload) = latest_present {
                state.apply_present(&qh, payload);
            }
            if state.bar.as_ref().is_some_and(|b| b.configured)
                && let Some(payload) = state.pending_present.take()
            {
                state.apply_present(&qh, payload);
            }

            if conn.flush().is_err() {
                return;
            }

            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` points to 2 valid `pollfd` structs.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                drop(guard);
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if pfds[1].revents & libc::POLLIN != 0 {
                drain_pipe(&wake_read);
            }
            if pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                if guard.read().is_err() {
                    return;
                }
            } else {
                drop(guard);
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            (): &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } => match interface.as_str() {
                    "wl_compositor" if state.compositor.is_none() => {
                        state.compositor = Some(registry.bind(name, version.clamp(1, 5), qh, ()));
                    }
                    "wl_shm" if state.shm.is_none() => {
                        state.shm = Some(registry.bind(name, 1, qh, ()));
                    }
                    "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                        state.layer_shell = Some(registry.bind(name, version.clamp(1, 4), qh, ()));
                    }
                    "wp_viewporter" if state.viewporter.is_none() => {
                        state.viewporter = Some(registry.bind(name, 1, qh, ()));
                    }
                    "xdg_activation_v1" if state.activation.is_none() => {
                        state.activation = Some(registry.bind(name, 1, qh, ()));
                    }
                    "wl_seat" if state.seat.is_none() => {
                        state.seat = Some(registry.bind(name, version.clamp(1, 7), qh, ()));
                        state.hands.sit(state.seat.as_ref(), qh);
                    }
                    "zwp_tablet_manager_v2" => {
                        state.hands.manage(registry.bind(name, 1, qh, ()));
                        state.hands.sit(state.seat.as_ref(), qh);
                    }
                    "wl_output" => {
                        let output = registry.bind(name, version.clamp(2, 4), qh, name);
                        state.outputs.push(OutputEntry {
                            global_name: name,
                            output,
                            connector: None,
                        });
                    }
                    _ => {}
                },
                wl_registry::Event::GlobalRemove { name } => {
                    state.outputs.retain(|o| o.global_name != name);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, u32> for State {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            &global_name: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_output::Event::Name { name } = event
                && let Some(entry) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.global_name == global_name)
            {
                entry.connector = Some(name);
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for State {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            (): &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
            {
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                } else if !caps.contains(wl_seat::Capability::Pointer)
                    && let Some(ptr) = state.pointer.take()
                {
                    ptr.release();
                }
                let touches = caps.contains(wl_seat::Capability::Touch);
                state.hands.touch(seat, touches, qh);
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for State {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            (): &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Enter {
                    surface,
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.pointer_on_bar =
                        state.bar.as_ref().is_some_and(|b| b.wl_surface == surface);
                    if state.pointer_on_bar {
                        state.move_to((surface_x as f32, surface_y as f32));
                    }
                }
                wl_pointer::Event::Leave { .. } => {
                    state.pointer_on_bar = false;
                }
                wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } if state.pointer_on_bar => {
                    state.move_to((surface_x as f32, surface_y as f32));
                }
                wl_pointer::Event::Button {
                    serial,
                    button,
                    state: WEnum::Value(btn_state),
                    ..
                } if state.pointer_on_bar => {
                    let wire_btn = match button {
                        0x110 => 1, // BTN_LEFT
                        0x112 => 2, // BTN_MIDDLE
                        0x111 => 3, // BTN_RIGHT
                        _ => return,
                    };
                    let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                    if pressed {
                        state.ask_to_raise(serial, qh);
                    }
                    state.turn(wire_btn, pressed);
                }
                wl_pointer::Event::Axis {
                    axis: WEnum::Value(axis),
                    value,
                    ..
                } if state.pointer_on_bar => {
                    let (dx, dy) = match axis {
                        wl_pointer::Axis::VerticalScroll => (0.0, -(value as f32)),
                        wl_pointer::Axis::HorizontalScroll => (value as f32, 0.0),
                        _ => return,
                    };
                    let _ = state.events_tx.send(BarPointerEvent::Scroll {
                        x: state.pointer_pos.0,
                        y: state.pointer_pos.1,
                        dx,
                        dy,
                    });
                }
                _ => {}
            }
        }
    }

    impl Dispatch<xdg_activation_token_v1::XdgActivationTokenV1, ()> for State {
        fn event(
            state: &mut Self,
            proxy: &xdg_activation_token_v1::XdgActivationTokenV1,
            event: xdg_activation_token_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_activation_token_v1::Event::Done { token } = event {
                let _ = state.events_tx.send(BarPointerEvent::Activate(token));
                proxy.destroy();
            }
        }
    }

    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
        fn event(
            state: &mut Self,
            layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => {
                    layer.ack_configure(serial);
                    if let Some(bar) = state.bar.as_mut() {
                        bar.configured = true;
                        if width > 0 {
                            bar.configured_w = width;
                            state.configured_w.store(width, Ordering::Release);
                        }
                        if height > 0 {
                            bar.configured_h = height;
                        }
                    }
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    if let Some(bar) = state.bar.take() {
                        bar.destroy();
                    }
                    state.pointer_on_bar = false;
                    state.mapped.store(false, Ordering::Release);
                    state.configured_w.store(0, Ordering::Release);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for State {
        fn event(
            _: &mut Self,
            _: &wl_buffer::WlBuffer,
            event: wl_buffer::Event,
            busy: &Arc<AtomicBool>,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_buffer::Event::Release) {
                busy.store(false, Ordering::Release);
            }
        }
    }

    delegate_noop!(State: ignore wl_compositor::WlCompositor);
    delegate_noop!(State: ignore wl_shm::WlShm);
    delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(State: ignore wl_surface::WlSurface);
    delegate_noop!(State: ignore wl_region::WlRegion);
    delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
    delegate_noop!(State: ignore xdg_activation_v1::XdgActivationV1);
    delegate_noop!(State: ignore wp_viewporter::WpViewporter);
    delegate_noop!(State: ignore wp_viewport::WpViewport);
}

// ================================================================================================
// Linux X11 (`_NET_WM_STRUT_PARTIAL`) implementation
// ================================================================================================

#[cfg(target_os = "linux")]
mod x11 {
    use winit::window::Window;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, PropMode,
        WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::{BarEdge, BarReserve};

    #[derive(Default)]
    pub(super) struct X11BarStrut {
        conn: Option<RustConnection>,
        win: Option<u32>,
    }

    impl X11BarStrut {
        pub(super) fn sync(&mut self, window: &Window, reserve: BarReserve) {
            if !reserve.is_active() {
                self.destroy();
                return;
            }
            let Some(edge) = reserve.edge else {
                self.destroy();
                return;
            };
            let Some(monitor) = window.current_monitor() else {
                return;
            };
            let mon_pos = monitor.position();

            if self.conn.is_none() {
                let Ok((conn, screen_num)) = RustConnection::connect(None) else {
                    return;
                };
                let root = conn.setup().roots[screen_num].root;
                let Ok(win) = conn.generate_id() else {
                    return;
                };
                let x = i16::try_from(mon_pos.x).unwrap_or(0);
                let y = i16::try_from(mon_pos.y).unwrap_or(0);
                if conn
                    .create_window(
                        x11rb::COPY_DEPTH_FROM_PARENT,
                        win,
                        root,
                        x,
                        y,
                        1,
                        1,
                        0,
                        WindowClass::INPUT_ONLY,
                        x11rb::COPY_FROM_PARENT,
                        &CreateWindowAux::new(),
                    )
                    .is_err()
                {
                    return;
                }
                let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new());
                if let (Ok(wm_type), Ok(dock)) = (
                    intern(&conn, b"_NET_WM_WINDOW_TYPE"),
                    intern(&conn, b"_NET_WM_WINDOW_TYPE_DOCK"),
                ) {
                    let _ = conn.change_property32(
                        PropMode::REPLACE,
                        win,
                        wm_type,
                        AtomEnum::ATOM,
                        &[dock],
                    );
                }
                let _ = conn.map_window(win);
                self.conn = Some(conn);
                self.win = Some(win);
            }

            let (Some(conn), Some(win)) = (&self.conn, self.win) else {
                return;
            };
            // The screen may have grown since the connection was made
            let root = conn.setup().roots.first().map_or(0, |screen| screen.root);
            let screen = conn
                .get_geometry(root)
                .ok()
                .and_then(|got| got.reply().ok());
            let Some(screen) = screen else {
                return;
            };
            let part = |monitor: &winit::monitor::MonitorHandle| {
                let (at, size) = (monitor.position(), monitor.size());
                (at.x, at.y, size.width, size.height)
            };
            let others: Vec<_> = window.available_monitors().map(|m| part(&m)).collect();
            let (own, high) = (part(&monitor), screen.height.into());
            let partial = strut(own, &others, high, edge, reserve.thickness_px);
            if let Ok(atom) = intern(conn, b"_NET_WM_STRUT_PARTIAL") {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    atom,
                    AtomEnum::CARDINAL,
                    &partial,
                );
            }
            if let Ok(atom) = intern(conn, b"_NET_WM_STRUT") {
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win,
                    atom,
                    AtomEnum::CARDINAL,
                    &partial[..4],
                );
            }
            let _ = conn.flush();
        }

        fn destroy(&mut self) {
            if let (Some(conn), Some(win)) = (self.conn.take(), self.win.take()) {
                let _ = conn.destroy_window(win);
                let _ = conn.flush();
            }
        }
    }

    impl Drop for X11BarStrut {
        fn drop(&mut self) {
            self.destroy();
        }
    }

    /// A monitor's left, top, width, and height on the screen.
    type Part = (i32, i32, u32, u32);

    /// The strut of a bar as thick as `thickness` along `edge` of the monitor `own`, on a screen as
    /// high as `screen`. It counts from the edge of the screen, which has all the `monitors` on it, and
    /// not from the monitor's: of one shorter than its neighbor, what is left there is counted too. All
    /// zero where another monitor lies in between, which would lose its room with it.
    ///
    /// In it are left, right, top, and bottom, then from where to where each reaches.
    fn strut(
        own: Part,
        monitors: &[Part],
        screen: u32,
        edge: BarEdge,
        thickness: u32,
    ) -> [u32; 12] {
        let sides = |(left, top, width, height): Part| {
            let (left, top) = (left.max(0).unsigned_abs(), top.max(0).unsigned_abs());
            let (right, bottom) = (left.saturating_add(width), top.saturating_add(height));
            (left, top, right, bottom)
        };
        let (left, top, right, bottom) = sides(own);
        let between = monitors.iter().any(|monitor| {
            let other = sides(*monitor);
            let beyond = match edge {
                BarEdge::Top => other.3 <= top,
                BarEdge::Bottom => other.1 >= bottom,
            };
            beyond && other.0 < right && left < other.2
        });
        if between {
            return [0; 12];
        }
        let last = right.saturating_sub(1);
        let above = top.saturating_add(thickness);
        let below = screen.saturating_sub(bottom).saturating_add(thickness);
        match edge {
            BarEdge::Top => [0, 0, above, 0, 0, 0, 0, 0, left, last, 0, 0],
            BarEdge::Bottom => [0, 0, 0, below, 0, 0, 0, 0, 0, 0, left, last],
        }
    }

    #[test]
    fn a_strut_counts_from_the_edge_of_the_screen_and_takes_no_other_monitor() {
        let above = (0, 0, 1920, 1080);
        let below = (0, 1080, 1280, 1024);
        let beside = (1920, 200, 1280, 800);
        let of = |own, edge| {
            let strut = strut(own, &[above, below, beside], 2104, edge, 40);
            match edge {
                BarEdge::Top => (strut[2], strut[8], strut[9]),
                BarEdge::Bottom => (strut[3], strut[10], strut[11]),
            }
        };
        assert_eq!(of(above, BarEdge::Top), (40, 0, 1919));
        assert_eq!(of(below, BarEdge::Top), (0, 0, 0));
        assert_eq!(of(below, BarEdge::Bottom), (40, 0, 1279));
        assert_eq!(of(above, BarEdge::Bottom), (0, 0, 0));
        assert_eq!(of(beside, BarEdge::Top), (240, 1920, 3199));
        assert_eq!(of(beside, BarEdge::Bottom), (1144, 1920, 3199));
    }

    fn intern(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
        conn.intern_atom(false, name)
            .map_err(|e| e.to_string())?
            .reply()
            .map(|r| r.atom)
            .map_err(|e| e.to_string())
    }
}

// ================================================================================================
// Windows (`SHAppBarMessage`) implementation
// ================================================================================================

#[cfg(target_os = "windows")]
mod win {
    //! The bar's room on Windows, and the window over all of the room there is.
    //!
    //! The room is an app bar's: a hidden window that the shell keeps an edge of the monitor free
    //! for. It takes that from the work area, which a maximized window fills. So the window is not
    //! maximized in the mode but laid over the work area and the bar's room together, and follows
    //! both. The shell tells the app bar when the taskbar moves, and every window when it starts
    //! anew, after which it knows of no app bar.

    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};

    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_POSCHANGED,
        APPBARDATA, SHAppBarMessage,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowPlacement, GetWindowRect,
        RegisterClassExW, RegisterWindowMessageW, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE,
        SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
        WINDOWPLACEMENT, WM_APP, WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use winit::window::Window;

    use super::{BarEdge, BarReserve, Room, bar_room, whole_room};

    /// What the shell tells an app bar with.
    const FROM_THE_SHELL: u32 = WM_APP + 1;
    /// How often the taskbar or another app bar has moved.
    static MOVES: AtomicU32 = AtomicU32::new(0);
    /// How often the shell has started.
    static STARTS: AtomicU32 = AtomicU32::new(0);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// The message a shell that starts sends to every window.
    fn shell_starts() -> u32 {
        static MESSAGE: OnceLock<u32> = OnceLock::new();
        // SAFETY: the name ends in a zero.
        *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
    }

    unsafe extern "system" fn hear(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if message == FROM_THE_SHELL && u32::try_from(w) == Ok(ABN_POSCHANGED) {
            MOVES.fetch_add(1, Ordering::Relaxed);
        } else if message != 0 && message == shell_starts() {
            STARTS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the arguments are those the system called with.
        unsafe { DefWindowProcW(hwnd, message, w, l) }
    }

    /// A hidden window which hears the shell, zero where there is none to be had.
    fn listener() -> isize {
        let class = wide("SelkiesBarRoom");
        // SAFETY: the class and the window are described in full, with a name that ends in a zero
        // and a procedure that lives as long as the program. A class that is there already is ours.
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let described = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(hear),
                hInstance: module,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassExW(&raw const described);
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                module,
                std::ptr::null(),
            ) as isize
        }
    }

    const fn rect((left, top, right, bottom): Room) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    const fn room(rect: &RECT) -> Room {
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    fn handle(window: &Window) -> Option<HWND> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// The monitor a window is on, whole and without what the shell keeps free.
    fn monitor_of(hwnd: HWND) -> Option<(Room, Room)> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: rect((0, 0, 0, 0)),
            rcWork: rect((0, 0, 0, 0)),
            dwFlags: 0,
        };
        // SAFETY: `info` says its own size, and the window is there.
        let known = unsafe {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &raw mut info)
        };
        (known != 0).then(|| (room(&info.rcMonitor), room(&info.rcWork)))
    }

    fn place_of(hwnd: HWND) -> Option<Room> {
        let mut at = rect((0, 0, 0, 0));
        // SAFETY: the window is there, and `at` is written.
        (unsafe { GetWindowRect(hwnd, &raw mut at) } != 0).then(|| room(&at))
    }

    #[derive(Default)]
    pub(super) struct WinAppBar {
        hwnd: isize,
        registered: bool,
        /// The edge, the thickness and the monitor room was last asked for.
        asked: Option<(BarEdge, u32, Room)>,
        /// The moves and the starts of the shell by then.
        heard: (u32, u32),
        /// The room the shell gave.
        given: Option<Room>,
        covers: bool,
        /// How the window stood before it covered everything.
        before: Option<WINDOWPLACEMENT>,
        /// Where the window was to be laid, and where it then was.
        laid: Option<(Room, Room)>,
    }

    impl WinAppBar {
        /// Has the window cover all the room there is from here on.
        pub(super) fn cover(&mut self, window: &Window) {
            self.covers = true;
            self.follow(window);
        }

        /// Puts the window back as it stood.
        pub(super) fn uncover(&mut self, window: &Window) {
            self.covers = false;
            self.laid = None;
            let (Some(mut before), Some(hwnd)) = (self.before.take(), handle(window)) else {
                return;
            };
            if window.is_minimized() == Some(true) {
                if before.showCmd == SW_SHOWMAXIMIZED as u32 {
                    before.flags |= WPF_RESTORETOMAXIMIZED;
                }
                before.showCmd = SW_SHOWMINNOACTIVE as u32;
            }
            // SAFETY: what is given back is what the system said of this window.
            unsafe { SetWindowPlacement(hwnd, &raw const before) };
        }

        pub(super) fn sync(&mut self, window: &Window, reserve: BarReserve) {
            // A window that is away needs no room: Win+D would leave an empty strip.
            let away = window.is_minimized() == Some(true);
            match reserve.edge.filter(|_| reserve.is_active() && !away) {
                Some(edge) => {
                    if let Some((monitor, _)) = handle(window).and_then(monitor_of) {
                        self.reserve(edge, reserve.thickness_px, monitor);
                    }
                }
                None => self.remove(),
            }
            self.follow(window);
        }

        /// Keeps `thickness` at the monitor's edge free, beside the taskbar where that is there too.
        fn reserve(&mut self, edge: BarEdge, thickness: u32, monitor: Room) {
            let heard = (
                MOVES.load(Ordering::Relaxed),
                STARTS.load(Ordering::Relaxed),
            );
            let asked = Some((edge, thickness, monitor));
            if self.asked == asked && self.heard == heard {
                return;
            }
            if self.heard.1 != heard.1 {
                self.remove();
            }
            (self.asked, self.heard) = (asked, heard);
            if self.hwnd == 0 {
                self.hwnd = listener();
            }
            if self.hwnd == 0 {
                return;
            }
            let mut bar = self.described(edge, bar_room(monitor, edge, thickness));
            // SAFETY: `bar` says its own size and names a window of ours.
            unsafe {
                if !self.registered {
                    self.registered = SHAppBarMessage(ABM_NEW, &raw mut bar) != 0;
                }
                if !self.registered {
                    // No shell runs; the next one says so.
                    return;
                }
                SHAppBarMessage(ABM_QUERYPOS, &raw mut bar);
                // The shell moves the edge that is in the way alone.
                bar.rc = rect(bar_room(room(&bar.rc), edge, thickness));
                if self.given != Some(room(&bar.rc)) {
                    SHAppBarMessage(ABM_SETPOS, &raw mut bar);
                    self.given = Some(room(&bar.rc));
                }
            }
        }

        fn described(&self, edge: BarEdge, at: Room) -> APPBARDATA {
            APPBARDATA {
                cbSize: size_of::<APPBARDATA>() as u32,
                hWnd: self.hwnd as HWND,
                uCallbackMessage: FROM_THE_SHELL,
                uEdge: match edge {
                    BarEdge::Top => ABE_TOP,
                    BarEdge::Bottom => ABE_BOTTOM,
                },
                rc: rect(at),
                lParam: 0,
            }
        }

        fn remove(&mut self) {
            (self.asked, self.given) = (None, None);
            if self.registered {
                let mut bar = self.described(BarEdge::Top, (0, 0, 0, 0));
                // SAFETY: `bar` says its own size and names a window of ours.
                unsafe { SHAppBarMessage(ABM_REMOVE, &raw mut bar) };
                self.registered = false;
            }
            if self.hwnd != 0 {
                // SAFETY: the window was made on this thread, which every call here comes from.
                unsafe { DestroyWindow(self.hwnd as HWND) };
                self.hwnd = 0;
            }
        }

        /// Lays a window that covers everything over the room there is by now.
        fn follow(&mut self, window: &Window) {
            if !self.covers || window.is_minimized() == Some(true) || window.fullscreen().is_some()
            {
                return;
            }
            let Some(hwnd) = handle(window) else { return };
            if self.before.is_none() {
                let mut before = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    // SAFETY: zero is a value of each of its fields.
                    ..unsafe { std::mem::zeroed() }
                };
                // SAFETY: `before` says its own size, and the window is there.
                if unsafe { GetWindowPlacement(hwnd, &raw mut before) } != 0 {
                    self.before = Some(before);
                }
            }
            if window.is_maximized() {
                window.set_maximized(false);
            }
            let Some((_, work)) = monitor_of(hwnd) else {
                return;
            };
            let whole = whole_room(work, self.given);
            // Where the system made something else of it, that stands until one of the two changes.
            if place_of(hwnd).is_some_and(|at| self.laid == Some((whole, at))) {
                return;
            }
            let (left, top, right, bottom) = whole;
            // SAFETY: the window is there.
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    left,
                    top,
                    right - left,
                    bottom - top,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                );
            }
            self.laid = place_of(hwnd).map(|at| (whole, at));
        }
    }

    impl Drop for WinAppBar {
        fn drop(&mut self) {
            self.remove();
        }
    }

    #[cfg(test)]
    mod tests {
        use std::time::{Duration, Instant};

        use selkies_client_core::chop::ChopMask;
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WindowFromPoint};
        use winit::application::ApplicationHandler;
        use winit::dpi::{PhysicalPosition, PhysicalSize};
        use winit::event::{ElementState, WindowEvent};
        use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
        use winit::platform::windows::EventLoopBuilderExtWindows as _;
        use winit::window::{WindowId, WindowLevel};

        use super::*;
        use crate::clickthrough::ClickThrough;

        /// A seamless window over another one, clicked in the turns that are left of `points`.
        struct Walk {
            windows: Option<(Window, Window, WinAppBar)>,
            /// Where to click, and whether the seamless window is to get that one.
            points: Vec<((i32, i32), bool)>,
            clicked: Option<Instant>,
        }

        impl ApplicationHandler for Walk {
            fn resumed(&mut self, events: &ActiveEventLoop) {
                let attributes = Window::default_attributes()
                    .with_decorations(false)
                    .with_position(PhysicalPosition::new(100, 120))
                    .with_inner_size(PhysicalSize::new(640, 400));
                let window = events.create_window(attributes.clone()).expect("a window");
                walk(&window);
                window.set_maximized(true);
                walk(&window);
                let under = events.create_window(attributes).expect("another window");
                let mut bar = WinAppBar::default();
                self.points = masked(&window, &under, &mut bar);
                self.windows = Some((window, under, bar));
            }

            fn about_to_wait(&mut self, events: &ActiveEventLoop) {
                match (self.clicked, self.points.last()) {
                    (_, None) => events.exit(),
                    (None, Some(&(at, _))) => {
                        click(at);
                        self.clicked = Some(Instant::now());
                    }
                    (Some(since), Some(point)) => {
                        assert!(since.elapsed() < Duration::from_secs(5), "lost: {point:?}");
                    }
                }
                let soon = Instant::now() + Duration::from_millis(50);
                events.set_control_flow(ControlFlow::WaitUntil(soon));
            }

            fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
                let WindowEvent::MouseInput { state, .. } = event else {
                    return;
                };
                if state == ElementState::Released
                    && self.clicked.take().is_some()
                    && let Some((point, wanted)) = self.points.pop()
                    && let Some((window, ..)) = &self.windows
                {
                    println!("a click at {point:?}, on the mask: {wanted}");
                    assert_eq!(id == window.id(), wanted, "a click at {point:?}");
                }
            }
        }

        fn click((x, y): (i32, i32)) {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
            };
            let input = |flags, dx, dy| INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // SAFETY: takes and returns plain numbers.
            let screen = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
            let whole = |at: i32, side: i32| (at * 65536 + 32768) / side;
            let inputs = [
                input(
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    whole(x, screen.0),
                    whole(y, screen.1),
                ),
                input(MOUSEEVENTF_LEFTDOWN, 0, 0),
                input(MOUSEEVENTF_LEFTUP, 0, 0),
            ];
            let count = inputs.len() as u32;
            // SAFETY: the list is as long as it says, of entries as large as it says.
            let sent = unsafe { SendInput(count, inputs.as_ptr(), size_of::<INPUT>() as i32) };
            assert_eq!(sent, count, "the desktop takes the click");
        }

        /// Lays `window` over `under` as seamless mode does, with a mask of two windows on a remote
        /// desktop twice as wide. Where to click then, and whether `window` is to get that click.
        fn masked(window: &Window, under: &Window, bar: &mut WinAppBar) -> Vec<((i32, i32), bool)> {
            let hwnd = handle(window).expect("a handle");
            bar.cover(window);
            let (left, top, right, bottom) = place_of(hwnd).expect("a place");
            under.set_outer_position(PhysicalPosition::new(left, top));
            let _ = under.request_inner_size(window.inner_size());
            under.set_window_level(WindowLevel::AlwaysOnTop);
            window.set_window_level(WindowLevel::AlwaysOnTop);

            let (width, height) = (
                (right - left).cast_unsigned(),
                (bottom - top).cast_unsigned(),
            );
            let side = |pixels: u32| i32::try_from(pixels).expect("a side");
            let (w, h) = (side(width), side(height));
            let remote = [(0, 0, w, h), (w, h, w / 2, h / 2)];
            let mask = ChopMask::from_rects(
                u16::try_from(width * 2).expect("a width"),
                u16::try_from(height * 2).expect("a height"),
                &remote,
            );
            let sides = (width * 2, height * 2);
            let parts =
                crate::desktop::map_chop_to_window(&mask, sides.0, sides.1, width, height, None);
            assert!(ClickThrough::new().apply_parts(window, (width, height), parts));

            let at = |x: i32, y: i32| (left + w * x / 8, top + h * y / 8);
            // They are clicked from the last one on, those on the mask first: a click on the window
            // below may bring it in front of this one, as both stay on top.
            let points = [
                (at(6, 2), false),
                (at(7, 7), false),
                (at(2, 6), false),
                (at(5, 5), true),
                (at(2, 2), true),
            ];
            for ((x, y), wanted) in points {
                // SAFETY: takes a point and gives back a window that is only compared.
                let found = unsafe { WindowFromPoint(POINT { x, y }) };
                assert_eq!(found == hwnd, wanted, "the window at {x} {y}");
                if !wanted {
                    assert_eq!(Some(found), handle(under), "the window at {x} {y}");
                }
            }
            points.to_vec()
        }

        /// Seamless mode from its beginning to its end, on a window as it stands.
        fn walk(window: &Window) {
            let hwnd = handle(window).expect("a handle");
            let at = || place_of(hwnd).expect("a place");
            let (before, maximized) = (at(), window.is_maximized());
            let (monitor, work) = monitor_of(hwnd).expect("a monitor");
            let top = BarReserve {
                edge: Some(BarEdge::Top),
                thickness_px: 40,
            };
            let mut bar = WinAppBar::default();
            bar.cover(window);
            assert_eq!(at(), work);
            assert!(!window.is_maximized());

            bar.sync(window, top);
            let given = bar.given.expect("room");
            assert_eq!(given.3 - given.1, 40);
            assert_eq!(at(), work, "the room is the client's own");
            window.set_outer_position(PhysicalPosition::new(300, 300));
            bar.sync(window, top);
            assert_eq!(at(), work, "it is laid back");

            // SAFETY: the window is this thread's own.
            unsafe { SendMessageW(bar.hwnd as HWND, shell_starts(), 0, 0) };
            bar.sync(window, top);
            assert!(bar.registered && bar.given == Some(given), "a new shell");

            window.set_minimized(true);
            bar.sync(window, top);
            assert!(!bar.registered && bar.given.is_none(), "it is away");
            window.set_minimized(false);
            bar.sync(window, top);
            assert!(bar.registered);
            assert_eq!(at(), work);

            bar.sync(window, BarReserve::default());
            assert!(!bar.registered);
            bar.uncover(window);
            assert_eq!((at(), window.is_maximized()), (before, maximized));
            region_lies_on_the_picture(window);
            println!("monitor {monitor:?}, work {work:?}, room {given:?}, before {before:?}");
        }

        /// The click region counts from the picture's corner, which is not a maximized window's.
        fn region_lies_on_the_picture(window: &Window) {
            use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, GetWindowRgnBox};
            let hwnd = handle(window).expect("a handle");
            let mut region = ClickThrough::new();
            assert!(region.apply(window, Some(&[(10, 20, 30, 40)])));
            let (mut cut, mut origin) = (rect((0, 0, 0, 0)), POINT { x: 10, y: 20 });
            // SAFETY: the window is there, and both are written.
            unsafe {
                assert_ne!(GetWindowRgnBox(hwnd, &raw mut cut), 0);
                assert_ne!(ClientToScreen(hwnd, &raw mut origin), 0);
            }
            let at = place_of(hwnd).expect("a place");
            assert_eq!((at.0 + cut.left, at.1 + cut.top), (origin.x, origin.y));
            assert_eq!((cut.right - cut.left, cut.bottom - cut.top), (30, 40));
            region.clear(window);
        }

        #[test]
        #[ignore = "opens a window, moves the desktop's work area, and clicks"]
        fn a_window_covers_the_room_there_is_and_clicks_beside_its_mask_go_past() {
            let events = EventLoop::builder().with_any_thread(true).build();
            events
                .expect("an event loop")
                .run_app(&mut Walk {
                    windows: None,
                    points: Vec::new(),
                    clicked: None,
                })
                .expect("a run");
        }

        #[test]
        fn the_shell_is_heard() {
            let mut bar = WinAppBar {
                hwnd: listener(),
                ..WinAppBar::default()
            };
            assert_ne!(bar.hwnd, 0);
            let heard = || {
                (
                    MOVES.load(Ordering::Relaxed),
                    STARTS.load(Ordering::Relaxed),
                )
            };
            let before = heard();
            let tell = |message: u32, w: u32| {
                // SAFETY: the window is this thread's own.
                unsafe { SendMessageW(bar.hwnd as HWND, message, w as WPARAM, 0) };
            };
            tell(FROM_THE_SHELL, ABN_POSCHANGED);
            assert_eq!(heard(), (before.0 + 1, before.1));
            tell(shell_starts(), 0);
            assert_eq!(heard(), (before.0 + 1, before.1 + 1));
            tell(FROM_THE_SHELL, ABN_POSCHANGED + 1);
            assert_eq!(heard(), (before.0 + 1, before.1 + 1));
            bar.remove();
            assert_eq!(bar.hwnd, 0);
            // The class is there by now
            assert_ne!(
                WinAppBar {
                    hwnd: listener(),
                    ..WinAppBar::default()
                }
                .hwnd,
                0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_covers_the_bars_room_and_leaves_the_taskbar() {
        let monitor = (0, 0, 1920, 1080);
        let top = bar_room(monitor, BarEdge::Top, 40);
        assert_eq!(top, (0, 0, 1920, 40));
        // The taskbar at the bottom, the bar on the top
        assert_eq!(whole_room((0, 0, 1920, 1032), None), (0, 0, 1920, 1032));
        assert_eq!(
            whole_room((0, 40, 1920, 1032), Some(top)),
            (0, 0, 1920, 1032)
        );
        // The work area does not know of the bar yet
        assert_eq!(
            whole_room((0, 0, 1920, 1032), Some(top)),
            (0, 0, 1920, 1032)
        );
        // Both at the bottom: the shell lifts the bar over the taskbar
        let over = bar_room((0, 1000, 1920, 1032), BarEdge::Bottom, 40);
        assert_eq!(over, (0, 1000, 1920, 1032), "no more than is left");
        let over = bar_room((0, 0, 1920, 1032), BarEdge::Bottom, 40);
        assert_eq!(over, (0, 992, 1920, 1032));
        assert_eq!(
            whole_room((0, 0, 1920, 992), Some(over)),
            (0, 0, 1920, 1032)
        );
        // The taskbar at the left
        let beside = bar_room((62, 0, 1920, 1080), BarEdge::Top, 40);
        assert_eq!(
            whole_room((62, 40, 1920, 1080), Some(beside)),
            (62, 0, 1920, 1080)
        );
        // The window was taken to a monitor on the left, the bar is not there yet
        let left = (-1280, 0, 0, 1024);
        assert_eq!(whole_room(left, Some(top)), left);
    }
}
