/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The handle to the process's one compositor: the commands it takes to the compositor's thread
//! ([`super::thread`]), the state that thread publishes back, and who owns each display's capture.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use gbm::{BufferObjectFlags, Format as GbmFormat};

use crate::capturer::adapters::parse_auto_gpu;
use crate::encoders::Codec;
use crate::error::Error;
use crate::render_node::{auto_render_node, auto_select_render_node};
use crate::wayland::thread::{
    WaylandThreadConfig, gl_renderer_name, gpu_exposed, gpu_render_init, run_wayland_thread,
};
use crate::{
    CaptureSettings, LiveTunables, MAX_CAPTURE_DIM, PenSample, SHUTDOWN, computer_use, wayland, wm,
};

/// One live output as `(id, x, y, width, height, scale, capturing)`. Sizes are physical
/// pixels and `(x, y)` is the layout offset.
pub type OutputDesc = (u32, i32, i32, i32, i32, f64, bool);

/// One mapped window as `(window_id, title, app_id, output_id, parked)`. A parked window
/// has no output yet — a nested session's spare screens.
pub type WindowDesc = (u32, String, String, u32, bool);

/// Control messages sent from the `Compositor` handle's methods to the compositor thread.
///
/// Every interaction with a running capture crosses the thread boundary as one of these variants
/// over the command channel: starting and stopping, injecting keyboard / pointer input, swapping
/// the xkb keymap, serving the clipboard, changing live rate and per-frame tunables, and the
/// computer-use queries that read back the screen, cursor, and geometry.
pub enum ThreadCommand {
    /// Start (or in-place reconfigure) the capture bound to output `display_id`.
    /// `callback` receives every frame; `None` starts an internal capture with no consumer
    /// (the built-in recorder taps the delivery layer).
    StartCapture {
        display_id: u32,
        callback: Option<Arc<dyn crate::sink::FrameSink>>,
        settings: Box<CaptureSettings>,
    },
    /// Stop the capture bound to output `display_id` (other displays keep running).
    StopCapture {
        display_id: u32,
    },
    /// Create an additional output: `WxH` physical pixels at fractional `scale`, mapped
    /// into the layout at offset `(x, y)`. Replies false when the id is taken/reserved or
    /// the GPU render target cannot be allocated.
    CreateOutput {
        id: u32,
        width: i32,
        height: i32,
        x: i32,
        y: i32,
        scale: f64,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Create a view: another display over a rectangle of `owner`'s output, capturing it
    /// without publishing a screen of its own. Replies false when the id is taken, the
    /// owner is unknown or itself a view, or the rectangle leaves the owner's output.
    CreateView {
        id: u32,
        owner: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Resize a screen's output in place, keeping its position. Replies false for a view,
    /// an unknown id, or a size that would leave one of the screen's views outside it.
    ResizeOutput {
        id: u32,
        width: i32,
        height: i32,
        scale: f64,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Destroy a secondary output: its capture ends, its windows relocate to the primary
    /// output. Replies false for the primary (id 0) or an unknown id.
    DestroyOutput {
        id: u32,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Remap an existing output (the primary included) to layout offset `(x, y)`: the
    /// Space mapping, the offsets used for absolute input injection and cursor
    /// compositing, and the windows placed on it all follow, and the output is damaged so
    /// the next frames render correctly. Replies false for an unknown id.
    RepositionOutput {
        id: u32,
        x: i32,
        y: i32,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Reply with every live output as `(id, x, y, width, height, scale, capturing)`.
    ListOutputs {
        reply: std::sync::mpsc::Sender<Vec<OutputDesc>>,
    },
    /// Reply with how many displays this backend can back with real content: -1 when
    /// self-compositing (outputs are created on demand), the host compositor's output
    /// count in host-capture mode.
    OutputCapacity {
        reply: std::sync::mpsc::Sender<i64>,
    },
    /// Move the window with the given id onto output `output_id` (fullscreened there).
    MoveWindowToOutput {
        window_id: u32,
        output_id: u32,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Reply with every mapped window as `(window_id, title, app_id, output_id)`.
    ListWindows {
        reply: std::sync::mpsc::Sender<Vec<WindowDesc>>,
    },
    /// Reply with the desktop as the installed window policy holds it; `None` without one.
    DesktopView {
        reply: std::sync::mpsc::Sender<Option<wm::DesktopView>>,
    },
    /// Hand the installed window policy a request about a window it placed, as a taskbar
    /// would; reply whether a policy took it.
    WindowRequest {
        id: wm::WindowId,
        request: wm::Request,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Hand the installed window policy the server's ask for the session's desktop or its
    /// application alone; reply whether a policy took it.
    DesktopMode {
        on: bool,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Tell the window policy whether a client shows the windows apart ([`wm::Event::ShownApart`]).
    ShownApart {
        on: bool,
        reply: std::sync::mpsc::Sender<bool>,
    },
    SetCursorCallback(Option<Arc<dyn crate::sink::CursorSink>>),
    SetClipboardCallback(Arc<dyn crate::sink::ClipboardSink>),
    /// Install the window policy that manages the compositor's windows from here on.
    InstallWindowPolicy(Box<dyn crate::wm::WindowPolicy>),
    /// Start Xwayland for the compositor's X11 clients; `notify` is told its display number.
    StartXwayland {
        notify: Option<std::sync::mpsc::Sender<u32>>,
    },
    /// Server-side clipboard offer: the compositor owns the selection and serves one payload
    /// per `(mime, data)` entry (plus text aliases), so a paste takes the flavor it asks for.
    SetClipboard {
        entries: Vec<(String, Vec<u8>)>,
    },
    KeyboardKey {
        scancode: u32,
        state: u32,
    },
    /// A whole ordered run of key events in one message. Typing a paste one event at a
    /// time costs a channel send and a calloop wake per event, which competes with the
    /// render loop on the same thread; the caller still decides the sequence.
    KeyboardKeys {
        events: Vec<(u32, u32)>,
    },
    /// Set the seat's BASE keymap from a full XKB_KEYMAP_FORMAT_TEXT_V1 string. The
    /// compositor's keymap policy rebuilds on top: overlay binds are re-spliced onto the new
    /// base (same keycodes) and the combined keymap is applied in one swap.
    SetKeymapString(String),
    /// Set the seat's BASE layout from RMLVO names (empty strings = xkbcommon defaults);
    /// replies whether compilation succeeded. Overlay binds rebuild on top as for
    /// `SetKeymapString`.
    SetXkbLayout {
        rules: String,
        model: String,
        layout: String,
        variant: String,
        options: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Resolve keysyms to `(keycode, level)` against the seat keymap, overlay-binding every
    /// keysym the base cannot produce — ONE keymap swap for the whole batch, and a keycode that
    /// is currently pressed is never recycled. `(0, 0)` marks an unbindable keysym. On a host
    /// whose keymap reads the keys ([`Self::GetSeatKeymap`]) they are placed there, none bound. Serves
    /// computer-use only; selkies resolves its own keysyms and injects plain keycodes.
    BindKeysyms {
        keysyms: Vec<u32>,
        reply: std::sync::mpsc::Sender<Vec<(u32, u32)>>,
    },
    /// Bind explicit `(keycode, keysym)` pairs onto the CURRENT base keymap and deliver it,
    /// in one swap. The caller decides the assignment; this only assembles and applies, so the
    /// base is neither re-sent nor recompiled and its reverse map is not rebuilt. Ordered with
    /// key events on the one command channel, so the keys that need the new binds cannot
    /// overtake it — no reply is awaited, and the caller's loop is never blocked on the swap.
    SetKeymapOverlay {
        binds: Vec<(u32, u32)>,
    },
    /// Debug/verification readback: currently pressed xkb keycodes plus the modifier state
    /// bitmask (1 ctrl, 2 shift, 4 alt, 8 logo, 16 caps, 32 num, 64 altgr, 128 level5).
    GetKeyboardState {
        reply: std::sync::mpsc::Sender<(Vec<u32>, u32)>,
    },
    /// Ack once the events of every previously queued command went out on the clients'
    /// sockets, for a caller that next reaches a client by another path (KWin's fake input).
    SyncSeat {
        reply: std::sync::mpsc::Sender<()>,
    },
    /// Type text on the host of a host capture as keys, after the keys queued before it,
    /// binding what its layout lacks; replies whether the host takes text that way.
    TypeHostText {
        text: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Reply with the smithay keyboard's keymap as an XKB_KEYMAP_FORMAT_TEXT_V1 string so a
    /// consumer (selkies) can build its reverse keysym map from the IDENTICAL keymap.
    GetXkbKeymap {
        reply: std::sync::mpsc::Sender<String>,
    },
    /// Reply with the keymap keys are placed in before they reach the seat
    /// ([`crate::wayland::keymap::SeatKeymap`]).
    GetSeatKeymap {
        reply: std::sync::mpsc::Sender<crate::wayland::keymap::SeatKeymap>,
    },
    /// Ack once every previously queued command has been fully processed (the channel is
    /// FIFO). The atexit sweep sends StopCapture + Barrier and waits, so the interpreter never
    /// exits while the calloop thread is still mid-teardown (an NVENC/CUDA session drop racing
    /// process exit segfaults).
    Barrier {
        reply: std::sync::mpsc::Sender<()>,
    },
    /// `motion` numbers the move for `pointer_location` (`WaylandBackend`); zero leaves it
    /// unnumbered.
    PointerMotion {
        x: f64,
        y: f64,
        motion: u64,
    },
    PointerRelativeMotion {
        dx: f64,
        dy: f64,
        motion: u64,
    },
    /// `btn` is an evdev `BTN_` code by contract (e.g. 272 = BTN_LEFT, 273 = BTN_RIGHT,
    /// 274 = BTN_MIDDLE, 0x113 = BTN_SIDE / 0x114 = BTN_EXTRA for back/forward) and is passed
    /// straight through to smithay's pointer.
    PointerButton {
        btn: u32,
        state: u32,
    },
    PointerAxis {
        x: f64,
        y: f64,
    },
    /// A finger's scroll by (dx, dy) physical pixels, as a touchpad delivers it: no discrete
    /// steps, ended by `PointerScrollEnd`.
    PointerScroll {
        dx: f64,
        dy: f64,
    },
    /// The finger lifted: an axis stop, which a toolkit takes as the start of its kinetic
    /// scroll.
    PointerScrollEnd,
    /// A pen's sample, for the seat's tablet.
    Pen(PenSample),
    UpdateCursorConfig {
        render_on_framebuffer: bool,
    },
    /// Recreate the cursor theme handles at a new pixel size — the calloop's compositing
    /// helper (the burned-in cursor) and, through its job channel, the `wl-cursor` worker's
    /// (named-cursor PNG delivery). Replies false for a non-positive size.
    SetCursorSize {
        size: i32,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// On-demand keyframe request (client reconnect / decoder reset) for one display's
    /// capture: forces a send and an IDR even on a static screen.
    RequestIdr {
        display_id: u32,
    },
    /// Every tile of one display's still screen is wanted again.
    RequestStill {
        display_id: u32,
    },
    /// A client lost frame `frame_id` of one display's capture, or its sender withheld it
    /// (`withheld`): the frames after it stop predicting from it, so the next one decodes without a
    /// keyframe.
    InvalidateReference {
        display_id: u32,
        frame_id: u16,
        withheld: bool,
    },
    /// Every client holds frame `frame_id` of one display's capture, or where not `held` was
    /// sent it.
    AcknowledgeReference {
        display_id: u32,
        frame_id: u16,
        held: bool,
    },
    /// The display refresh of one display's capture (`CaptureSettings::display_fps`), 0 for
    /// the stream's own rate.
    UpdateDisplayRate {
        display_id: u32,
        fps: f64,
    },
    /// Live rate-control change for one display's capture (parity with the X11 `rate_dirty`
    /// path). Each field is `None` when that dimension is unchanged.
    UpdateRate {
        display_id: u32,
        bitrate_kbps: Option<i32>,
        vbv_multiplier: Option<f64>,
        fps: Option<f64>,
    },
    /// The rate the path one display's stream crosses carries
    /// (`CaptureSettings::video_link_kbps`).
    UpdateLinkRate {
        display_id: u32,
        link_kbps: i32,
    },
    /// Live per-frame tunables (quality / paint-over / streaming / cursor) for one
    /// display's capture, mirrored to its readback encode thread — no restart.
    UpdateTunables {
        display_id: u32,
        tunables: LiveTunables,
    },
    /// Owned pixels from one output's next render, compressed by the requesting thread.
    CuScreenshot {
        display_id: u32,
        resp: std::sync::mpsc::Sender<Result<computer_use::ScreenshotFrame, String>>,
        canceled: Arc<AtomicBool>,
        deadline: Instant,
    },
    CuCursorPosition {
        resp: std::sync::mpsc::Sender<(f64, f64)>,
    },
    CuGetInfo {
        display_id: u32,
        resp: std::sync::mpsc::Sender<(i32, i32, f64)>,
    },
}

/// The handle to the one long-lived compositor thread. Because calloop, EGL/GBM, and the
/// Wayland display are all thread-affine and the compositor has to keep running to serve its
/// clients even between captures, the backend cannot be a passive object that starts work on
/// demand: constructing it spawns that thread and it stays up for the process lifetime. The
/// struct itself is nothing but the command-channel sender used to drive that thread across
/// the boundary; `ensure_wayland_display` hands out the process-wide one.
pub struct Compositor {
    tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    /// The compositor's pointer, as its thread last published it (`pointer_location`).
    pointer: Arc<crate::wayland::frontend::PointerShare>,
    /// The captured host's clipboard, where its Mutter session carries one (`mutterclip`).
    pub(crate) host_clipboard: Arc<crate::wayland::mutterclip::HostSlot>,
    /// The number the last motion sent was given.
    motions: AtomicU64,
    /// Wakes the calloop after each command send: the command channel itself is drained in
    /// place by the compositor thread (render tick and wake handler), not registered as its
    /// own source, so input never waits behind an in-flight render tick's timer wakeup.
    wake_tx: smithay::reexports::calloop::channel::Sender<()>,
}

/// Refuse a clipboard offer of a type with a NUL byte: a Wayland string holds none, and the event
/// that offers the type panics on one.
pub(crate) fn check_clipboard_types(entries: &[(String, Vec<u8>)]) -> Result<(), Error> {
    match entries.iter().find(|(mime, _)| mime.contains('\0')) {
        Some((mime, _)) => Err(Error::Settings(format!(
            "clipboard type {mime:?} holds a NUL byte"
        ))),
        None => Ok(()),
    }
}

impl Compositor {
    pub(crate) fn send(&self, cmd: ThreadCommand) -> Result<(), String> {
        self.tx.send(cmd).map_err(|e| e.to_string())?;
        let _ = self.wake_tx.send(());
        Ok(())
    }

    /// Register the consumer of cursor images; `None` withdraws it.
    pub fn set_cursor_sink(
        &self,
        sink: Option<Arc<dyn crate::sink::CursorSink>>,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::SetCursorCallback(sink))
            .map_err(|e| Error::Compositor(format!("Failed to set cursor callback: {e}")))
    }

    /// Install the window policy: from here on it decides placement, focus, stacking, frames,
    /// and bindings for every window.
    pub fn install_window_policy(
        &self,
        policy: Box<dyn crate::wm::WindowPolicy>,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::InstallWindowPolicy(policy))
            .map_err(|e| Error::Compositor(format!("Failed to install the window policy: {e}")))
    }

    /// Start Xwayland for X11 clients, managed with the Wayland ones; `notify` receives the
    /// display number once the server is up.
    pub fn start_xwayland(
        &self,
        notify: Option<std::sync::mpsc::Sender<u32>>,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::StartXwayland { notify })
            .map_err(|e| Error::Compositor(format!("Failed to start Xwayland: {e}")))
    }

    /// Register the consumer of what client applications copy to the clipboard.
    pub fn set_clipboard_sink(
        &self,
        sink: Arc<dyn crate::sink::ClipboardSink>,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::SetClipboardCallback(sink))
            .map_err(|e| Error::Compositor(format!("Failed to set clipboard callback: {e}")))
    }
}

impl Compositor {
    /// Construct the backend and spawn the long-lived compositor thread, handing it the
    /// strongest scheduling edge (nice -15) because it drives the calloop, input dispatch, the render
    /// loop, and — on the zero-copy path — the encode itself, all on this single thread, so any
    /// scheduling starvation here surfaces directly as dropped or late frames.
    ///
    /// `socket_name` is the socket it listens on, such as `wayland-0`; `None`, or a name another
    /// compositor holds, takes the first free from `wayland-1`.
    pub fn new(
        width: i32,
        height: i32,
        dri_node: String,
        auto_gpu_selected: bool,
        cursor_size: i32,
        socket_name: Option<String>,
    ) -> Self {
        let (tx, rx) = smithay::reexports::calloop::channel::channel();
        let (wake_tx, wake_rx) = smithay::reexports::calloop::channel::channel();
        let cu_tx = tx.clone();
        let cu_wake_tx = wake_tx.clone();
        let pointer = Arc::new(crate::wayland::frontend::PointerShare::default());
        let pointer_share = pointer.clone();
        let host_clipboard = Arc::new(crate::wayland::mutterclip::HostSlot::default());
        let host_slot = host_clipboard.clone();
        thread::spawn(move || {
            crate::boost_thread_priority(-15);
            run_wayland_thread(WaylandThreadConfig {
                command_rx: rx,
                wake_rx,
                wake_tx: cu_wake_tx,
                command_tx: cu_tx,
                initial_width: width,
                initial_height: height,
                explicit_dri_node: dri_node,
                auto_gpu_selected,
                cursor_size,
                pointer_share,
                host_clipboard: host_slot,
                socket_name,
            });
        });
        Compositor {
            tx,
            wake_tx,
            pointer,
            host_clipboard,
            motions: AtomicU64::new(0),
        }
    }

    /// Where the compositor's pointer is as of its thread's last pass, as `(x, y, scale,
    /// motion)`: physical union-layout coordinates (where `inject_mouse_move` puts it), the
    /// scale of the output under it, by which a relative move's pixels travel physically,
    /// and the number of the last move applied (what `inject_mouse_move` and
    /// `inject_relative_mouse_move` return), so a caller can tell which of its moves the
    /// position includes. An app's warp is included too, since the position is read back
    /// rather than summed from what was injected. None before the first pass and, under host
    /// capture, before its first cursor meta or where the host paints its cursor into the
    /// frames. Never waits on the compositor.
    pub fn pointer_location(&self) -> Option<(f64, f64, f64, u64)> {
        let host = *crate::wayland::pwcapture::HOST_POINTER.lock().unwrap();
        crate::wayland::pwcapture::prefer_host_pointer(host, || self.pointer.read())
            .map(|at| (at.x, at.y, at.scale, at.motion))
    }

    /// Begin a capture with the given frame callback and settings. The target display is
    /// the settings' `display_id` attribute (absent = 0, the primary); each display id runs
    /// at most one capture, independent of every other display's.
    ///
    /// Issuing the start also clears the interpreter-teardown gate: starting from Python proves the
    /// interpreter is live again after a manual atexit sweep.
    pub fn start_capture(
        &self,
        sink: Arc<dyn crate::sink::FrameSink>,
        settings: CaptureSettings,
    ) -> Result<(), Error> {
        let display_id = settings.display_id;

        SHUTDOWN.store(false, Ordering::Relaxed);
        self.send(ThreadCommand::StartCapture {
            display_id,
            callback: Some(sink),
            settings: Box::new(settings),
        })
        .map_err(|e| Error::Compositor(format!("Failed to send start command: {e}")))?;
        Ok(())
    }

    /// Stop the capture bound to `display_id` (default: the primary display).
    pub fn stop_capture(&self, display_id: u32) -> Result<(), Error> {
        self.send(ThreadCommand::StopCapture { display_id })
            .map_err(|e| Error::Compositor(format!("Failed to send stop command: {e}")))?;
        Ok(())
    }

    /// Create an additional output (`WxH` physical pixels at fractional `scale`) mapped into
    /// the layout at offset `(x, y)`; `id` is the display key used by every per-display API.
    /// False when the id is taken, the geometry/scale is invalid, the rectangle overlaps a
    /// live output, or the GPU render target cannot be allocated. Capture reconfigures
    /// (`start_capture` on an existing output) resize without this validation, so a
    /// multi-step relayout must stay overlap-free at every step by caller ordering. A side
    /// past `MAX_CAPTURE_DIM`, the bound capture settings are held to, is an error.
    pub fn create_output(
        &self,
        id: u32,
        width: i32,
        height: i32,
        x: i32,
        y: i32,
        scale: f64,
    ) -> Result<bool, Error> {
        if width > MAX_CAPTURE_DIM || height > MAX_CAPTURE_DIM {
            return Err(Error::Settings(format!(
                "output {width}x{height} is past {MAX_CAPTURE_DIM} pixels a side"
            )));
        }
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::CreateOutput {
            id,
            width,
            height,
            x,
            y,
            scale,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to create output: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Add a display over a rectangle of an existing output, capturing that rectangle
    /// without publishing a screen of its own.
    ///
    /// The session then sees one screen where the client sees several, which is what a
    /// window drag needs: a pointer grab stays inside the one surface as it crosses from
    /// one display to the next, instead of stopping at the edge of the screen it started
    /// on. `x` and `y` are relative to `owner`'s output. False when the id is taken, the
    /// owner is unknown or itself a view, or the rectangle leaves the owner's output.
    pub fn create_view(
        &self,
        id: u32,
        owner: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::CreateView {
            id,
            owner,
            x,
            y,
            width,
            height,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to create view: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Resize a screen's output in place, keeping its position: the desk the displays cut
    /// out of it are laid over. False for a view, an unknown id, or a size that would leave
    /// one of the screen's views outside it.
    pub fn resize_output(
        &self,
        id: u32,
        width: i32,
        height: i32,
        scale: f64,
    ) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::ResizeOutput {
            id,
            width,
            height,
            scale,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to resize output: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Destroy a secondary output: its capture ends cleanly and its windows relocate to the
    /// primary output. False for the primary (id 0) or an unknown id.
    pub fn destroy_output(&self, id: u32) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::DestroyOutput {
            id,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to destroy output: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Move an existing output (the primary, id 0, included) to layout offset `(x, y)`;
    /// its windows, absolute input injection, and cursor compositing follow. False for an
    /// unknown id or a destination overlapping a live output. Capture reconfigures
    /// (`start_capture` on an existing output) resize without this validation, so a
    /// multi-step relayout must stay overlap-free at every step by caller ordering.
    pub fn reposition_output(&self, id: u32, x: i32, y: i32) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::RepositionOutput {
            id,
            x,
            y,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to reposition output: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Every live output as `(id, x, y, width, height, scale, capturing)` — width/height in
    /// physical pixels, `(x, y)` the layout offset.
    pub fn list_outputs(&self) -> Result<Vec<OutputDesc>, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::ListOutputs { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to list outputs: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default())
    }

    /// How many displays this backend can back with real content: -1 when
    /// self-compositing (outputs are created on demand, no fixed bound), otherwise the
    /// host compositor's output count. Host-capture mode reports -1 until the first
    /// capture start establishes the host session; 0 when the backend is unresponsive.
    pub fn output_capacity(&self) -> Result<i64, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<i64>();
        self.send(ThreadCommand::OutputCapacity { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to query output capacity: {e}")))?;
        Ok(reply_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0))
    }

    /// Move the window with the given id onto output `output_id`, fullscreened at that
    /// output's logical size. False for an unknown window or output id.
    pub fn move_window_to_output(&self, window_id: u32, output_id: u32) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::MoveWindowToOutput {
            window_id,
            output_id,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to move window: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Every mapped window as `(window_id, title, app_id, output_id, waiting)`. A waiting
    /// window is tagged for that output but mapped clear of every one of them, holding its
    /// size until an output exists for it — a nested session's spare screens.
    pub fn list_windows(&self) -> Result<Vec<WindowDesc>, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::ListWindows { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to list windows: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default())
    }

    /// The desktop as the installed window policy holds it: every window's place, state, and
    /// stacking. `None` with no policy installed, or where the compositor does not answer.
    pub fn desktop_view(&self) -> Result<Option<wm::DesktopView>, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::DesktopView { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to describe the desktop: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default())
    }

    /// Ask the installed window policy to act on a window (activate, close, minimize, and the
    /// like), as a taskbar asks. False with no policy installed, for a window the policy has
    /// not placed, or where the compositor does not answer; the policy decides what becomes of
    /// the request.
    pub fn window_request(&self, id: wm::WindowId, request: wm::Request) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::WindowRequest {
            id,
            request,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to send a window request: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Ask the installed window policy for the session's desktop or its application alone
    /// ([`wm::Event::DesktopMode`]). False with no policy installed or where the compositor
    /// does not answer; the policy decides what becomes of the ask.
    pub fn desktop_mode(&self, on: bool) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::DesktopMode {
            on,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to send a desktop mode request: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Tell the installed window policy whether a client shows each window as one of its own
    /// ([`wm::Event::ShownApart`]). False with no policy installed or where the compositor does
    /// not answer.
    pub fn shown_apart(&self, on: bool) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::ShownApart {
            on,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to tell how the windows are shown: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Recreate the cursor theme at `size` pixels — no restart: subsequent named-cursor
    /// callbacks and the burned-in cursor overlay render at the new size. False for a
    /// non-positive size.
    pub fn set_cursor_size(&self, size: i32) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::SetCursorSize {
            size,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to set cursor size: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Compositor-side clipboard offer: serve one payload per `(mime, data)` entry, so a
    /// client pasting rich text takes the markup and one pasting into a plain field takes
    /// the text the source itself wrote, instead of both taking whichever flavor was
    /// picked for them.
    pub fn set_clipboard(&self, entries: Vec<(String, Vec<u8>)>) -> Result<(), Error> {
        check_clipboard_types(&entries)?;
        self.send(ThreadCommand::SetClipboard { entries })
            .map_err(|e| Error::Compositor(format!("Failed to set clipboard: {e}")))?;
        Ok(())
    }

    pub fn inject_key(&self, scancode: u32, state: u32) -> Result<(), Error> {
        self.send(ThreadCommand::KeyboardKey { scancode, state })
            .map_err(|e| Error::Compositor(format!("Failed to inject key: {e}")))?;
        Ok(())
    }

    /// Inject an ordered run of `(keycode, state)` events as one message, so a paste
    /// costs one channel send and one wake instead of one per event.
    pub fn inject_keys(&self, events: Vec<(u32, u32)>) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        self.send(ThreadCommand::KeyboardKeys { events })
            .map_err(|e| Error::Compositor(format!("Failed to inject keys: {e}")))?;
        Ok(())
    }

    /// Swap the seat keyboard's xkb keymap (XKB_KEYMAP_FORMAT_TEXT_V1 text). The caller
    /// owns keysym-to-keycode policy: define keycodes here, then press them via
    /// `inject_key`. Ordered with key events on the one compositor channel.
    /// Bind explicit `(keycode, keysym)` pairs onto the current base keymap in ONE swap.
    ///
    /// The caller owns the assignment — which keysym goes to which keycode, and when to
    /// recycle one — because that tracks layouts and user reports. This end only assembles
    /// the xkb text and delivers it, reusing the installed base rather than recompiling a
    /// re-supplied one. False when no base keymap is installed yet.
    pub fn set_keymap_overlay(&self, binds: Vec<(u32, u32)>) -> Result<(), Error> {
        self.send(ThreadCommand::SetKeymapOverlay { binds })
            .map_err(|e| Error::Compositor(format!("Failed to set overlay: {e}")))?;
        Ok(())
    }

    pub fn set_keymap_string(&self, text: String) -> Result<(), Error> {
        self.send(ThreadCommand::SetKeymapString(text))
            .map_err(|e| Error::Compositor(format!("Failed to set keymap: {e}")))?;
        Ok(())
    }

    /// Return the active xkb keymap as an XKB_KEYMAP_FORMAT_TEXT_V1 string so a consumer can
    /// build a reverse keysym->keycode map from the identical keymap.
    ///
    /// The GIL is released while awaiting the reply, because the Wayland thread can call back into
    /// Python and would otherwise deadlock; the wait is bounded so a stall cannot hang the caller,
    /// and an empty string is returned when the keymap cannot be read in time.
    pub fn get_xkb_keymap_string(&self) -> Result<String, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<String>();
        self.send(ThreadCommand::GetXkbKeymap { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to request keymap: {e}")))?;
        let result = reply_rx.recv_timeout(Duration::from_secs(2));
        match result {
            Ok(s) => Ok(s),
            Err(_) => Ok(String::new()),
        }
    }

    /// The keymap keys are placed in before they reach the seat: a host's own over EIS, else
    /// the seat's (`get_xkb_keymap_string`). Bounded like that call; an empty keymap when the
    /// compositor does not answer in time.
    pub fn get_seat_keymap(&self) -> Result<crate::wayland::keymap::SeatKeymap, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.send(ThreadCommand::GetSeatKeymap { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to request keymap: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default())
    }

    /// Move the pointer to a point in physical union-layout coordinates. Returns the
    /// move's number (`pointer_location`).
    pub fn inject_mouse_move(&self, x: f64, y: f64) -> Result<u64, Error> {
        let motion = self.motions.fetch_add(1, Ordering::Relaxed) + 1;
        self.send(ThreadCommand::PointerMotion { x, y, motion })
            .map_err(|e| Error::Compositor(format!("Failed to inject motion: {e}")))?;
        Ok(motion)
    }

    /// Move the pointer by a delta. On the seat this is an absolute move plus a
    /// `zwp_relative_pointer_v1` event; a nested KWin session, which forwards no
    /// delta from its host seat, receives it through its `org_kde_kwin_fake_input`
    /// device on the app compositor socket named by `set_app_wayland_display`. Returns the
    /// move's number (`pointer_location`).
    pub fn inject_relative_mouse_move(&self, dx: f64, dy: f64) -> Result<u64, Error> {
        let motion = self.motions.fetch_add(1, Ordering::Relaxed) + 1;
        self.send(ThreadCommand::PointerRelativeMotion { dx, dy, motion })
            .map_err(|e| Error::Compositor(format!("Failed to inject relative motion: {e}")))?;
        Ok(motion)
    }

    pub fn inject_mouse_button(&self, btn: u32, state: u32) -> Result<(), Error> {
        self.send(ThreadCommand::PointerButton { btn, state })
            .map_err(|e| Error::Compositor(format!("Failed to inject button: {e}")))?;
        Ok(())
    }

    /// A pen's sample for the seat's tablet (`PenSample`).
    pub fn inject_pen(&self, sample: PenSample) -> Result<(), Error> {
        self.send(ThreadCommand::Pen(sample))
            .map_err(|e| Error::Compositor(format!("Failed to inject the pen: {e}")))
    }

    pub fn inject_mouse_scroll(&self, x: f64, y: f64) -> Result<(), Error> {
        self.send(ThreadCommand::PointerAxis { x, y })
            .map_err(|e| Error::Compositor(format!("Failed to inject axis: {e}")))?;
        Ok(())
    }

    /// Scroll by a finger's travel of (dx, dy) physical pixels, the way a touchpad does:
    /// fractional, with no wheel steps, until `inject_finger_scroll_end`. The seat takes them
    /// in axis units (`wayland::FINGER_PX_PER_AXIS`).
    pub fn inject_finger_scroll(&self, dx: f64, dy: f64) -> Result<(), Error> {
        self.send(ThreadCommand::PointerScroll { dx, dy })
            .map_err(|e| Error::Compositor(format!("Failed to inject finger scroll: {e}")))?;
        Ok(())
    }

    /// End a finger's scroll: the axis stop a toolkit starts its kinetic scroll on.
    pub fn inject_finger_scroll_end(&self) -> Result<(), Error> {
        self.send(ThreadCommand::PointerScrollEnd)
            .map_err(|e| Error::Compositor(format!("Failed to end finger scroll: {e}")))?;
        Ok(())
    }

    pub fn set_cursor_rendering(&self, enabled: bool) -> Result<(), Error> {
        self.send(ThreadCommand::UpdateCursorConfig {
            render_on_framebuffer: enabled,
        })
        .map_err(|e| Error::Compositor(format!("Failed to set cursor config: {e}")))?;
        Ok(())
    }

    /// Forces an IDR/keyframe on the next captured frame so a (re)connecting client
    /// or a decoder reset can resume immediately. With the default infinite GOP this
    /// is the only recovery path, so every consumer that can lose decoder state must
    /// call it. No-op cost on the JPEG/software path (keyframes are N/A).
    pub fn request_idr_frame(&self, display_id: u32) -> Result<(), Error> {
        self.send(ThreadCommand::RequestIdr { display_id })
            .map_err(|e| Error::Compositor(format!("Failed to request IDR: {e}")))?;
        Ok(())
    }

    /// Has the given display's still screen sent again (`ScreenCapture::request_still`).
    pub fn request_still(&self, display_id: u32) -> Result<(), Error> {
        self.send(ThreadCommand::RequestStill { display_id })
            .map_err(|e| Error::Compositor(format!("Failed to request the still screen: {e}")))?;
        Ok(())
    }

    /// A client lost frame `frame_id` of the given display's capture, or its sender withheld it to
    /// hold the stream to a rate (`withheld`): the frames after it stop predicting from it, so the
    /// next one decodes there without a keyframe. An encoder that cannot leave a frame out codes a
    /// keyframe instead.
    pub fn invalidate_reference(
        &self,
        frame_id: u16,
        display_id: u32,
        withheld: bool,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::InvalidateReference {
            display_id,
            frame_id,
            withheld,
        })
        .map_err(|e| Error::Compositor(format!("Failed to invalidate reference: {e}")))
    }

    /// Every client holds frame `frame_id` of one display's capture, or where not `held` was
    /// sent it, so a session keeping long-term references pins the newest anchor they all hold
    /// and predicts its anchors from a frame they were all sent: each client recovers on its own
    /// from a loss of any depth, without a keyframe.
    pub fn acknowledge_reference(
        &self,
        frame_id: u16,
        display_id: u32,
        held: bool,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::AcknowledgeReference {
            display_id,
            frame_id,
            held,
        })
        .map_err(|e| Error::Compositor(format!("Failed to acknowledge reference: {e}")))
    }

    /// Apply a live bitrate (kbps) / VBV (kb) / framerate change to the given display's
    /// running capture.
    pub fn update_rate(
        &self,
        bitrate_kbps: Option<i32>,
        vbv_multiplier: Option<f64>,
        fps: Option<f64>,
        display_id: u32,
    ) -> Result<(), Error> {
        self.send(ThreadCommand::UpdateRate {
            display_id,
            bitrate_kbps,
            vbv_multiplier,
            fps,
        })
        .map_err(|e| Error::Compositor(format!("Failed to update rate: {e}")))?;
        Ok(())
    }

    /// Apply a live display refresh (`CaptureSettings::display_fps`, 0 for the stream's own rate)
    /// to the given display's running capture.
    pub fn update_display_rate(&self, fps: f64, display_id: u32) -> Result<(), Error> {
        self.send(ThreadCommand::UpdateDisplayRate { display_id, fps })
            .map_err(|e| Error::Compositor(format!("Failed to update display rate: {e}")))
    }

    /// Set the seat's BASE xkb layout from RMLVO names at runtime (empty strings select the
    /// xkbcommon defaults). Returns whether the layout compiled and was applied; overlay binds
    /// rebuild on top with their keycodes unchanged.
    pub fn set_xkb_layout(
        &self,
        layout: String,
        variant: String,
        options: String,
        model: String,
        rules: String,
    ) -> Result<bool, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::SetXkbLayout {
            rules,
            model,
            layout,
            variant,
            options,
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to set layout: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false))
    }

    /// Wait until the events of the input injected before this went out on the clients'
    /// sockets, at most 2 s.
    pub fn sync_seat(&self) -> Result<(), Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<()>();
        self.send(ThreadCommand::SyncSeat { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to sync the seat: {e}")))?;
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|e| Error::Compositor(format!("Seat sync not answered: {e}")))
    }

    /// Type `text` on the host of a host capture as keys, after the keys injected before it.
    /// [`Error::Unavailable`] where the host takes no text that way: no host capture, or a
    /// host whose keymap cannot be set.
    pub fn type_text_host(&self, text: &str) -> Result<(), Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<bool>();
        self.send(ThreadCommand::TypeHostText {
            text: text.to_string(),
            reply: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to type text on the host: {e}")))?;
        match reply_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Error::Unavailable(
                "the host's keymap cannot be set for text".into(),
            )),
            Err(e) => Err(Error::Compositor(format!("Host text not answered: {e}"))),
        }
    }

    /// Debug/verification readback of the seat keyboard: `(pressed_keycodes, modifier_mask)`
    /// with mask bits 1 ctrl, 2 shift, 4 alt, 8 logo, 16 caps, 32 num, 64 altgr, 128 level5.
    pub fn get_keyboard_state(&self) -> Result<(Vec<u32>, u32), Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<(Vec<u32>, u32)>();
        self.send(ThreadCommand::GetKeyboardState { reply: reply_tx })
            .map_err(|e| Error::Compositor(format!("Failed to read keyboard state: {e}")))?;
        Ok(reply_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default())
    }

    /// The capture geometry actually live on the given display: `(width, height, scale)` in
    /// physical pixels, or `None` when the compositor did not answer in time. Reflects any
    /// degrade a `start_capture` performed (H.264 even-masking, GBM allocation failure keeping
    /// the previous mode, a host that kept its own mode), and the command channel is FIFO, so
    /// calling this after `start_capture` returns what that start realized. A host-capture
    /// start answers once the host has ruled on the requested mode (the compositor thread
    /// keeps serving input meanwhile), so a slow-but-live start reads its real size instead
    /// of being reported as a timeout; the `None` a genuine timeout returns lets the caller
    /// treat the geometry as unknown, not as "nothing to reconcile", which a `(0, 0, 0.0)`
    /// sentinel could not.
    pub fn get_realized_geometry(&self, display_id: u32) -> Result<Option<(i32, i32, f64)>, Error> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<(i32, i32, f64)>();
        self.send(ThreadCommand::CuGetInfo {
            display_id,
            resp: reply_tx,
        })
        .map_err(|e| Error::Compositor(format!("Failed to read geometry: {e}")))?;
        Ok(reply_rx.recv_timeout(GEOMETRY_BARRIER_TIMEOUT).ok())
    }

    /// Lifecycle of `display_id`'s capture as `(state, last_error)`: `state` is `"running"`
    /// (pipeline live), `"failed"` (start left no live pipeline), or `"idle"` (never started
    /// / stopped clean); `last_error` is the reason a start failed, or a caveat a live
    /// capture came up with (host connect refused -> local compositing, a hardware encoder
    /// that fell back to CPU, a refused resize). Read straight from the recorded outcome, so
    /// pair it with a prior `get_realized_geometry` when the ordering after a start matters.
    pub fn capture_state(&self, display_id: u32) -> (String, Option<String>) {
        wayland_capture_state(display_id)
    }
}

/// Bound on the geometry read-back barrier. Behind a host-capture start the read is held
/// until the host has ruled on the requested mode, which the host's control thread bounds
/// by `LAYOUT_DEADLINE`, so this clears that with margin or a live-but-slow start would read
/// as a timeout.
const GEOMETRY_BARRIER_TIMEOUT: Duration = Duration::from_secs(6);

/// `(state, last_error)` for `display_id`'s Wayland capture, from the shared liveness and
/// outcome maps (no command round-trip).
pub(crate) fn wayland_capture_state(display_id: u32) -> (String, Option<String>) {
    let running = wayland_alive().lock().unwrap().contains(&display_id);
    let last_error = wayland_capture_err()
        .lock()
        .unwrap()
        .get(&display_id)
        .cloned();
    let state = if running {
        "running"
    } else if last_error.is_some() {
        "failed"
    } else {
        "idle"
    };
    (state.to_string(), last_error)
}

impl Compositor {
    /// Retune the live per-frame knobs of `display_id`'s capture without restarting it.
    pub fn update_tunables(&self, display_id: u32, t: LiveTunables) -> Result<(), Error> {
        self.send(ThreadCommand::UpdateTunables {
            display_id,
            tunables: t,
        })
        .map_err(|e| Error::Compositor(format!("Failed to update tunables: {e}")))
    }
}

/// Process-wide Wayland backend: input and capture share ONE compositor (constructed lazily).
pub(crate) static WAYLAND_BACKEND: OnceLock<Mutex<Option<Arc<Compositor>>>> = OnceLock::new();
/// The compositor's auto-picked socket name (e.g. "wayland-1"), published by the compositor
/// thread once its listening socket exists. `ListeningSocketSource::new_auto` binds the first
/// FREE wayland-N, which need not match any configured index — consumers must read the real
/// name from here instead of assuming one.
static WAYLAND_SOCKET_NAME: Mutex<Option<String>> = Mutex::new(None);
static WAYLAND_SOCKET_CV: Condvar = Condvar::new();

pub(crate) fn publish_socket_name(name: &str) {
    *WAYLAND_SOCKET_NAME.lock().unwrap() = Some(name.to_string());
    WAYLAND_SOCKET_CV.notify_all();
}

/// Wait (bounded) for the compositor thread to publish its socket name.
pub(crate) fn wait_socket_name(timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut g = WAYLAND_SOCKET_NAME.lock().unwrap();
    loop {
        if let Some(name) = g.as_ref() {
            return Some(name.clone());
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let (gg, _) = WAYLAND_SOCKET_CV.wait_timeout(g, deadline - now).unwrap();
        g = gg;
    }
}
/// Cursor callback registered before the backend exists (selkies registers it pre-start);
/// applied when the backend is created, which is deferred to capture start so the real
/// render node (not a placeholder) reaches the compositor.
pub(crate) static PENDING_CURSOR_CALLBACK: Mutex<Option<Arc<dyn crate::sink::CursorSink>>> =
    Mutex::new(None);
/// Every capture's own cursor callback, the latest registration last: the process-wide slots
/// carry the latest one's, so a capture withdrawing its own (a second display leaving) hands
/// the cursor back to the capture registered before it.
pub(crate) static CURSOR_REGISTRATIONS: Mutex<Vec<(u64, Arc<dyn crate::sink::CursorSink>)>> =
    Mutex::new(Vec::new());

/// Per-display capture ownership: display id -> the ScreenCapture id that owns that
/// display's capture. Only the owner may stop it, so an input-only or stale instance can't
/// tear down a live capture.
static WAYLAND_OWNERS: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();

pub(crate) fn wayland_owners() -> &'static Mutex<std::collections::HashMap<u32, u64>> {
    WAYLAND_OWNERS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Display ids whose capture pipeline is actually running (StartCapture inserts,
/// StopCapture/DestroyOutput remove), so the Python-facing is_capturing() reports pipeline
/// liveness, not merely which ScreenCapture owns the backend.
static WAYLAND_ALIVE_DISPLAYS: OnceLock<Mutex<std::collections::HashSet<u32>>> = OnceLock::new();

pub(crate) fn wayland_alive() -> &'static Mutex<std::collections::HashSet<u32>> {
    WAYLAND_ALIVE_DISPLAYS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}
/// Per-display outcome of the most recent capture start, recorded by the calloop thread
/// so the Python-facing `capture_state` can report it. A start that came up clean removes
/// its entry; a hard failure (no output, ...) or a caveat that still capturing (host
/// connect failed -> local compositing, hardware encoder fell back to CPU) leaves the
/// reason here. Distinct from `wayland_alive`, which says only whether the pipeline runs.
static WAYLAND_CAPTURE_ERR: OnceLock<Mutex<std::collections::HashMap<u32, String>>> =
    OnceLock::new();

pub(crate) fn wayland_capture_err() -> &'static Mutex<std::collections::HashMap<u32, String>> {
    WAYLAND_CAPTURE_ERR.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Record (or clear, with `None`) the last-start outcome for `display_id`.
static WAYLAND_ACTIVE_CODEC: OnceLock<Mutex<std::collections::HashMap<u32, u32>>> = OnceLock::new();

/// The codec each Wayland display's capture streams, as `Codec::id`, read by
/// `ScreenCapture::active_codec` without a round trip to the compositor thread.
pub(crate) fn wayland_active_codec() -> &'static Mutex<std::collections::HashMap<u32, u32>> {
    WAYLAND_ACTIVE_CODEC.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn set_wayland_active_codec(display_id: u32, codec: Option<Codec>) {
    let mut map = wayland_active_codec().lock().unwrap();
    match codec {
        Some(c) => {
            map.insert(display_id, c.id());
        }
        None => {
            map.remove(&display_id);
        }
    }
}

pub(crate) fn set_wayland_capture_err(display_id: u32, err: Option<String>) {
    let mut map = wayland_capture_err().lock().unwrap();
    match err {
        Some(e) => {
            map.insert(display_id, e);
        }
        None => {
            map.remove(&display_id);
        }
    }
}

/// Forward a live rate change to the shared Wayland backend (no-op if none is running).
pub(crate) fn wayland_update_rate(
    display_id: u32,
    bitrate_kbps: Option<i32>,
    vbv_multiplier: Option<f64>,
    fps: Option<f64>,
) {
    if let Some(slot) = WAYLAND_BACKEND.get()
        && let Some(be) = slot.lock().unwrap().as_ref()
    {
        let _ = be.update_rate(bitrate_kbps, vbv_multiplier, fps, display_id);
    }
}

/// Forward the rate a display's path carries to the shared Wayland backend (no-op if none is
/// running).
pub(crate) fn wayland_update_link_rate(display_id: u32, link_kbps: i32) {
    if let Some(slot) = WAYLAND_BACKEND.get()
        && let Some(be) = slot.lock().unwrap().as_ref()
    {
        let _ = be.send(ThreadCommand::UpdateLinkRate {
            display_id,
            link_kbps,
        });
    }
}

/// Forward live per-frame tunables to the shared Wayland backend (no-op if none is running).
pub(crate) fn wayland_update_tunables(display_id: u32, t: LiveTunables) {
    if let Some(slot) = WAYLAND_BACKEND.get()
        && let Some(be) = slot.lock().unwrap().as_ref()
    {
        let _ = be.update_tunables(display_id, t);
    }
}

/// Get-or-create the singleton Wayland backend (idempotent: the first dimensions and render
/// node win, and a later capture just resizes).
///
/// Called from capture start (which knows the operator's real node) and from the import-time
/// bootstrap when the deployment opts into pixelflux-as-compositor. The render node is chosen once,
/// at creation, by precedence: an explicit `render_node_path`, then an `auto_gpu` pick, then the
/// encoder node (so a caller that sets only one node still renders on that GPU); empty selects the
/// software renderer.
pub fn ensure_compositor(
    width: i32,
    height: i32,
    explicit_node: String,
    auto_gpu: String,
    fallback_node: String,
    cursor_size: i32,
) -> Result<Arc<Compositor>, Error> {
    ensure_named_compositor(
        width,
        height,
        explicit_node,
        auto_gpu,
        fallback_node,
        cursor_size,
        None,
    )
}

/// [`ensure_compositor`] listening on `socket_name` where it creates the compositor
/// ([`Compositor::new`]); a compositor already running keeps its socket.
fn ensure_named_compositor(
    width: i32,
    height: i32,
    explicit_node: String,
    auto_gpu: String,
    fallback_node: String,
    cursor_size: i32,
    socket_name: Option<String>,
) -> Result<Arc<Compositor>, Error> {
    let slot = WAYLAND_BACKEND.get_or_init(|| Mutex::new(None));
    let mut g = slot.lock().unwrap();
    if g.is_none() {
        let mut node = (!explicit_node.is_empty()).then_some(explicit_node);
        let mut auto_gpu_selected = false;
        if node.is_none()
            && let Some(request) = parse_auto_gpu(&auto_gpu)
        {
            match auto_select_render_node(request.as_deref()) {
                Some(picked) => {
                    println!("[Wayland] AUTO_GPU selected {picked}.");
                    node = Some(picked);
                    auto_gpu_selected = true;
                }
                None => {
                    if let Some(token) = request {
                        eprintln!("[pixelflux] AUTO_GPU={token}: no matching GPU found.");
                    }
                }
            }
        }
        let node = node.unwrap_or(fallback_node);
        let be = Arc::new(Compositor::new(
            width,
            height,
            node,
            auto_gpu_selected,
            cursor_size,
            socket_name,
        ));
        if let Some(cb) = PENDING_CURSOR_CALLBACK.lock().unwrap().take() {
            let _ = be.set_cursor_sink(Some(cb));
        }
        *g = Some(be);
    }
    Ok(g.as_ref().unwrap().clone())
}

/// Install a window policy on the running compositor; an error where none runs.
pub fn install_window_policy(policy: Box<dyn crate::wm::WindowPolicy>) -> Result<(), Error> {
    running_compositor()
        .ok_or_else(|| Error::Compositor("no compositor is running".to_string()))?
        .install_window_policy(policy)
}

/// The desktop as the window policy installed on the running compositor holds it; `None` where
/// no compositor runs or none has a policy.
pub fn desktop_view() -> Option<wm::DesktopView> {
    running_compositor()?.desktop_view().ok().flatten()
}

/// Ask the window policy installed on the running compositor to act on a window; false where
/// no compositor runs or none has a policy.
pub fn window_request(id: wm::WindowId, request: wm::Request) -> bool {
    running_compositor().is_some_and(|be| be.window_request(id, request).unwrap_or(false))
}

/// Ask the window policy installed on the running compositor for the session's desktop or its
/// application alone; false where no compositor runs or none has a policy.
pub fn desktop_mode(on: bool) -> bool {
    running_compositor().is_some_and(|be| be.desktop_mode(on).unwrap_or(false))
}

/// Tell the window policy installed on the running compositor whether a client shows each
/// window as one of its own; false where no compositor runs or none has a policy.
pub fn shown_apart(on: bool) -> bool {
    running_compositor().is_some_and(|be| be.shown_apart(on).unwrap_or(false))
}

/// The variable naming the Xwayland a caller ships, found ahead of the host's
/// ([`wayland::xwm::XWAYLAND_VAR`]).
pub const XWAYLAND_VAR: &str = wayland::xwm::XWAYLAND_VAR;

/// Start Xwayland on the running compositor; `notify` is told the display number.
pub fn start_xwayland(notify: Option<std::sync::mpsc::Sender<u32>>) -> Result<(), Error> {
    running_compositor()
        .ok_or_else(|| Error::Compositor("no compositor is running".to_string()))?
        .start_xwayland(notify)
}

/// The live Wayland backend, if any — never creates one. The pre-capture entry points
/// (input injection, cursor/config setters) use this so they can't lock in a backend
/// with a placeholder render node.
pub fn running_compositor() -> Option<Arc<Compositor>> {
    let slot = WAYLAND_BACKEND.get()?;
    let g = slot.lock().unwrap();
    g.as_ref().cloned()
}

/// Bring up the process-wide compositor (`ensure_compositor`) and return its socket name, so a
/// consumer can place `WAYLAND_DISPLAY` for the clients it starts; empty where the compositor
/// published no socket within five seconds. `socket_name` is the socket a compositor this call
/// creates listens on, as [`Compositor::new`] takes it.
pub fn ensure_wayland_display(
    width: i32,
    height: i32,
    render_node: String,
    auto_gpu: String,
    cursor_size: i32,
    socket_name: Option<String>,
) -> Result<String, Error> {
    ensure_named_compositor(
        width,
        height,
        render_node,
        auto_gpu,
        String::new(),
        cursor_size,
        socket_name,
    )?;
    Ok(wait_socket_name(Duration::from_secs(5)).unwrap_or_default())
}

/// What `probe_wayland_gpu` found: the render node tried, whether it renders in hardware, the
/// GL renderer's name, and why it was refused where it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaylandGpuProbe {
    /// The render node probed, empty where none was found.
    pub node: String,
    /// Whether the node renders in hardware (an allocation, an export, and a GL context that
    /// is not a software rasterizer).
    pub accelerated: bool,
    /// Whether the process sees a GPU at all (`/dev/dri`).
    pub gpu: bool,
    /// The GL renderer string of the node, empty where no context came up.
    pub renderer: String,
    /// Why the node was refused, empty when `accelerated`.
    pub error: String,
}

/// Probe the render node the compositor would run on: `render_node` explicitly, else the
/// `auto_gpu` pick. Allocates one GBM buffer, exports it, and opens a GL context on it, so a
/// deployment learns before starting whether the compositor renders in hardware.
pub fn probe_wayland_gpu(render_node: &str, auto_gpu: &str) -> WaylandGpuProbe {
    let node = if render_node.is_empty() {
        auto_render_node(auto_gpu)
    } else {
        Some(render_node.to_string())
    };
    let Some(node) = node else {
        return WaylandGpuProbe {
            node: String::new(),
            accelerated: false,
            gpu: gpu_exposed(),
            renderer: String::new(),
            error: "No render node".to_string(),
        };
    };
    let mut name = String::new();
    let result = gpu_render_init(std::path::Path::new(&node)).and_then(|(gbm, mut renderer)| {
        let bo = gbm
            .create_buffer_object::<()>(64, 64, GbmFormat::Argb8888, BufferObjectFlags::RENDERING)
            .map_err(|_| "Failed to allocate GBM buffer")?;
        bo.fd()
            .map_err(|e| format!("Failed to export dmabuf: {e:?}"))?;
        name = gl_renderer_name(&mut renderer);
        let lowered = name.to_lowercase();
        if ["llvmpipe", "softpipe", "swrast", "software rasterizer"]
            .iter()
            .any(|sw| lowered.contains(sw))
        {
            return Err(format!("Software rasterizer only ({name})"));
        }
        Ok(())
    });
    let error = result.err().unwrap_or_default();
    WaylandGpuProbe {
        node,
        accelerated: error.is_empty(),
        gpu: gpu_exposed(),
        renderer: name,
        error,
    }
}

/// The socket name of the running compositor, `None` without one or where it published none
/// within two seconds.
pub fn wayland_display_name() -> Option<String> {
    running_compositor()?;
    wait_socket_name(Duration::from_secs(2))
}

#[cfg(test)]
mod capture_state_tests {
    //! The `(state, last_error)` a Wayland display's capture reports: a live pipeline is
    //! "running" (with a caveat surfaced alongside), a recorded failure with no live
    //! pipeline is "failed", and a clean stop is "idle".
    use super::{set_wayland_capture_err, wayland_alive, wayland_capture_state};

    #[test]
    fn state_tracks_liveness_and_recorded_error() {
        // A display id unlikely to collide with any concurrent test's use of the globals.
        let did = 987_654;
        set_wayland_capture_err(did, None);
        wayland_alive().lock().unwrap().remove(&did);
        assert_eq!(wayland_capture_state(did), ("idle".to_string(), None));

        // Recorded failure, no live pipeline -> failed with the reason.
        set_wayland_capture_err(did, Some("no output".to_string()));
        assert_eq!(
            wayland_capture_state(did),
            ("failed".to_string(), Some("no output".to_string()))
        );

        // A live pipeline reads running even with a caveat still recorded.
        wayland_alive().lock().unwrap().insert(did);
        set_wayland_capture_err(did, Some("using CPU encode".to_string()));
        assert_eq!(
            wayland_capture_state(did),
            ("running".to_string(), Some("using CPU encode".to_string()))
        );

        // Clean stop clears both.
        wayland_alive().lock().unwrap().remove(&did);
        set_wayland_capture_err(did, None);
        assert_eq!(wayland_capture_state(did), ("idle".to_string(), None));
    }
}
