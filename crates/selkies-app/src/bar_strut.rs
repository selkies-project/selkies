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

        #[cfg(target_os = "windows")]
        self.backend.sync(window, reserve);

        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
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
                        state.pointer_pos = (surface_x as f32, surface_y as f32);
                        let _ = state.events_tx.send(BarPointerEvent::Motion {
                            x: state.pointer_pos.0,
                            y: state.pointer_pos.1,
                        });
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
                    state.pointer_pos = (surface_x as f32, surface_y as f32);
                    let _ = state.events_tx.send(BarPointerEvent::Motion {
                        x: state.pointer_pos.0,
                        y: state.pointer_pos.1,
                    });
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
                    if pressed
                        && let (Some(act), Some(seat), Some(bar)) =
                            (&state.activation, &state.seat, &state.bar)
                    {
                        let token = act.get_activation_token(qh, ());
                        token.set_serial(serial, seat);
                        token.set_surface(&bar.wl_surface);
                        token.commit();
                    }
                    let _ = state.events_tx.send(BarPointerEvent::Button {
                        x: state.pointer_pos.0,
                        y: state.pointer_pos.1,
                        button: wire_btn,
                        pressed,
                    });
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
            let mon_size = monitor.size();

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
            let start_x = u32::try_from(mon_pos.x.max(0)).unwrap_or(0);
            let end_x = start_x.saturating_add(mon_size.width.saturating_sub(1));
            let t = reserve.thickness_px;
            // [left, right, top, bottom, left_start_y, left_end_y, right_start_y, right_end_y,
            //  top_start_x, top_end_x, bottom_start_x, bottom_end_x]
            let partial: [u32; 12] = match edge {
                BarEdge::Top => [0, 0, t, 0, 0, 0, 0, 0, start_x, end_x, 0, 0],
                BarEdge::Bottom => [0, 0, 0, t, 0, 0, 0, 0, 0, 0, start_x, end_x],
            };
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
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::Shell::{
        ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
        SHAppBarMessage,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use winit::window::Window;

    use super::{BarEdge, BarReserve};

    #[derive(Default)]
    pub(super) struct WinAppBar {
        hwnd: isize,
        registered: bool,
    }

    impl WinAppBar {
        pub(super) fn sync(&mut self, window: &Window, reserve: BarReserve) {
            if !reserve.is_active() {
                self.remove();
                return;
            }
            let Some(edge) = reserve.edge else {
                self.remove();
                return;
            };
            let Some(monitor) = window.current_monitor() else {
                return;
            };
            let pos = monitor.position();
            let size = monitor.size();

            if self.hwnd == 0 {
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                // SAFETY: creating a hidden tool window to own the AppBar registration.
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        class.as_ptr(),
                        std::ptr::null(),
                        WS_POPUP,
                        pos.x,
                        pos.y,
                        1,
                        1,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                if hwnd.is_null() {
                    return;
                }
                self.hwnd = hwnd as isize;
            }

            let hwnd = self.hwnd as HWND;
            let mut appbar = APPBARDATA {
                cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                hWnd: hwnd,
                uCallbackMessage: 0,
                uEdge: match edge {
                    BarEdge::Top => ABE_TOP,
                    BarEdge::Bottom => ABE_BOTTOM,
                },
                rc: RECT {
                    left: pos.x,
                    top: match edge {
                        BarEdge::Top => pos.y,
                        BarEdge::Bottom => {
                            pos.y + (size.height as i32) - (reserve.thickness_px as i32)
                        }
                    },
                    right: pos.x + (size.width as i32),
                    bottom: match edge {
                        BarEdge::Top => pos.y + (reserve.thickness_px as i32),
                        BarEdge::Bottom => pos.y + (size.height as i32),
                    },
                },
                lParam: 0,
            };

            if !self.registered {
                // SAFETY: `appbar` is properly initialized with `cbSize` and a valid `HWND`.
                unsafe { SHAppBarMessage(ABM_NEW, &mut appbar) };
                self.registered = true;
            }
            // SAFETY: querying and applying the monitor-edge workarea reservation.
            unsafe {
                SHAppBarMessage(ABM_QUERYPOS, &mut appbar);
                SHAppBarMessage(ABM_SETPOS, &mut appbar);
            }
        }

        fn remove(&mut self) {
            if self.registered && self.hwnd != 0 {
                let mut appbar = APPBARDATA {
                    cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                    hWnd: self.hwnd as HWND,
                    uCallbackMessage: 0,
                    uEdge: 0,
                    rc: RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    },
                    lParam: 0,
                };
                // SAFETY: removing our previously registered AppBar.
                unsafe { SHAppBarMessage(ABM_REMOVE, &mut appbar) };
                self.registered = false;
            }
            if self.hwnd != 0 {
                // SAFETY: destroying our hidden AppBar window.
                unsafe { DestroyWindow(self.hwnd as HWND) };
                self.hwnd = 0;
            }
        }
    }

    impl Drop for WinAppBar {
        fn drop(&mut self) {
            self.remove();
        }
    }
}
