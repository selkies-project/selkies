/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The compositor's thread: what it renders and reads back for its captures, the encode threads it
//! feeds, and the loop that serves its clients.

use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use gbm::{BufferObject, BufferObjectFlags, Device as RawGbmDevice, Format as GbmFormat};
use smithay::backend::egl::fence::EGLFence;
use smithay::desktop::utils::{OutputPresentationFeedback, send_frames_surface_tree};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::image_capture_source::{ImageCaptureSourceState, OutputCaptureSourceState};
use smithay::wayland::image_copy_capture::{CaptureFailureReason, ImageCopyCaptureState};
use smithay::wayland::presentation::{PresentationState, Refresh};
use smithay::wayland::selection::ext_data_control::DataControlState as ExtDataControlState;
use smithay::wayland::selection::wlr_data_control::DataControlState;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::{
    backend::{
        allocator::{
            Buffer as _, Fourcc, Modifier,
            dmabuf::{Dmabuf, DmabufFlags},
            gbm::GbmDevice,
        },
        drm::DrmNode,
        egl::{EGLContext, EGLDisplay},
        input::{Axis, AxisSource, KeyState, Keycode},
        renderer::{
            Bind, ExportMem, Frame as _, ImportAll, ImportDma, ImportEgl, ImportMem, Renderer as _,
            damage::OutputDamageTracker,
            element::{
                AsRenderElements, Element, Kind, RenderElement, Wrap,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::WaylandSurfaceRenderElement,
            },
            gles::GlesRenderer,
            pixman::PixmanRenderer,
            sync::SyncPoint,
            utils::Buffer as SurfaceBuffer,
        },
    },
    desktop::{LayerMap, PopupManager, layer_map_for_output},
    desktop::{Space, space::SpaceRenderElements},
    input::{
        SeatState,
        keyboard::XkbConfig,
        pointer::{AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, RelativeMotionEvent},
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale as OutputScale, Subpixel},
    reexports::{
        calloop::{
            Dispatcher, EventLoop, Interest, Mode, PostAction,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        pixman,
        wayland_server::{Display, DisplayHandle},
    },
    utils::{Clock, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::selection::primary_selection::PrimarySelectionState,
    wayland::shell::wlr_layer::WlrLayerShellState,
    wayland::xdg_activation::XdgActivationState,
    wayland::{
        compositor::{CompositorState, with_states},
        dmabuf::{DmabufFeedbackBuilder, DmabufState, get_dmabuf},
        foreign_toplevel_list::ForeignToplevelListState,
        fractional_scale::FractionalScaleManagerState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        pointer_warp::PointerWarpManager,
        relative_pointer::RelativePointerManagerState,
        seat::WaylandFocus,
        selection::data_device::DataDeviceState,
        shell::xdg::XdgShellState,
        shell::xdg::decoration::XdgDecorationState,
        shm::{ShmState, with_buffer_contents},
        socket::ListeningSocketSource,
    },
};
use smithay::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;

use super::cursor::{Cursor, CursorJob};
use super::frontend::{
    AppState, ClientState, FocusTarget, ZeroCopyEncoder, next_serial, wayland_time,
};
use crate::encoders::overlay::OverlayState;
use crate::encoders::software::{EncodedStripe, FrameTiming, MAX_STRIPE_CAPACITY, StripeState};
use crate::encoders::vaapi::DmabufReader;
use crate::encoders::{FrameEncoder, FrameSource};
use crate::pace::{FramePace, TickTrigger};
use crate::render_node::{
    first_render_node_index, render_node_index, render_node_name, render_node_path,
};
use crate::shm_reads::SharedReads;
use crate::sink::Delivery;
use crate::wayland::compositor::{
    ThreadCommand, publish_socket_name, set_wayland_active_codec, set_wayland_capture_err,
    wayland_alive, wayland_capture_err, wayland_owners,
};
use crate::{
    CaptureSettings, HW_ERROR_RECOVERY_THRESHOLD, LiveTunables, PenSample, SHUTDOWN, computer_use,
    encoder_desc, encoders, frame_period, get_process_rss_bytes, get_shm_usage_bytes,
    log_stream_settings, pipeline, report, still, wayland, wm,
};

smithay::backend::renderer::element::render_elements! {
    pub CompositionElements<R, E> where R: ImportAll + ImportMem;
    Space=SpaceRenderElements<R, E>,
    Window=Wrap<E>,
    Cursor=MemoryRenderBufferRenderElement<R>,
    Surface=WaylandSurfaceRenderElement<R>,
    Scaled=smithay::backend::renderer::element::utils::RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
    Ghost=smithay::backend::renderer::element::texture::TextureRenderElement<<R as smithay::backend::renderer::RendererSuper>::TextureId>,
}

/// Push a window's elements for an output at `origin` and `scale`: through the window policy's
/// effect where one runs on it (the surface tree scaled into the effect's rectangle and blended
/// at its alpha, the frame parts scaled and blended with it), else as the window stands with its
/// frame parts beside it.
fn push_window_elements<R>(
    space: &smithay::desktop::Space<smithay::desktop::Window>,
    wm: Option<&wayland::wm::WmState>,
    renderer: &mut R,
    elements: &mut Vec<CompositionElements<R, WaylandSurfaceRenderElement<R>>>,
    window: &smithay::desktop::Window,
    origin: Point<i32, smithay::utils::Logical>,
    scale: f64,
) where
    R: smithay::backend::renderer::Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    use smithay::backend::renderer::element::surface::render_elements_from_surface_tree;
    use smithay::backend::renderer::element::utils::RescaleRenderElement;
    let window_loc = space.element_location(window).unwrap_or_default() - origin;
    let id = wayland::frontend::window_meta(window).map(|m| m.id);
    let effect = id.and_then(|id| wm.and_then(|wm| wm.effects.get(&id).copied()));
    if let Some(effect) = effect {
        if effect.alpha <= 0.0 || effect.rect.w <= 0 || effect.rect.h <= 0 {
            return;
        }
        let geometry = window.geometry();
        if let Some(id) = id {
            // The frame was drawn for the client area the policy configured, which the buffer
            // on screen reaches only once the client commits it, so the parts scale from that
            // area rather than from the buffer's size.
            let client_loc = space.element_location(window).unwrap_or_default();
            let client = wm
                .and_then(|wm| wm.rects.get(&id).copied())
                .unwrap_or(wm::Rect::new(
                    client_loc.x,
                    client_loc.y,
                    geometry.size.w,
                    geometry.size.h,
                ));
            elements.extend(
                wayland::wm::frame_elements_through(
                    wm, renderer, id, client, &effect, origin, scale,
                )
                .into_iter()
                .map(CompositionElements::Cursor),
            );
        }
        let sx = f64::from(effect.rect.w) / f64::from(geometry.size.w.max(1));
        let sy = f64::from(effect.rect.h) / f64::from(geometry.size.h.max(1));
        let target: Point<i32, smithay::utils::Logical> =
            (effect.rect.x - origin.x, effect.rect.y - origin.y).into();
        let origin_phys = target.to_physical_precise_round(scale);
        let surface_loc = (target - geometry.loc).to_physical_precise_round(scale);
        if let Some(surface) = window.wl_surface() {
            let surface_elements: Vec<WaylandSurfaceRenderElement<R>> =
                render_elements_from_surface_tree(
                    renderer,
                    &surface,
                    surface_loc,
                    Scale::from(scale),
                    effect.alpha,
                    smithay::backend::renderer::element::Kind::Unspecified,
                );
            elements.extend(surface_elements.into_iter().map(|element| {
                CompositionElements::Scaled(RescaleRenderElement::from_element(
                    element,
                    origin_phys,
                    Scale::from((sx, sy)),
                ))
            }));
        }
        return;
    }
    // The space places a window's geometry; the surface is drawn geometry offset to the left
    // and up of it, where a client-side shadow lives, as the space's own render and its hit
    // test agree.
    let surface_loc = window_loc - window.geometry().loc;
    elements.extend(
        window
            .render_elements(
                renderer,
                surface_loc.to_physical_precise_round(scale),
                Scale::from(scale),
                1.0,
            )
            .into_iter()
            .map(CompositionElements::Space),
    );
    if let Some(id) = id {
        let client_loc = space.element_location(window).unwrap_or_default();
        elements.extend(
            wayland::wm::frame_elements(wm, renderer, id, client_loc, origin, scale, 1.0)
                .into_iter()
                .map(CompositionElements::Cursor),
        );
    }
}

/// Push the ghosts of closing windows the policy animates, over the windows: each its last
/// picture and frame scaled and blended through its effect.
fn push_ghost_elements<R>(
    renderer: &mut R,
    elements: &mut Vec<CompositionElements<R, WaylandSurfaceRenderElement<R>>>,
    wm: Option<&wayland::wm::WmState>,
    origin: Point<i32, smithay::utils::Logical>,
    scale: f64,
) where
    R: smithay::backend::renderer::Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    let Some(state) = wm else {
        return;
    };
    for id in state.ghosts.keys().copied() {
        let ghost = wayland::wm::ghost_elements(wm, renderer, id, origin, scale);
        elements.extend(ghost.frame.into_iter().map(CompositionElements::Cursor));
        if let Some(element) = ghost.texture {
            elements.push(CompositionElements::Ghost(element));
        }
        if let Some(element) = ghost.memory {
            elements.push(CompositionElements::Cursor(element));
        }
    }
}

/// Push an output's wlr-layer surfaces on `target_layer` into `elements`, top-most first, the
/// order `layer_map.layers()` reversed gives, each with its popups and subsurfaces. Shared by
/// both renderers and by both of a frame's layer passes, which differ only in the layers they
/// name.
fn push_layer_elements<R>(
    renderer: &mut R,
    elements: &mut Vec<CompositionElements<R, WaylandSurfaceRenderElement<R>>>,
    layer_map: &LayerMap,
    target_layer: smithay::wayland::shell::wlr_layer::Layer,
    scale: f64,
) where
    R: smithay::backend::renderer::Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + 'static,
{
    for surface in layer_map.layers().rev() {
        if surface.layer() == target_layer
            && let Some(geo) = layer_map.layer_geometry(surface)
        {
            elements.extend(
                AsRenderElements::<R>::render_elements::<WaylandSurfaceRenderElement<R>>(
                    surface,
                    renderer,
                    geo.loc.to_physical_precise_round(scale),
                    Scale::from(scale),
                    1.0,
                )
                .into_iter()
                .map(CompositionElements::Surface),
            );
        }
    }
}

/// The buffer a display is rendered into and a hardware encoder reads in place: one plane, for
/// rendering. Intel's video processor, converting to 4:2:0, reads a linear surface at a pitch
/// rounded up to 64 bytes whatever pitch its import declares, and Mesa gives a linear buffer
/// allocated for rendering alone the pitch of its width, so a width that is no multiple of 16
/// reaches the encoder sheared. A buffer the display engine may scan out carries that engine's aligned pitch, so a
/// linear allocation whose pitch is not a multiple of 64 is made again for scanout as well, and
/// that one is kept only where it came out aligned.
pub(crate) fn alloc_render_target<T: std::os::fd::AsFd>(
    gbm: &RawGbmDevice<T>,
    width: u32,
    height: u32,
    format: GbmFormat,
) -> std::io::Result<BufferObject<()>> {
    let aligned = |bo: &BufferObject<()>| {
        Into::<u64>::into(bo.modifier()) != 0 || bo.stride().is_multiple_of(64)
    };
    let bo = gbm.create_buffer_object::<()>(width, height, format, BufferObjectFlags::RENDERING)?;
    if aligned(&bo) {
        return Ok(bo);
    }
    match gbm.create_buffer_object::<()>(
        width,
        height,
        format,
        BufferObjectFlags::RENDERING | BufferObjectFlags::SCANOUT,
    ) {
        Ok(scanout) if aligned(&scanout) => Ok(scanout),
        _ => Ok(bo),
    }
}

/// Export the offscreen GBM render target as a Dmabuf so the very same GPU pixels can be both
/// rendered into and encoded with no intervening copy — the linchpin of the zero-copy capture path.
/// The returned dmabuf is the one handle the GLES renderer binds as its framebuffer AND a hardware
/// encoder (NVENC through CUDA, or VAAPI) imports to read those pixels directly, which only works if
/// the buffer is described precisely enough (fd, stride, DRM modifier) for the importer to interpret
/// it. The render targets and host capture slots have one plane; retain the BO's format so an
/// opaque host slot is not imported as a buffer with alpha.
pub(crate) fn create_dmabuf_from_bo(bo: &BufferObject<()>) -> Dmabuf {
    let fd = bo.fd().expect("Failed to get FD from GBM BO");
    let modifier = bo.modifier();
    let stride = bo.stride();
    let width = bo.width();
    let height = bo.height();

    let drm_modifier = Modifier::from(Into::<u64>::into(modifier));

    let mut builder = Dmabuf::builder(
        (width as i32, height as i32),
        bo.format(),
        drm_modifier,
        DmabufFlags::empty(),
    );

    builder.add_plane(fd, 0, stride);
    builder.build().expect("Failed to build Dmabuf from GBM BO")
}

/// One captured frame in flight from the calloop (render/readback) to the Wayland encode
/// thread: the slot's buffer (a readback's packed rows, or the zero-copy session's GPU target)
/// plus the per-frame inputs of the encode dispatch (damage, overlay animation); the IDR
/// request travels separately via the controls atomic.
pub struct WlFrame<B = Vec<u8>> {
    /// Pool slot id; travels with the buffer so recycle returns it to the right slot.
    id: usize,
    buf: B,
    /// Zero-copy: a buffer encoded in place of the slot's own, the host frame the host
    /// compositor blitted into or a client's own buffer (`scanout`); the slot's buffer then
    /// only holds the place in flight.
    source: Option<Dmabuf>,
    /// `source` is a client's buffer encoded as it stands (`scanout_candidate`): the encode
    /// thread waits out the client's GPU work on it first, and a session that cannot import
    /// it refuses the direct path for the capture rather than failing the session.
    scanout: bool,
    /// Readback: a client's shm buffer whose rows are encoded in place of the slot's
    /// (`scanout_shm`), read inside its pool's mapping on the encode thread; the slot's buffer
    /// then only holds the place in flight.
    shm: Option<SurfaceBuffer>,
    frame_id: u16,
    damage: Vec<Rectangle<i32, Physical>>,
    /// The damage is the redraw a client's key frame asked for, of the picture before it: the
    /// still screen's tiles show it still.
    stands: bool,
    is_animated: bool,
    /// CLOCK_MONOTONIC nanoseconds at which the pixels were in hand.
    captured_ns: i64,
    /// Serialized Y-X banded chop mask for seamless click-through mode, captured atomically with
    /// this frame's composite.
    chop: Option<Arc<[u8]>>,
}

/// Interior state of `WlFramePool`: the free-buffer list plus the single publish slot.
struct WlPoolInner<B> {
    free: Vec<(usize, B)>,
    slot: Option<WlFrame<B>>,
}

/// Render->encode handoff for the Wayland readback paths, mirroring the X11 FramePool's
/// single-slot non-dropping design with one deliberate difference: the calloop thread is also
/// the compositor + input dispatcher, so it must NEVER block on the pool. `try_begin` hands
/// out a buffer only while the publish slot is empty, so `publish` cannot block, and a
/// saturated encoder throttles capture by SKIPPING ticks (compositor damage accumulates via
/// buffer age, so nothing is lost). Every published frame is encoded, in order: the H.264
/// reference chain stays contiguous exactly as on X11.
///
/// The zero-copy session runs the same split on GPU buffers: the calloop composites into one
/// of the pool's render targets and publishes it, and the encode thread encodes it in place,
/// so the compositor thread is free again as soon as the composite is.
pub struct WlFramePool<B = Vec<u8>> {
    /// How many buffers there are.
    n: usize,
    inner: Mutex<WlPoolInner<B>>,
    cv: Condvar,
    stop: AtomicBool,
}

impl WlFramePool<Vec<u8>> {
    /// Pre-allocate all `n` capture buffers up front (each `buf_len` bytes, all initially
    /// free) so the steady-state render/encode loop hands buffers around without ever allocating on
    /// the hot path.
    fn new(n: usize, buf_len: usize) -> Self {
        Self::of((0..n).map(|_| vec![0u8; buf_len]).collect())
    }
}

impl<B> WlFramePool<B> {
    /// A pool of the buffers given, all initially free, numbered in order.
    fn of(buffers: Vec<B>) -> Self {
        Self {
            n: buffers.len(),
            inner: Mutex::new(WlPoolInner {
                free: buffers.into_iter().enumerate().collect(),
                slot: None,
            }),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    /// Calloop: reserve a buffer for the next render/readback, NON-blocking. None means the
    /// encoder is still behind (slot full or every buffer in flight) -- skip this tick.
    /// Because the calloop is the only producer, a successful reservation guarantees the
    /// following `publish` finds the slot empty (the consumer only ever drains it).
    fn try_begin(&self) -> Option<(usize, B)> {
        let mut g = self.inner.lock().unwrap();
        if g.slot.is_some() {
            return None;
        }
        g.free.pop()
    }

    /// Calloop: `read` of how many frames the encode thread has to code or codes, none being
    /// reserved, with none done meanwhile.
    fn ahead<R>(&self, read: impl FnOnce(usize) -> R) -> R {
        let g = self.inner.lock().unwrap();
        read(self.n - g.free.len())
    }

    /// Calloop: hand the filled buffer to the encode thread. Never blocks (see `try_begin`).
    fn publish(&self, frame: WlFrame<B>) {
        let mut g = self.inner.lock().unwrap();
        debug_assert!(g.slot.is_none());
        g.slot = Some(frame);
        drop(g);
        self.cv.notify_all();
    }

    /// Calloop: return an unused reservation (render failed, readback skipped).
    fn cancel(&self, id: usize, buf: B) {
        self.inner.lock().unwrap().free.push((id, buf));
    }

    /// Encode: block until a frame is published (Some) or the pool shuts down (None). The
    /// wait is bounded, re-checking `stop` as defense-in-depth against a lost wakeup.
    fn take(&self) -> Option<WlFrame<B>> {
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(f) = g.slot.take() {
                return Some(f);
            }
            if self.stop.load(Ordering::Acquire) {
                return None;
            }
            let (gg, _) = self.cv.wait_timeout(g, WL_POOL_WAKE_QUANTUM).unwrap();
            g = gg;
        }
    }

    /// Encode: return an encoded frame's buffer so the calloop can capture into it again.
    /// No notify: the only waiter (take) waits on the slot, and try_begin never blocks.
    fn recycle(&self, id: usize, buf: B) {
        self.recycle_coded(id, buf, || ());
    }

    /// [`Self::recycle`] of a frame that `coded` notes as the last coded, which `ahead` counts no
    /// longer.
    fn recycle_coded(&self, id: usize, buf: B, coded: impl FnOnce()) {
        let mut g = self.inner.lock().unwrap();
        coded();
        g.free.push((id, buf));
    }

    /// Store stop under the lock so take() can't check stop==false and then park after the
    /// notify already fired (lost wakeup); notify after unlocking.
    fn shutdown(&self) {
        let g = self.inner.lock().unwrap();
        self.stop.store(true, Ordering::Release);
        drop(g);
        self.cv.notify_all();
    }
}

/// Cross-thread controls for the Wayland encode thread, the X11 `Controls` scheme: the
/// UpdateRate handler stores the current values then flips `rate_dirty` with Release; the
/// encode thread swaps it with Acquire and re-reads the payload, never seeing it half-applied.
/// `force_idr` is swapped just before each encode, so an on-demand keyframe lands on the
/// frame ALREADY in flight instead of waiting one pipeline stage for the next publish.
/// `reference_reports` are what clients said of frames (lost, or held by every one of them),
/// drained ahead of the same encode.
pub struct WlEncodeControls {
    rate_dirty: AtomicBool,
    bitrate_kbps: AtomicI32,
    vbv_mult_milli: AtomicI32,
    fps_bits: AtomicU64,
    /// The rate the path carries (`CaptureSettings::video_link_kbps`), read every frame.
    link_kbps: AtomicI32,
    pub(crate) force_idr: AtomicBool,
    /// The zero-copy session refused a client's buffer handed to it as it stood (a layout
    /// its driver does not import), so the capture composites every frame from then on.
    scanout_refused: AtomicBool,
    /// The planes of one client dmabuf the session's encoder imports as it stands
    /// (`FrameEncoder::dmabuf_planes`), published by the encode thread; a buffer of more planes
    /// is composited.
    scanout_planes: AtomicU32,
    /// Whether the session's encoder imports a client dmabuf with its modifier
    /// (`FrameEncoder::imports_modifiers`), published by the encode thread; a tiled buffer it
    /// would not is composited.
    scanout_modifiers: AtomicBool,
    /// The layouts the session's encoder reads as laid out (`FrameEncoder::dmabuf_reader`, as
    /// its byte), published by the encode thread; a client buffer or host frame of another is
    /// composited.
    scanout_reader: AtomicU8,
    pub(crate) reference_reports: Mutex<Vec<encoders::reference::ReferenceReport>>,
    /// Pending per-frame tunables for the encode thread (mutex, not atomics: one struct, set
    /// rarely, read only when the dirty flag says so).
    tunables_dirty: AtomicBool,
    tunables: Mutex<Option<LiveTunables>>,
    /// Every tile of a still screen is wanted again (`ScreenCapture::request_still`).
    still_wanted: AtomicBool,
    /// The refresh of a still screen a zero-copy session's encode thread wants read, which the
    /// render ticks read (`read_still`).
    still_read: Mutex<Option<still::StillRead>>,
    /// The last frame of a software session, whose next waits for room
    /// (`WlCapture::waits_for_room`).
    pub(crate) coded: crate::LastCoded,
}

impl WlEncodeControls {
    /// The controls of a capture whose session opened on `encoder`, its scanout limits already
    /// that encoder's, so the render tick deciding the capture's first frame reads them.
    fn new(encoder: Option<&FrameEncoder>) -> Self {
        let controls = Self {
            rate_dirty: AtomicBool::new(false),
            bitrate_kbps: AtomicI32::new(0),
            vbv_mult_milli: AtomicI32::new(0),
            fps_bits: AtomicU64::new(0),
            link_kbps: AtomicI32::new(0),
            force_idr: AtomicBool::new(false),
            scanout_refused: AtomicBool::new(false),
            scanout_planes: AtomicU32::new(1),
            scanout_modifiers: AtomicBool::new(false),
            scanout_reader: AtomicU8::new(DmabufReader::Any as u8),
            reference_reports: Mutex::new(Vec::new()),
            tunables_dirty: AtomicBool::new(false),
            tunables: Mutex::new(None),
            still_wanted: AtomicBool::new(false),
            still_read: Mutex::new(None),
            coded: crate::LastCoded::default(),
        };
        controls.publish_scanout(encoder);
        controls
    }

    /// The refresh waiting to be read, which the caller puts back while bands of it are left.
    fn take_still_read(&self) -> Option<still::StillRead> {
        self.still_read.lock().unwrap().take()
    }

    /// Publish what a client buffer handed to `encoder` as it stands has to be
    /// (`scanout_planes`, `scanout_modifiers`, `scanout_reader`). No encoder takes none with a
    /// modifier, which is the side a capture without a zero-copy session errs on.
    fn publish_scanout(&self, encoder: Option<&FrameEncoder>) {
        let planes = encoder.map_or(1, FrameEncoder::dmabuf_planes);
        self.scanout_planes.store(planes as u32, Ordering::Relaxed);
        self.scanout_modifiers.store(
            encoder.is_some_and(FrameEncoder::imports_modifiers),
            Ordering::Relaxed,
        );
        let reader = encoder.map_or(DmabufReader::Any, FrameEncoder::dmabuf_reader);
        self.scanout_reader.store(reader as u8, Ordering::Relaxed);
    }

    /// The layouts the session's encoder reads as laid out (`scanout_reader`).
    fn reader(&self) -> DmabufReader {
        DmabufReader::from_byte(self.scanout_reader.load(Ordering::Relaxed))
    }
}

/// Two buffers: one being encoded while the calloop fills the other. try_begin gates on the
/// publish slot, so a deeper pool would only add latency (staler frames), never overlap.
const WL_POOL_SURFACES: usize = 2;
/// The encode thread's bounded idle wait in `WlFramePool::take`.
const WL_POOL_WAKE_QUANTUM: Duration = Duration::from_millis(20);
/// How long a reconfigured output holds its frames while its clients answer the new size.
/// It is measured from the start, which rebuilds the encode path before there is any frame
/// to hold: the first one arrives roughly 300 ms later, so a window shorter than that
/// expires before it can suppress anything and the hold does nothing at all. This one
/// outlasts the rebuild and a client's own repaint, and is the whole delay an output that
/// no client ever draws on pays before its content reaches the viewer regardless.
const WL_CONTENT_HOLD: Duration = Duration::from_millis(500);

/// How often frame callbacks go out while nothing is being captured. Fast enough that a
/// client blocked on one keeps making progress, slow enough that an unwatched session is
/// not drawing frames nobody asked for.
const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(250);

/// The period of a capture's display: the windows its frames are paced in and the boundaries
/// its clients' frame callbacks go out on. A stream thinner than its display renders on some of
/// them alone (`WlCapture::stream_hold`).
fn capture_period(cap: &wayland::frontend::WlCapture) -> Duration {
    frame_period(cap.settings.display_rate())
}

/// Wheel v120 units per unit of injected scroll value: selkies sends 10 per notch, and one
/// notch is 120, so both the seat's v120 and the host virtual pointer's discrete steps derive
/// from the same value.
pub(crate) const SCROLL_V120_PER_UNIT: f64 = 12.0;

/// Shared capture stats: whichever thread owns the encoders counts frames/stripes and
/// composes `desc` + `n_stripes` (the encoder half of the 1 s debug log line); the calloop
/// log loads, prints, and resets the counters.
pub struct WlEncodeStats {
    frames: AtomicU32,
    stripes: AtomicU32,
    n_stripes: AtomicU32,
    desc: Mutex<String>,
    /// Frames the encode thread is done with, in the order they were published: the calloop
    /// hands a host frame back to the host once every frame that reads it is.
    recycled: AtomicU64,
}

impl WlEncodeStats {
    fn new() -> Self {
        Self {
            frames: AtomicU32::new(0),
            stripes: AtomicU32::new(0),
            n_stripes: AtomicU32::new(1),
            desc: Mutex::new(String::new()),
            recycled: AtomicU64::new(0),
        }
    }
}

/// Everything the Wayland encode thread needs, fixed for the life of one capture (a
/// StartCapture reconfigure tears the thread down and spawns a fresh one). Rate changes
/// flow through `controls`; damage and the IDR request arrive per-frame in `WlFrame`.
struct WlEncodeConfig {
    settings: CaptureSettings,
    /// Output/display id this encode loop serves; keys the recorder's delivery-layer tap.
    display_id: u32,
    /// GLES readback is RGBA; the pixman framebuffer is BGRA. Selects CSC + encoder input kind.
    use_gpu: bool,
    /// Attempt a HW (NVENC/VAAPI) readback session before falling back to the CPU encoders.
    try_gpu: bool,
    /// HW session handed back by the previous encode thread; reconfigured in place and
    /// reused when still compatible, sparing the stream a session rebuild.
    prior: Option<FrameEncoder>,
    /// The outgoing encode thread of a capture being restarted, joined here — off the
    /// calloop — before this thread builds anything. Everything the predecessor did
    /// therefore precedes everything this thread does, and its readback hardware session is
    /// inherited rather than rebuilt.
    predecessor: Option<std::thread::JoinHandle<Option<FrameEncoder>>>,
    /// The zero-copy session this thread drives in place of building a readback one.
    zero_copy: Option<ZeroCopySession>,
    /// The frames are a host compositor's (host capture), traced as they encode.
    host: bool,
    /// Weak, so the calloop's teardown owns the sink's lifetime: a strong handle held here
    /// could outlive the capture and unlink a successor's freshly bound socket path.
    recording_sink: Option<std::sync::Weak<crate::recording_sink::RecordingSink>>,
    deliver_tx: std::sync::mpsc::SyncSender<Delivery>,
    controls: Arc<WlEncodeControls>,
    stats: Arc<WlEncodeStats>,
    report: Arc<report::StreamReport>,
}

/// A zero-copy hardware session (GLES render + same-GPU dmabuf encode), driven by the
/// capture's encode thread. The calloop opens it and takes it back at a restart to reuse in
/// place; the thread holds the lock for one encode at a time, never across a delivery.
struct ZeroCopySession {
    encoder: ZeroCopyEncoder,
    /// The renderer's EGL display (`FrameSource::Dmabuf`), as an address, for a rebuild after
    /// repeated encode errors.
    egl_display: usize,
}

/// What a Wayland encode thread encodes a frame from: the packed rows a readback filled, or
/// the GPU buffer a zero-copy session encodes in place.
trait WlPayload: Send + 'static {
    /// Encode the frame on a full-frame session. `source` stands in for the slot's own buffer
    /// (`WlFrame::source`).
    #[allow(clippy::too_many_arguments)]
    fn encode(
        &self,
        source: Option<&Dmabuf>,
        encoder: &mut FrameEncoder,
        width: i32,
        rgba: bool,
        frame_number: u64,
        qp: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String>;

    /// The rows, for the CPU path; `None` for a GPU buffer, which only a
    /// hardware session reads.
    fn rows(&self) -> Option<&[u8]>;
}

impl WlPayload for Vec<u8> {
    fn encode(
        &self,
        _source: Option<&Dmabuf>,
        encoder: &mut FrameEncoder,
        width: i32,
        rgba: bool,
        frame_number: u64,
        qp: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        // The readback rows go to the encoder as they are — BGRA from the pixman framebuffer
        // or a host frame, RGBA from a GLES readback: a hardware session converts on the GPU
        // and a software one on its own threads, so no color conversion runs here.
        encoder.encode_host(
            self,
            (width.max(0) as usize) * 4,
            rgba,
            frame_number,
            qp,
            force_idr,
        )
    }

    fn rows(&self) -> Option<&[u8]> {
        Some(self)
    }
}

impl WlPayload for Dmabuf {
    fn encode(
        &self,
        source: Option<&Dmabuf>,
        encoder: &mut FrameEncoder,
        _width: i32,
        _rgba: bool,
        frame_number: u64,
        qp: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        encoder.encode_dmabuf(source.unwrap_or(self), frame_number, qp, force_idr)
    }

    fn rows(&self) -> Option<&[u8]> {
        None
    }
}

/// Build the readback-mode frame encoder on the thread that will own and drive it: the shared
/// ladder with host frames (`rgba` for a GLES readback, BGRA otherwise), with the GPU rungs
/// skipped when `try_gpu` is off (the recovery ladder's demotion). `None` is the CPU path, where
/// `encode_cpu` builds its own per-region state. A compatible NVENC
/// session handed over from the previous encode thread is reconfigured in place rather than
/// rebuilt, which would stall the stream.
fn build_readback_encoders(
    settings: &mut CaptureSettings,
    try_gpu: bool,
    rgba: bool,
    prior: Option<FrameEncoder>,
) -> Option<FrameEncoder> {
    let mut attempt = settings.clone();
    if !try_gpu {
        attempt.use_cpu = true;
    }
    let encoder =
        encoders::select_frame_encoder(&mut attempt, FrameSource::Host { rgba }, prior, "Wayland");
    settings.codec = attempt.codec;
    encoder
}

/// Encode-thread body for the Wayland captures: drain published frames and run the full
/// encode dispatch, driving the encoders for the life of the capture.
///
/// Driving the encoders on this one thread is what lets the calloop overlap the next render
/// with this encode — the same capture‖encode split used on X11, minus the renderer, which is
/// genuinely calloop-affine (EGL/GBM/dmabuf and the pixman targets). A readback path's
/// encoders are created, driven, and dropped here; a zero-copy session is opened by the
/// calloop and driven here on the GPU buffers it composites into (`ZeroCopySession`). Each
/// published frame is processed in order so the H.264 reference chain stays contiguous:
///
/// 1. **Apply cross-thread changes**: live tunables and rate/VBV/fps updates are read here, on the
///    thread that drives the encoders (each `Acquire` swap pairs with the command handler's
///    `Release` store, so a payload is never seen half-applied). The IDR request is swapped as
///    late as possible, so a request that arrived while this frame was in flight is honored one
///    pipeline stage earlier than the next publish.
/// 2. **Dispatch by encoder**: a full-frame session runs `decide_hw_fullframe`, then hands only
///    the frames actually being encoded to it (`WlPayload::encode`): a zero-copy session's GPU
///    buffer in place, or the packed rows as they are (RGBA vs BGRA source chosen by the
///    renderer) — NVENC uploads and converts in hardware, a VA-API session uploads and converts
///    on the GPU, a software session converts on its encode threads; otherwise `encode_cpu`
///    runs the CPU path with compositor damage — striped JPEG, or H.264 through the build's
///    software encoder. The software H.264 path keeps an
///    infinite GOP, forcing an IDR only on an explicit request or the configured interval, and
///    an explicit request also forces a full JPEG resend for joiners.
/// 3. **Recycle then deliver**: the capture buffer is recycled BEFORE delivery so a slow consumer
///    never pins one, then the stripes go to the delivery thread through a single-slot `send` whose
///    blocking is the backpressure that overlaps delivery with the next render + encode.
///
/// A zero-copy session that keeps failing is rebuilt once, as a readback one is; one that
/// cannot be ends the thread, and the calloop demotes the capture to a readback path. On exit
/// a readback hardware session is handed back to the calloop so a restart can reuse it in
/// place when the new settings stay compatible (a plain `StopCapture` just drops it); a
/// zero-copy one stays in its `ZeroCopySession`.
fn wayland_encode_loop<B: WlPayload>(
    pool: &WlFramePool<B>,
    cfg: WlEncodeConfig,
) -> Option<FrameEncoder> {
    crate::boost_thread_priority(-10);
    let _report = report::enter(&cfg.report);
    let mut settings = cfg.settings;
    let zero_copy = cfg.zero_copy;
    let session = match zero_copy.as_ref() {
        Some(z) => z.encoder.clone(),
        None => {
            let inherited = cfg.predecessor.and_then(|h| h.join().ok().flatten());
            let video_encoder = build_readback_encoders(
                &mut settings,
                cfg.try_gpu,
                cfg.use_gpu,
                cfg.prior.or(inherited),
            );
            if cfg.try_gpu && video_encoder.is_none() {
                println!(
                    "[Wayland] Readback encode: no hardware encoder opened; encoding in software ({}).",
                    encoders::software_library(settings.codec)
                );
            }
            let n_stripes = encoders::software::stripe_count(settings.height, settings.codec);
            cfg.stats
                .n_stripes
                .store(n_stripes as u32, Ordering::Relaxed);
            *cfg.stats.desc.lock().unwrap() =
                encoder_desc(&settings, video_encoder.as_ref(), false);
            set_wayland_active_codec(cfg.display_id, Some(settings.codec));
            log_stream_settings("Wayland", &settings, n_stripes, video_encoder.as_ref());
            Arc::new(Mutex::new(video_encoder))
        }
    };

    let width = settings.width;
    let height = settings.height;
    let mut stripes: Vec<StripeState> = Vec::with_capacity(MAX_STRIPE_CAPACITY);
    let mut hw_state = StripeState::default();
    let mut still = crate::still::StillRefresh::with_max_mib(settings.still_max_mib);
    // Mid-stream recovery state for the hardware session.
    let mut hw_error_streak: u32 = 0;
    let mut hw_rebuilt = false;

    while let Some(mut f) = pool.take() {
        let mut guard = session.lock().unwrap();
        let video_encoder = &mut *guard;
        // A zero-copy session taken back by a restart, or given up, has nothing left to
        // encode with.
        if zero_copy.is_some() && video_encoder.is_none() {
            drop(guard);
            pool.recycle(f.id, f.buf);
            break;
        }
        cfg.controls.publish_scanout(video_encoder.as_ref());
        if cfg.controls.tunables_dirty.swap(false, Ordering::Acquire)
            && let Some(t) = cfg.controls.tunables.lock().unwrap().take()
        {
            t.apply_to(&mut settings);
            if let Some(enc) = video_encoder.as_mut() {
                enc.deepen_references(&settings);
            }
        }
        settings.video_link_kbps = cfg.controls.link_kbps.load(Ordering::Relaxed);
        if cfg.controls.rate_dirty.swap(false, Ordering::Acquire) {
            settings.video_bitrate_kbps = cfg.controls.bitrate_kbps.load(Ordering::Relaxed);
            if settings.video_cbr_mode {
                hw_state.rate_rose(settings.video_bitrate_kbps);
                stripes
                    .iter_mut()
                    .for_each(|st| st.rate_rose(settings.video_bitrate_kbps));
            }
            settings.video_vbv_multiplier =
                f64::from(cfg.controls.vbv_mult_milli.load(Ordering::Relaxed)) / 1000.0;
            let fps = f64::from_bits(cfg.controls.fps_bits.load(Ordering::Relaxed));
            if fps > 0.0 {
                settings.target_fps = fps;
            }
            if let Some(enc) = video_encoder.as_mut()
                && let Err(e) = enc.reconfigure_rate(&settings)
            {
                // The failed re-open left no codec context: the next encode fails, and a
                // full streak makes that failure run the recovery ladder at once instead
                // of after a window of dead frames.
                eprintln!("[Wayland] rate reconfigure failed: {e}");
                hw_error_streak = HW_ERROR_RECOVERY_THRESHOLD - 1;
            }
        }

        // A recorder connecting counts as a request, so the decision layer sends a
        // decodable frame even when the screen is static. A sink whose capture has been
        // torn down is already gone, and its last frames are not recorded.
        let recording_sink = cfg.recording_sink.as_ref().and_then(|w| w.upgrade());
        for report in std::mem::take(&mut *cfg.controls.reference_reports.lock().unwrap()) {
            hw_state.take_report(report);
            stripes.iter_mut().for_each(|st| st.take_report(report));
            let taken = match (video_encoder.as_mut(), report) {
                (Some(encoder), report) => encoder.take_report(report),
                (
                    None,
                    encoders::reference::ReferenceReport::Lost(frame_id)
                    | encoders::reference::ReferenceReport::Withheld(frame_id),
                ) => encoders::software::invalidate_reference(&mut stripes, frame_id),
                (None, encoders::reference::ReferenceReport::Held(frame_id)) => {
                    encoders::software::acknowledge_reference(&mut stripes, frame_id, true);
                    true
                }
                (None, encoders::reference::ReferenceReport::Sent(frame_id)) => {
                    encoders::software::acknowledge_reference(&mut stripes, frame_id, false);
                    true
                }
            };
            if !taken {
                cfg.controls.force_idr.store(true, Ordering::Relaxed);
            }
        }
        let requested_idr = cfg.controls.force_idr.swap(false, Ordering::Relaxed)
            || recording_sink
                .as_ref()
                .is_some_and(|s| s.should_force_idr());

        // Handed on with the session's lock let go: a consumer behind on its deliveries would
        // else keep it from the event loop.
        let mut refined = Vec::new();
        if settings.still_lossless {
            let subsampled = settings.codec.is_video()
                && !encoders::session_fullcolor(video_encoder.as_ref(), &settings);
            let live = zero_copy.is_none() && subsampled;
            let changed = (!f.is_animated).then_some(if f.stands { &[] } else { &f.damage[..] });
            let at = Instant::now();
            let stride = (width.max(0) as usize) * 4;
            let again = cfg.controls.still_wanted.swap(false, Ordering::Relaxed) || requested_idr;
            let mut refresh = |data: Option<&[u8]>| {
                let pixels = data.map(|data| crate::still::StillPixels {
                    data,
                    stride,
                    rgba: cfg.use_gpu,
                });
                still.frame(width, height, changed, pixels, again, at)
            };
            refined = match (live, f.shm.as_ref(), f.buf.rows()) {
                (true, Some(shm), _) => {
                    encode_shm_rows(shm, width, height, |rows, _| Ok(refresh(Some(rows))))
                        .unwrap_or_else(|_| refresh(None))
                }
                (true, None, Some(rows)) => refresh(Some(rows)),
                _ => refresh(None),
            };
            if zero_copy.is_some()
                && subsampled
                && let Some(read) = still.read_back(at)
            {
                *cfg.controls.still_read.lock().unwrap() = Some(read);
            }
        }

        let mut out: Vec<EncodedStripe> = Vec::new();
        let mut given_up = false;
        // How long the encode of a frame whose next waits for room took.
        let mut took_ns = None;
        if let Some(encoder) = video_encoder.as_mut() {
            if encoder.take_lost_cleanup() {
                hw_state.lost_frame();
            }
            let damage = crate::pipeline::Damage::of_rects(&f.damage, width, height);
            let mut decision = crate::pipeline::decide_hw_fullframe(
                &mut hw_state,
                &settings,
                f.frame_id,
                damage,
                f.is_animated,
                requested_idr,
                crate::pipeline::EncoderQuality::of(encoder),
            );
            // Whether a rate binds the frame, read once before it is coded: the encode may bind
            // or release the session, and the frame was coded as it stood before.
            let bound = encoder.rate_bound(settings.video_cbr_mode);
            crate::pipeline::plan_refinement(
                &mut hw_state,
                &settings,
                &mut decision,
                damage,
                Some(&f.damage),
                encoder.refines(),
                encoder.last_quality(),
                bound,
            );
            if !decision.send && !encoder.holds_frame() {
                encoder.idle();
            }
            if decision.send || encoder.holds_frame() {
                let force_idr = decision.force_idr;
                decision.prepare(encoder);
                let encode_start_ns = crate::clock::now_ns();
                let outcome = if decision.send {
                    // A client's buffer may still be drawn into on the GPU when its commit
                    // arrives, and neither encoder waits on its fences itself.
                    if f.scanout
                        && let Some(client) = f.source.as_ref()
                    {
                        wayland::host::wait_gpu_done(client);
                    }
                    match f.shm.as_ref() {
                        Some(shm) => encode_shm_rows(shm, width, height, |rows, owner| {
                            encoder.encode_client_host(
                                rows,
                                owner,
                                (width.max(0) as usize) * 4,
                                cfg.use_gpu,
                                u64::from(f.frame_id),
                                decision.target_qp,
                                force_idr,
                            )
                        }),
                        None => f.buf.encode(
                            f.source.as_ref(),
                            encoder,
                            width,
                            cfg.use_gpu,
                            u64::from(f.frame_id),
                            decision.target_qp,
                            force_idr,
                        ),
                    }
                } else {
                    encoder.push_held(u64::from(f.frame_id))
                };
                crate::pipeline::refinement_coded(
                    &mut hw_state,
                    &settings,
                    &decision,
                    crate::pipeline::EncoderQuality::of(encoder),
                    (f.frame_id, encoder.last_reference()),
                    outcome.as_ref().map_or(0, Vec::len),
                    bound,
                    encoder.coded_capped(),
                );
                match outcome {
                    Ok(data) => {
                        hw_error_streak = 0;
                        hw_rebuilt = false;
                        if !data.is_empty() {
                            let encode_end_ns = crate::clock::now_ns();
                            if cfg.host && wayland::host::trace() {
                                eprintln!(
                                    "[HostTrace] output {} frame {} encoded +{:.2}ms {}B",
                                    cfg.display_id,
                                    f.frame_id,
                                    (encode_end_ns - f.captured_ns) as f64 / 1e6,
                                    data.len()
                                );
                            }
                            for (data, id, reference) in encoder.delivered_units(data, f.frame_id) {
                                out.push(EncodedStripe {
                                    data: Arc::new(data),
                                    codec: settings.codec,
                                    stripe_y_start: 0,
                                    stripe_height: height,
                                    frame_id: i32::from(id),
                                    timing: FrameTiming {
                                        capture_ns: f.captured_ns,
                                        encode_start_ns,
                                        encode_end_ns,
                                    },
                                    reference,
                                });
                            }
                        }
                    }
                    Err(e) if e == SHM_GONE => {
                        // The client took its pool away under the frame; the next frame
                        // composites whole and a key frame carries what this one held.
                        crate::log::debug!("[Wayland] Output {}: {e}.", cfg.display_id);
                        cfg.controls.force_idr.store(true, Ordering::Relaxed);
                    }
                    Err(e) if f.scanout => {
                        // The session is sound; the client's buffer is one its driver does
                        // not import, so the capture composites from here on. The frame it
                        // carried is lost, and a key frame puts its changes into the stream.
                        println!(
                            "[Wayland] Output {}: the encoder does not take the client's buffers in place ({e}); compositing.",
                            cfg.display_id
                        );
                        cfg.controls.scanout_refused.store(true, Ordering::Relaxed);
                        cfg.controls.force_idr.store(true, Ordering::Relaxed);
                    }
                    Err(e) => {
                        // One line per recovery window: a session failing at frame rate would
                        // otherwise write a line per frame for the life of the capture.
                        if hw_error_streak.is_multiple_of(HW_ERROR_RECOVERY_THRESHOLD) {
                            eprintln!("[Wayland] HW encode error: {e}");
                        }
                        hw_error_streak = hw_error_streak.saturating_add(1);
                        if hw_error_streak >= HW_ERROR_RECOVERY_THRESHOLD {
                            // The session persistently fails after having worked (driver
                            // hiccup, CUDA pressure from a co-tenant): rebuild it once with the
                            // startup selection, then demote — a readback session to the
                            // software encoders, a zero-copy one to a readback path, which the
                            // calloop builds once this thread ends. Streaming black frames
                            // forever is not an option. A session whose encodes keep failing
                            // still constructs, so the rebuild only counts as recovery until
                            // the next streak; otherwise the stream would rebuild in a loop.
                            hw_error_streak = 0;
                            let try_gpu = !hw_rebuilt;
                            let zero_copy_label = if zero_copy.is_some() {
                                "zero-copy"
                            } else {
                                "readback"
                            };
                            if try_gpu {
                                eprintln!(
                                    "[Wayland] rebuilding {zero_copy_label} HW encoder after repeated encode errors."
                                );
                            } else if zero_copy.is_some() {
                                eprintln!(
                                    "[Wayland] zero-copy HW encoder unrecoverable; demoting to readback encode."
                                );
                            } else {
                                eprintln!(
                                    "[Wayland] readback HW encoder unrecoverable; demoting to software encoding ({}).",
                                    encoders::software_library(settings.codec)
                                );
                            }
                            // The broken session is released before its replacement is opened:
                            // the failure it recovers from is usually device memory pressure,
                            // and holding both at once is what would make the rebuild fail too.
                            drop(video_encoder.take());
                            *video_encoder = match zero_copy.as_ref() {
                                Some(z) if try_gpu => {
                                    let mut attempt = settings.clone();
                                    encoders::select_frame_encoder(
                                        &mut attempt,
                                        FrameSource::Dmabuf {
                                            egl_display: z.egl_display as *const std::ffi::c_void,
                                        },
                                        None,
                                        "Wayland",
                                    )
                                }
                                Some(_) => None,
                                None => build_readback_encoders(
                                    &mut settings,
                                    try_gpu,
                                    cfg.use_gpu,
                                    None,
                                ),
                            };
                            cfg.controls.publish_scanout(video_encoder.as_ref());
                            if zero_copy.is_some() && video_encoder.is_none() {
                                given_up = true;
                            } else {
                                if !try_gpu {
                                    report::encoder_reason(
                                        "the hardware encoder failed repeatedly and was given up",
                                    );
                                }
                                hw_rebuilt = try_gpu && video_encoder.is_some();
                                cfg.controls.force_idr.store(true, Ordering::Relaxed);
                                let n = encoders::software::stripe_count(
                                    settings.height,
                                    settings.codec,
                                );
                                cfg.stats.n_stripes.store(n as u32, Ordering::Relaxed);
                                *cfg.stats.desc.lock().unwrap() = encoder_desc(
                                    &settings,
                                    video_encoder.as_ref(),
                                    zero_copy.is_some(),
                                );
                                set_wayland_active_codec(cfg.display_id, Some(settings.codec));
                                log_stream_settings(
                                    "Wayland",
                                    &settings,
                                    n,
                                    video_encoder.as_ref(),
                                );
                            }
                        }
                    }
                }
            }
        } else if let Some(rows) = f.buf.rows() {
            let mut damage = std::mem::take(&mut f.damage);
            if f.is_animated {
                damage.push(Rectangle::new((0, 0).into(), (width, height).into()));
            }
            let encode_start_ns = crate::clock::now_ns();
            let frame_id = f.frame_id;
            let mut run = |rows: &[u8]| {
                encoders::software::encode_cpu(
                    &mut stripes,
                    rows,
                    width,
                    height,
                    &damage,
                    &settings,
                    frame_id,
                    cfg.use_gpu,
                    false,
                    requested_idr,
                )
            };
            out = match f.shm.as_ref() {
                Some(shm) => match encode_shm_rows(shm, width, height, |rows, _| Ok(run(rows))) {
                    Ok(out) => out,
                    Err(e) => {
                        crate::log::debug!("[Wayland] Output {}: {e}.", cfg.display_id);
                        cfg.controls.force_idr.store(true, Ordering::Relaxed);
                        Vec::new()
                    }
                },
                None => run(rows),
            };
            FrameTiming::stamp(&mut out, f.captured_ns, encode_start_ns);
            if settings.codec.is_video() && !recording_sink.as_ref().is_some_and(|s| s.records()) {
                took_ns = Some(crate::clock::now_ns() - encode_start_ns);
            }
        }
        drop(guard);

        if !refined.is_empty() {
            let _ = cfg.deliver_tx.send(Delivery::Still(refined));
        }
        let WlFrame { id, buf, chop, .. } = f;
        pool.recycle_coded(id, buf, || match took_ns {
            Some(took_ns) => cfg.controls.coded.note(&out, took_ns),
            None => cfg.controls.coded.clear(),
        });
        cfg.stats.recycled.fetch_add(1, Ordering::Release);
        // An unserved request stays armed: on an infinite GOP an IDR lost to an encode
        // error or skip would never self-heal.
        if requested_idr && out.is_empty() {
            cfg.controls.force_idr.store(true, Ordering::Relaxed);
        }
        if !out.is_empty() {
            cfg.stats.frames.fetch_add(1, Ordering::Relaxed);
            cfg.stats
                .stripes
                .fetch_add(out.len() as u32, Ordering::Relaxed);
            if let Some(ref socket) = recording_sink {
                socket.write_frame(&out, settings.width, settings.height);
            }
            crate::recorder::wayland_tap(cfg.display_id, &out);
            let delivery = match chop {
                Some(mask) => Delivery::ChoppedFrame(out, mask),
                None => Delivery::Frame(out),
            };
            let _ = cfg.deliver_tx.send(delivery);
        }
        if given_up {
            break;
        }
    }
    let mut video_encoder = if zero_copy.is_some() {
        None
    } else {
        session.lock().unwrap().take()
    };
    // The host buffers NVENC pinned are this thread's pool's, freed once the thread ends, and
    // the client buffers whose rows it pinned are let go with their registrations. They are
    // unregistered while still mapped: an address freed while registered stays known to CUDA
    // at its old length, and a larger buffer a successor's pool gets there then fails its upload.
    if let Some(FrameEncoder::Nvenc(enc)) = video_encoder.as_mut() {
        enc.release_pinned_hosts();
    }
    crate::log::debug!(
        "[Wayland] Encode thread exiting (hw={}, stripes={}).",
        video_encoder.is_some(),
        stripes.len()
    );
    video_encoder
}

/// Tear down a capture's encode/delivery threads and pools, returning both join handles as
/// `(deliver, encode)` for the caller to place. NEITHER is joined here: this runs on the
/// calloop thread, which also dispatches Wayland clients and input, and either thread can be
/// parked behind a consumer still inside Python. A restart hands each handle to its
/// successor thread, which joins it off the event loop — the encode successor inheriting the
/// readback hardware session, the deliver successor keeping stripes in capture order across
/// the restart — and a plain stop hands both to the reaper. The zero-copy session (if any)
/// is left on the capture for the caller to reuse or drop, and so are the host frames its
/// thread may still be reading (`release_host_inflight`).
fn teardown_capture(
    cap: &mut wayland::frontend::WlCapture,
) -> (
    Option<std::thread::JoinHandle<()>>,
    Option<std::thread::JoinHandle<Option<FrameEncoder>>>,
) {
    if let Some(p) = cap.encode_pool.take() {
        p.shutdown();
    }
    if let Some(p) = cap.gpu_pool.take() {
        p.shutdown();
    }
    if let Some(flag) = cap.deliver_discard.take() {
        flag.store(true, Ordering::Relaxed);
    }
    let encode_join = cap.encode_join.take();
    if let Some(tx) = cap.deliver_tx.take() {
        drop(tx);
    }
    let join = cap.deliver_join.take();
    release_scanout_inflight(cap, true);
    // The last strong reference: dropping it here, before a following start binds its own
    // sink, is what keeps the outgoing sink's unlink from stripping the successor's socket
    // path. The encode thread holds only a Weak.
    cap.recording_sink = None;
    (join, encode_join)
}

/// Drop a stopped capture's zero-copy encoder, or leave it in `reaper` while its encode thread
/// holds it. The encoder goes on this thread, the calloop's: its EGLImage and CUDA teardown
/// races with neither the compositor's EGL display nor an encoder opened after it. The thread
/// is not waited for: the loop also carries input and every other display.
fn drop_zero_copy(cap: &mut wayland::frontend::WlCapture, reaper: &mut Vec<ZeroCopyEncoder>) {
    reaper.extend(cap.zero_copy.take());
    reap_zero_copy(reaper);
}

/// Drop the encoders in `reaper` that no encode thread holds any more.
fn reap_zero_copy(reaper: &mut Vec<ZeroCopyEncoder>) {
    reaper.retain(|session| {
        let encoder = match session.try_lock() {
            Ok(mut held) => held.take(),
            Err(TryLockError::Poisoned(held)) => held.into_inner().take(),
            Err(TryLockError::WouldBlock) => return true,
        };
        drop(encoder);
        false
    });
}

/// Stop a capture's zero-copy session: its encode thread ends after the frame in flight, and
/// its render targets go. False where none ran.
fn end_zero_copy(
    cap: &mut wayland::frontend::WlCapture,
    reaper: &mut Vec<ZeroCopyEncoder>,
) -> bool {
    let Some(pool) = cap.gpu_pool.take() else {
        return false;
    };
    pool.shutdown();
    drop_zero_copy(cap, reaper);
    cap.gpu_ring.clear();
    cap.host_still = None;
    cap.encode_controls.take_still_read();
    release_scanout_inflight(cap, true);
    true
}

/// Count a tick whose zero-copy render target the renderer refused to bind (`refused`) or
/// bound. True once `HW_ERROR_RECOVERY_THRESHOLD` refusals in a row: a target refused that
/// often publishes no frame, so the encode thread sees no failure to give the session up on.
fn note_target_bind(cap: &mut wayland::frontend::WlCapture, refused: bool) -> bool {
    if refused {
        cap.target_bind_refusals += 1;
    } else {
        cap.target_bind_refusals = 0;
    }
    cap.target_bind_refusals >= HW_ERROR_RECOVERY_THRESHOLD
}

/// Move a capture whose zero-copy session cannot go on to the readback path, as one given up
/// mid-stream: it composites into the display's own render target and reads it back for an
/// encode thread that still tries a hardware encoder. The zero-copy encode thread ends after
/// its frame in flight and hands the successor its place in the delivery order. False where
/// no zero-copy session ran.
fn demote_zero_copy_to_readback(
    cap: &mut wayland::frontend::WlCapture,
    reaper: &mut Vec<ZeroCopyEncoder>,
    display_id: u32,
    reason: &str,
) -> bool {
    if !end_zero_copy(cap, reaper) {
        return false;
    }
    cap.target_bind_refusals = 0;
    let _report = report::enter(&cap.report);
    report::capture("readback", false);
    report::capture_reason(reason);
    let predecessor = cap.encode_join.take();
    let s = &cap.settings;
    let try_gpu = s.codec.is_video() && !(s.use_cpu || s.encode_node_index == -1);
    bootstrap_readback_pool(cap, display_id, true, try_gpu, None, predecessor);
    cap.request_idr();
    true
}

/// Keep `frame` as the display's host content. Under a zero-copy session the frame it replaces
/// goes back to the host only once no frame in flight to the encode thread reads it.
fn retain_host_frame(
    host: &wayland::host::HostSession,
    cap: Option<&mut wayland::frontend::WlCapture>,
    display_id: u32,
    frame: wayland::host::HostFrame,
) {
    match cap {
        Some(cap) if cap.gpu_pool.is_some() => {
            if let Some(old) = host.swap_retained(display_id, frame) {
                cap.host_inflight.push((cap.host_retained_use, old));
            }
            cap.host_retained_use = 0;
            release_host_inflight(Some(host), cap, display_id, false);
        }
        _ => host.retain_frame(display_id, frame),
    }
}

/// `HostSession::detach_retained` for a GPU frame, which only a zero-copy session takes: the
/// renderer copies it into a buffer of the capture's own, which re-encodes then read, and the
/// stream's buffer goes back once no frame in flight reads it.
fn detach_retained_gpu(
    renderer: Option<&mut GlesRenderer>,
    gbm: Option<&RawGbmDevice<std::fs::File>>,
    host: &wayland::host::HostSession,
    cap: &mut wayland::frontend::WlCapture,
    display_id: u32,
    size: (i32, i32),
) {
    if !host.is_portal() || cap.gpu_pool.is_none() {
        return;
    }
    // The copy an encode in flight may still read is not drawn over.
    if cap.host_inflight.iter().any(|(_, f)| f.is_detached()) {
        return;
    }
    let Some(src) = host.with_retained(display_id, |r| {
        r.filter(|f| !f.is_detached() && (f.width, f.height) == size)
            .and_then(|f| f.dmabuf.clone())
    }) else {
        return;
    };
    let (Some(renderer), Some(gbm)) = (renderer, gbm) else {
        return;
    };
    let fits = |bo: &BufferObject<()>| (bo.width() as i32, bo.height() as i32) == size;
    if !cap.host_still.as_ref().is_some_and(|(bo, _)| fits(bo)) {
        cap.host_still = alloc_render_target(
            gbm,
            size.0.max(0) as u32,
            size.1.max(0) as u32,
            GbmFormat::Argb8888,
        )
        .ok()
        .map(|bo| {
            let dmabuf = create_dmabuf_from_bo(&bo);
            (bo, dmabuf)
        });
    }
    let Some((_, still)) = cap.host_still.as_mut() else {
        return;
    };
    match compose_host_frame(renderer, None, None, &src, still, size) {
        Ok(sync) if wait_render_fence(&sync, display_id) => {}
        Ok(_) => return,
        Err(e) => {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                eprintln!("[HostCapture] a still frame could not be copied out of the stream: {e}");
            }
            return;
        }
    }
    let still = still.clone();
    if let Some(copy) = host.with_retained(display_id, |r| r.map(|f| f.detached_into(still))) {
        retain_host_frame(host, Some(cap), display_id, copy);
    }
}

/// Hand back the pool reservations a render tick made and did not publish.
fn cancel_slots(
    node: &wayland::frontend::OutputNode,
    pool_slot: &mut Option<(usize, Vec<u8>)>,
    gpu_slot: &mut Option<(usize, Dmabuf)>,
) {
    let Some(cap) = node.capture.as_ref() else {
        return;
    };
    if let Some((id, buf)) = pool_slot.take()
        && let Some(pool) = cap.encode_pool.as_ref()
    {
        pool.cancel(id, buf);
    }
    if let Some((id, dmabuf)) = gpu_slot.take()
        && let Some(pool) = cap.gpu_pool.as_ref()
    {
        pool.cancel(id, dmabuf);
    }
}

/// Hand back to the host the frames its compositor blitted that a zero-copy encode no longer
/// reads: each once the encode thread is done with every frame published from it, or all of
/// them (`all`) where the capture is going away.
fn release_host_inflight(
    host: Option<&wayland::host::HostSession>,
    cap: &mut wayland::frontend::WlCapture,
    display_id: u32,
    all: bool,
) {
    if cap.host_inflight.is_empty() {
        return;
    }
    let done = cap.encode_stats.recycled.load(Ordering::Acquire);
    let (free, held): (Vec<_>, Vec<_>) = std::mem::take(&mut cap.host_inflight)
        .into_iter()
        .partition(|(last_use, _)| all || *last_use <= done);
    cap.host_inflight = held;
    if let Some(host) = host {
        for (_, frame) in free {
            host.release_frame(display_id, frame);
        }
    }
}

/// Let go of the client buffers encoded as they stood that no frame in flight reads anymore
/// (`WlCapture::scanout_inflight`), or all of them (`all`) where the capture or its zero-copy
/// session is going away: the last hold on one releases it to its client.
fn release_scanout_inflight(cap: &mut wayland::frontend::WlCapture, all: bool) {
    if cap.scanout_inflight.is_empty() {
        return;
    }
    let done = cap.encode_stats.recycled.load(Ordering::Acquire);
    cap.scanout_inflight
        .retain(|(last_use, _)| !all && *last_use > done);
}

/// Say, at debug, that a display's frames moved between compositing and a client's buffer,
/// or are composited for a new reason: the choice is made every frame, so only its change is
/// worth a line.
fn note_direct(
    cap: &mut wayland::frontend::WlCapture,
    display_id: u32,
    direct: &Result<String, &'static str>,
) {
    let now = direct.as_ref().map(|_| ()).map_err(|why| *why);
    if cap.direct == Some(now) {
        return;
    }
    cap.direct = Some(now);
    match direct {
        Ok(what) => crate::log::debug!(
            "[Wayland] Output {display_id}: encoding the covering client's {what} as it stands."
        ),
        Err(why) => crate::log::debug!("[Wayland] Output {display_id}: compositing: {why}."),
    }
}

/// The software cursor an output's frame draws, where it does: the theme that resolves a
/// named cursor, what the client set, where the pointer is on the output, and the time for
/// an animated cursor's frame.
struct SoftwareCursor<'a> {
    theme: &'a Cursor,
    icon: &'a Option<CursorImageStatus>,
    pos: Point<f64, Logical>,
    time: Duration,
}

/// What an output's frame is composed of, for `composition_elements`.
struct FrameScene<'a> {
    space: &'a Space<smithay::desktop::Window>,
    wm: Option<&'a wayland::wm::WmState>,
    /// `None` where the cursor is not drawn into the frame or the pointer is elsewhere.
    cursor: Option<SoftwareCursor<'a>>,
    /// A drag's icon and where its top-left corner lies on the output, while a drag carries one
    /// over it.
    drag_icon: Option<(
        &'a smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        Point<f64, Logical>,
    )>,
    overlay: &'a OverlayState,
    output: &'a Output,
    /// The output's origin in the layout.
    origin: Point<i32, Logical>,
    /// The frame's size in pixels.
    size: (i32, i32),
    scale: f64,
}

/// The render elements of an output's frame, topmost first: the software cursor, a drag's icon,
/// the watermark, the window manager's overlays, the overlay and top wlr-layer layers, the windows
/// with their frames, and the bottom and background layers. One list for both renderers, read
/// by `scanout_candidate` before anything is drawn.
fn composition_elements<R>(
    renderer: &mut R,
    scene: &FrameScene<'_>,
) -> Vec<CompositionElements<R, WaylandSurfaceRenderElement<R>>>
where
    R: smithay::backend::renderer::Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    use smithay::wayland::shell::wlr_layer::Layer;
    let mut elements = Vec::new();
    let scale = scene.scale;
    if let Some(cursor) = scene.cursor.as_ref() {
        let theme_scale = scale.round() as u32;
        match cursor.icon {
            Some(CursorImageStatus::Named(icon)) => {
                let name = wayland::frontend::cursor_icon_to_str(icon);
                if let Some(image) = cursor
                    .theme
                    .get_image_by_name(name, theme_scale, cursor.time)
                    && let Some(elem) = scene
                        .overlay
                        .get_cursor_element(renderer, image, cursor.pos, scale)
                {
                    elements.push(CompositionElements::Cursor(elem));
                }
            }
            Some(CursorImageStatus::Surface(surface)) => {
                let hot = cursor_surface_hotspot(surface).to_f64();
                let phys_pos = (cursor.pos - hot).to_physical(Scale::from(scale));
                let elem_result = with_states(surface, |states| {
                    WaylandSurfaceRenderElement::from_surface(
                        renderer,
                        surface,
                        states,
                        phys_pos,
                        1.0,
                        Kind::Cursor,
                    )
                });
                if let Ok(Some(cursor_elem)) = elem_result {
                    elements.push(CompositionElements::Surface(cursor_elem));
                }
            }
            Some(CursorImageStatus::Hidden) => {}
            None => {
                let image = cursor.theme.get_image(theme_scale, cursor.time);
                if let Some(elem) = scene
                    .overlay
                    .get_cursor_element(renderer, image, cursor.pos, scale)
                {
                    elements.push(CompositionElements::Cursor(elem));
                }
            }
        }
    }
    if let Some((surface, at)) = scene.drag_icon {
        let at = at.to_physical(Scale::from(scale)).to_i32_round();
        elements.extend(
            smithay::backend::renderer::element::surface::render_elements_from_surface_tree(
                renderer,
                surface,
                at,
                scale,
                1.0,
                Kind::Unspecified,
            )
            .into_iter()
            .map(CompositionElements::Surface),
        );
    }
    if let Some(elem) = scene.overlay.get_watermark_element(renderer) {
        elements.push(CompositionElements::Cursor(elem));
    }
    let logical: Size<i32, Logical> = (
        (f64::from(scene.size.0) / scale).round() as i32,
        (f64::from(scene.size.1) / scale).round() as i32,
    )
        .into();
    elements.extend(
        wayland::wm::overlay_elements(scene.wm, renderer, scene.origin, logical, scale)
            .into_iter()
            .map(CompositionElements::Cursor),
    );
    // The top layer (a desktop's panel) lies over the windows, except under a window the policy
    // shows fullscreen on top: a video or a game covers the panel, as it does on every desktop,
    // and the panel is back once the window leaves fullscreen. X11 override-redirect windows
    // (menus, tooltips, a tray's icon strip, a game's own full-screen window) lie over the top
    // layer, as Xwayland compositors stack them, since they place themselves; under a fullscreen
    // window they keep their place in the stacking, so a tray's strip stays under the game with
    // the panel it sits on.
    let fullscreen_on_top = wayland::wm::fullscreen_on_top(scene.space, scene.wm, scene.output);
    {
        let layer_map = layer_map_for_output(scene.output);
        push_layer_elements(renderer, &mut elements, &layer_map, Layer::Overlay, scale);
    }
    let lifted = |window: &&smithay::desktop::Window| {
        !fullscreen_on_top && wayland::frontend::is_override_redirect(window)
    };
    for window in scene
        .space
        .elements_for_output(scene.output)
        .rev()
        .filter(lifted)
    {
        push_window_elements(
            scene.space,
            scene.wm,
            renderer,
            &mut elements,
            window,
            scene.origin,
            scale,
        );
    }
    if !fullscreen_on_top {
        let layer_map = layer_map_for_output(scene.output);
        push_layer_elements(renderer, &mut elements, &layer_map, Layer::Top, scale);
    }
    push_ghost_elements(renderer, &mut elements, scene.wm, scene.origin, scale);
    for window in scene
        .space
        .elements_for_output(scene.output)
        .rev()
        .filter(|window| !lifted(window))
    {
        push_window_elements(
            scene.space,
            scene.wm,
            renderer,
            &mut elements,
            window,
            scene.origin,
            scale,
        );
    }
    {
        let layer_map = layer_map_for_output(scene.output);
        if fullscreen_on_top {
            push_layer_elements(renderer, &mut elements, &layer_map, Layer::Top, scale);
        }
        if !scene.wm.is_some_and(|wm| wm.shown_apart) {
            push_layer_elements(renderer, &mut elements, &layer_map, Layer::Bottom, scale);
            push_layer_elements(
                renderer,
                &mut elements,
                &layer_map,
                Layer::Background,
                scale,
            );
        }
    }
    elements
}

/// Minimum alpha byte (0..255) for a layer or CSD SHM surface pixel to stay in the seamless
/// chop mask, trimming rounded-corner anti-aliased fringes and outer drop shadows while keeping
/// translucent bars and menus intact.
const SURFACE_ALPHA_CUTOFF: u8 = 128;

/// Returns the committed `wl_buffer` attached to `states`, if any.
fn surface_wl_buffer(
    states: &smithay::wayland::compositor::SurfaceData,
) -> Option<smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer> {
    use smithay::backend::renderer::utils::RendererSurfaceState;
    use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
    use smithay::wayland::compositor::{BufferAssignment, SurfaceAttributes};

    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
    if let Some(BufferAssignment::NewBuffer(b)) = &attrs.current().buffer {
        return Some(b.clone());
    }
    if let Some(mutex) = states.data_map.get::<Mutex<RendererSurfaceState>>()
        && let Ok(renderer_state) = mutex.try_lock()
        && let Some(b) = renderer_state.buffer()
    {
        let wl_buffer: &WlBuffer = b;
        return Some(wl_buffer.clone());
    }
    None
}

/// Scans an `ARGB8888` SHM `buffer` covering output-local logical rectangle `surface_geo`,
/// optionally restricted to surface-local logical rectangle `clip`, pushing physical-pixel
/// rectangles where alpha >= `cutoff` into `rects`. Returns `true` when `buffer` was a valid
/// `ARGB8888` SHM buffer (even if completely transparent), or `false` when the caller should fall
/// back to geometric bounds (opaque `XRGB8888`, GPU dmabuf, or alpha too fine for a mask).
fn scan_shm_alpha_region(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    surface_geo: Rectangle<i32, Logical>,
    clip: Option<Rectangle<i32, Logical>>,
    scale: f64,
    cutoff: u8,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) -> bool {
    use smithay::reexports::wayland_server::protocol::wl_shm;

    if surface_geo.size.w <= 0 || surface_geo.size.h <= 0 {
        return true;
    }
    if rects.len() >= crate::chop::MAX_INPUT_RECTS {
        return false;
    }
    let scanned = with_buffer_contents(buffer, |ptr, len, spec| {
        if spec.format != wl_shm::Format::Argb8888
            || spec.width <= 0
            || spec.height <= 0
            || spec.offset < 0
        {
            return None;
        }
        let bw = usize::try_from(spec.width).ok()?;
        let bh = usize::try_from(spec.height).ok()?;
        let stride = usize::try_from(spec.stride).ok()?;
        if stride < bw.saturating_mul(4) {
            return None;
        }
        let offset = usize::try_from(spec.offset).ok()?;
        let needed = stride.saturating_mul(bh);
        if offset.saturating_add(needed) > len {
            return None;
        }
        let (bx0, by0, bx1, by1) = match clip {
            Some(c) => {
                let lx_to_bx = f64::from(spec.width) / f64::from(surface_geo.size.w);
                let ly_to_by = f64::from(spec.height) / f64::from(surface_geo.size.h);
                let x0 = (f64::from(c.loc.x) * lx_to_bx).floor().max(0.0) as usize;
                let y0 = (f64::from(c.loc.y) * ly_to_by).floor().max(0.0) as usize;
                let x1 = (f64::from(c.loc.x.saturating_add(c.size.w)) * lx_to_bx)
                    .ceil()
                    .max(0.0) as usize;
                let y1 = (f64::from(c.loc.y.saturating_add(c.size.h)) * ly_to_by)
                    .ceil()
                    .max(0.0) as usize;
                (x0.min(bw), y0.min(bh), x1.min(bw), y1.min(bh))
            }
            None => (0, 0, bw, bh),
        };
        let (Ok(cw), Ok(ch)) = (
            u16::try_from(bx1.saturating_sub(bx0)),
            u16::try_from(by1.saturating_sub(by0)),
        ) else {
            return None;
        };
        if cw == 0 || ch == 0 {
            return Some((
                crate::chop::ChopMask::empty(0, 0),
                bx0 as i32,
                by0 as i32,
                spec.width,
                spec.height,
            ));
        }
        // SAFETY: smithay maps the SHM pool for `len` bytes for the duration of this closure,
        // and `offset + needed <= len` is verified above.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let rows = &slice[offset..offset + needed];
        let mask = crate::chop::ChopMask::from_alpha_rows(cw, ch, |x, y| {
            let py = by0 + usize::from(y);
            let px = bx0 + usize::from(x);
            rows[py * stride + px * 4 + 3] >= cutoff
        })?;
        Some((mask, bx0 as i32, by0 as i32, spec.width, spec.height))
    })
    .ok()
    .flatten();

    let Some((mask, bx0, by0, bw, bh)) = scanned else {
        return false;
    };
    let sx = (f64::from(surface_geo.size.w) * scale) / f64::from(bw);
    let sy = (f64::from(surface_geo.size.h) * scale) / f64::from(bh);
    let base_x = f64::from(surface_geo.loc.x) * scale;
    let base_y = f64::from(surface_geo.loc.y) * scale;
    for r in mask.iter_rects() {
        let px0 = (base_x + f64::from(bx0 + i32::from(r.x)) * sx).floor() as i32;
        let py0 = (base_y + f64::from(by0 + i32::from(r.y)) * sy).floor() as i32;
        let px1 = (base_x + f64::from(bx0 + i32::from(r.x + r.w)) * sx).ceil() as i32;
        let py1 = (base_y + f64::from(by0 + i32::from(r.y + r.h)) * sy).ceil() as i32;
        if px1 > px0 && py1 > py0 {
            rects.push((px0, py0, px1 - px0, py1 - py0));
        }
    }
    true
}

/// The most rectangles of a layer surface's input region that are looked at one by one; its
/// program can name any number, and past this the surface is scanned whole.
const MAX_INPUT_REGION: usize = 64;

/// Whether looking at `region` one rectangle after the other reads as much as the whole surface
/// of `size`: one covers it, or they lie over each other.
fn region_reads_it_all(region: &[Rectangle<i32, Logical>], size: Size<i32, Logical>) -> bool {
    let side = |at: i32, length: i32, most: i32| {
        i64::from(at.saturating_add(length).clamp(0, most) - at.clamp(0, most)).max(0)
    };
    let read: i64 = region
        .iter()
        .map(|r| side(r.loc.x, r.size.w, size.w) * side(r.loc.y, r.size.h, size.h))
        .sum();
    read >= i64::from(size.w.max(0)) * i64::from(size.h.max(0))
}

/// Extracts the visible physical-pixel rectangles of a `Layer::Top` or `Layer::Overlay`
/// surface on `output` for seamless chopping.
///
/// Fullscreen layer surfaces (such as `selkies-desktop`'s wlr-layer-shell v5 panel and
/// notifications layers) anchor to all four edges and expose their real geometry via
/// `wl_surface::set_input_region`, or expand their input region across the whole output while a
/// popup grabs outside clicks. This reads `input_region` first (skipping empty regions like an
/// idle notifications layer) and trims the committed `ARGB8888` SHM alpha channel inside those
/// bounds so rounded floating panels, notification cards, and open menus never leave dark corners.
fn push_layer_chop_rects(
    surface: &smithay::desktop::LayerSurface,
    geo: Rectangle<i32, Logical>,
    scale: f64,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) {
    use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
    use smithay::wayland::compositor::{RectangleKind, SurfaceAttributes, with_states};

    enum LayerInput {
        Empty,
        Rects {
            rects: Vec<Rectangle<i32, Logical>>,
            buffer: Option<WlBuffer>,
        },
        ScanBuffer(Option<WlBuffer>),
    }

    let push_local = |rects: &mut Vec<(i32, i32, i32, i32)>, lx: i32, ly: i32, lw: i32, lh: i32| {
        if lw <= 0 || lh <= 0 {
            return;
        }
        let x0 = (f64::from(lx) * scale).floor() as i32;
        let y0 = (f64::from(ly) * scale).floor() as i32;
        let x1 = (f64::from(lx + lw) * scale).ceil() as i32;
        let y1 = (f64::from(ly + lh) * scale).ceil() as i32;
        if x1 > x0 && y1 > y0 {
            rects.push((x0, y0, x1 - x0, y1 - y0));
        }
    };

    let input = with_states(surface.wl_surface(), |states| {
        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
        let region_opt = attrs.current().input_region.clone();
        drop(attrs);
        match region_opt {
            Some(region) => {
                if region.rects.is_empty() {
                    return LayerInput::Empty;
                }
                let mut add_rects = Vec::new();
                let mut has_subtract = false;
                for (kind, r) in &region.rects {
                    match kind {
                        RectangleKind::Add => add_rects.push(*r),
                        RectangleKind::Subtract => {
                            has_subtract = true;
                        }
                    }
                }
                if add_rects.is_empty() {
                    LayerInput::Empty
                } else if has_subtract
                    || add_rects.len() > MAX_INPUT_REGION
                    || region_reads_it_all(&add_rects, geo.size)
                {
                    LayerInput::ScanBuffer(surface_wl_buffer(states))
                } else {
                    LayerInput::Rects {
                        rects: add_rects,
                        buffer: surface_wl_buffer(states),
                    }
                }
            }
            None => LayerInput::ScanBuffer(surface_wl_buffer(states)),
        }
    });

    match input {
        LayerInput::Empty => {}
        LayerInput::Rects {
            rects: add_rects,
            buffer,
        } => {
            for r in add_rects {
                let x0 = r.loc.x.clamp(0, geo.size.w);
                let y0 = r.loc.y.clamp(0, geo.size.h);
                let x1 = r.loc.x.saturating_add(r.size.w).clamp(0, geo.size.w);
                let y1 = r.loc.y.saturating_add(r.size.h).clamp(0, geo.size.h);
                if x1 > x0 && y1 > y0 {
                    let clip = Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into());
                    let scanned = buffer.as_ref().is_some_and(|buf| {
                        scan_shm_alpha_region(
                            buf,
                            geo,
                            Some(clip),
                            scale,
                            SURFACE_ALPHA_CUTOFF,
                            rects,
                        )
                    });
                    if !scanned {
                        push_local(rects, geo.loc.x + x0, geo.loc.y + y0, x1 - x0, y1 - y0);
                    }
                }
            }
        }
        LayerInput::ScanBuffer(buffer) => {
            let scanned = buffer.as_ref().is_some_and(|buf| {
                scan_shm_alpha_region(buf, geo, None, scale, SURFACE_ALPHA_CUTOFF, rects)
            });
            if !scanned {
                push_local(rects, geo.loc.x, geo.loc.y, geo.size.w, geo.size.h);
            }
        }
    }
}

/// Maximum corner patch width/height (in buffer pixels) scanned on GPU-backed CSD surfaces to
/// alpha-trim rounded corners without ever reading or cutting out a window's interior.
const CORNER_SCAN_MAX: i32 = 32;

/// Cached per-row corner trim offsets (in buffer pixels) for a GPU-backed Wayland surface so
/// steady-state frames and window drags incur zero GPU readbacks and can never cut out the
/// window's interior.
struct SurfaceChopCache {
    tex_size: (i32, i32),
    clip_buf: (i32, i32, i32, i32),
    ch: i32,
    tl: Vec<u16>,
    tr: Vec<u16>,
    bl: Vec<u16>,
    br: Vec<u16>,
}

/// Reads a small RGBA8 (`Fourcc::Abgr8888`) patch from `texture`, using direct `copy_texture`
/// when possible and falling back to an offscreen `GlesTexture` blit for external OES or
/// y-inverted textures.
fn read_gles_patch(
    renderer: &mut GlesRenderer,
    texture: &smithay::backend::renderer::gles::GlesTexture,
    region: Rectangle<i32, smithay::utils::Buffer>,
    src_transform: smithay::utils::Transform,
) -> Option<Vec<u8>> {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::gles::GlesTexture;
    use smithay::backend::renderer::{Bind, Color32F, ExportMem, Frame, Offscreen, Renderer};
    use smithay::utils::{Buffer as BufferCoord, Physical, Size, Transform};

    let bw = region.size.w;
    let bh = region.size.h;
    if bw <= 0 || bh <= 0 {
        return None;
    }
    let direct_mapping = if !texture.is_y_inverted() && src_transform == Transform::Normal {
        renderer
            .copy_texture(texture, region, Fourcc::Abgr8888)
            .ok()
    } else {
        None
    };

    let mapping = match direct_mapping {
        Some(m) => m,
        None => {
            let buf_size = Size::<i32, BufferCoord>::from((bw, bh));
            let mut scratch: GlesTexture =
                renderer.create_buffer(Fourcc::Abgr8888, buf_size).ok()?;
            let mut target = renderer.bind(&mut scratch).ok()?;
            let dst = Rectangle::<i32, Physical>::from_size((bw, bh).into());
            let src = Rectangle::<f64, BufferCoord>::new(
                (f64::from(region.loc.x), f64::from(region.loc.y)).into(),
                (f64::from(bw), f64::from(bh)).into(),
            );
            let sync = renderer
                .render(&mut target, (bw, bh).into(), Transform::Normal)
                .and_then(|mut frame| {
                    frame.clear(Color32F::TRANSPARENT, &[dst])?;
                    frame.render_texture_from_to(
                        texture,
                        src,
                        dst,
                        &[dst],
                        &[],
                        src_transform,
                        1.0,
                        None,
                        &[],
                    )?;
                    frame.finish()
                })
                .ok()?;
            // Do not call unbounded `sync.wait()` on NVIDIA EGL (flush=false deadlocks);
            // `copy_framebuffer` below executes `glReadPixels` in-order on the same GL context.
            drop(sync);
            let full = Rectangle::<i32, BufferCoord>::from_size((bw, bh).into());
            renderer
                .copy_framebuffer(&target, full, Fourcc::Abgr8888)
                .ok()?
        }
    };

    let bytes = renderer.map_texture(&mapping).ok()?;
    let needed = (bw as usize).saturating_mul(bh as usize).saturating_mul(4);
    if bytes.len() < needed {
        return None;
    }
    Some(bytes[..needed].to_vec())
}

/// Scans only the four outer corners (`<= CORNER_SCAN_MAX` buffer pixels each) of a GPU-backed
/// [`GlesTexture`] covering output-local logical rectangle `surface_geo` clipped to `clip`,
/// keeping the entire interior unconditionally opaque so partial/async XWayland or Chromium tile
/// commits can never cut off a window or poison the cache.
///
/// Results are cached in `surf`'s `SurfaceData` by `(tex_size, clip_buf)` only once all four
/// corner inner anchors are opaque. Returns `false` when the texture has no alpha channel or is
/// too small to corner-trim, telling the caller to emit the full clipped rectangle.
#[expect(
    clippy::too_many_arguments,
    reason = "corner alpha scan needs renderer, surface, texture, geometry, clip, transform, and scale"
)]
fn scan_gles_alpha_region(
    renderer: &mut GlesRenderer,
    surf: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    texture: &smithay::backend::renderer::gles::GlesTexture,
    surface_geo: Rectangle<i32, Logical>,
    clip: Rectangle<i32, Logical>,
    src_transform: smithay::utils::Transform,
    scale: f64,
    cutoff: u8,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) -> bool {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::Texture;
    use smithay::utils::Buffer as BufferCoord;
    use smithay::wayland::compositor::with_states;

    if surface_geo.size.w <= 0 || surface_geo.size.h <= 0 || clip.size.w <= 0 || clip.size.h <= 0 {
        return false;
    }
    if matches!(
        texture.format(),
        Some(Fourcc::Xrgb8888 | Fourcc::Xbgr8888 | Fourcc::Rgbx8888 | Fourcc::Bgrx8888)
    ) {
        return false;
    }
    let tex_size = texture.size();
    if tex_size.w <= 0 || tex_size.h <= 0 {
        return false;
    }
    let lx_to_bx = f64::from(tex_size.w) / f64::from(surface_geo.size.w);
    let ly_to_by = f64::from(tex_size.h) / f64::from(surface_geo.size.h);
    let bx0 = ((f64::from(clip.loc.x) * lx_to_bx).floor() as i32).clamp(0, tex_size.w);
    let by0 = ((f64::from(clip.loc.y) * ly_to_by).floor() as i32).clamp(0, tex_size.h);
    let bx1 = ((f64::from(clip.loc.x.saturating_add(clip.size.w)) * lx_to_bx).ceil() as i32)
        .clamp(0, tex_size.w);
    let by1 = ((f64::from(clip.loc.y.saturating_add(clip.size.h)) * ly_to_by).ceil() as i32)
        .clamp(0, tex_size.h);
    let bw = bx1.saturating_sub(bx0);
    let bh = by1.saturating_sub(by0);
    let cw = (bw / 2).min(CORNER_SCAN_MAX);
    let ch = (bh / 2).min(CORNER_SCAN_MAX);
    if cw <= 0 || ch <= 0 {
        return false;
    }

    let key_tex = (tex_size.w, tex_size.h);
    let key_clip = (bx0, by0, bw, bh);
    let emit_trims = |ch: i32,
                      tl: &[u16],
                      tr: &[u16],
                      bl: &[u16],
                      br: &[u16],
                      rects: &mut Vec<(i32, i32, i32, i32)>| {
        let sx = (f64::from(surface_geo.size.w) * scale) / f64::from(tex_size.w);
        let sy = (f64::from(surface_geo.size.h) * scale) / f64::from(tex_size.h);
        let base_x = f64::from(surface_geo.loc.x) * scale;
        let base_y = f64::from(surface_geo.loc.y) * scale;
        let mut push_band = |ry0: i32, ry1: i32, rx0: i32, rx1: i32| {
            if rx1 <= rx0 || ry1 <= ry0 {
                return;
            }
            let px0 = (base_x + f64::from(bx0 + rx0) * sx).floor() as i32;
            let py0 = (base_y + f64::from(by0 + ry0) * sy).floor() as i32;
            let px1 = (base_x + f64::from(bx0 + rx1) * sx).ceil() as i32;
            let py1 = (base_y + f64::from(by0 + ry1) * sy).ceil() as i32;
            if px1 > px0 && py1 > py0 {
                rects.push((px0, py0, px1 - px0, py1 - py0));
            }
        };
        let emit_strip =
            |y_base: i32, left: &[u16], right: &[u16], push: &mut dyn FnMut(i32, i32, i32, i32)| {
                let mut run: Option<(i32, i32, i32)> = None; // (start_y, l, r)
                for (i, (&l, &r)) in left.iter().zip(right.iter()).enumerate() {
                    let y = y_base + i as i32;
                    let rx0 = i32::from(l);
                    let rx1 = bw.saturating_sub(i32::from(r));
                    match run {
                        Some((sy0, rl, rr)) if rl == rx0 && rr == rx1 => {
                            let _ = sy0;
                        }
                        Some((sy0, rl, rr)) => {
                            push(sy0, y, rl, rr);
                            run = Some((y, rx0, rx1));
                        }
                        None => run = Some((y, rx0, rx1)),
                    }
                }
                if let Some((sy0, rl, rr)) = run {
                    push(sy0, y_base + left.len() as i32, rl, rr);
                }
            };
        emit_strip(0, tl, tr, &mut push_band);
        push_band(ch, bh - ch, 0, bw);
        emit_strip(bh - ch, bl, br, &mut push_band);
    };

    let cached_hit = with_states(surf, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(|| Mutex::new(None::<SurfaceChopCache>));
        if let Some(cell) = states.data_map.get::<Mutex<Option<SurfaceChopCache>>>()
            && let Ok(guard) = cell.lock()
            && let Some(cached) = guard.as_ref()
            && cached.tex_size == key_tex
            && cached.clip_buf == key_clip
        {
            emit_trims(
                cached.ch, &cached.tl, &cached.tr, &cached.bl, &cached.br, rects,
            );
            return true;
        }
        false
    });
    if cached_hit {
        return true;
    }

    let cw_u = cw as usize;
    let ch_u = ch as usize;
    let mut incomplete = false;
    let mut scan_corner = |rx: i32, ry: i32, from_right: bool, anchor_bottom: bool| -> Vec<u16> {
        let region = Rectangle::<i32, BufferCoord>::new((rx, ry).into(), (cw, ch).into());
        let Some(bytes) = read_gles_patch(renderer, texture, region, src_transform) else {
            incomplete = true;
            return vec![0; ch_u];
        };
        let ax = if from_right { 0 } else { cw_u - 1 };
        let ay = if anchor_bottom { ch_u - 1 } else { 0 };
        if bytes[(ay * cw_u + ax) * 4 + 3] < cutoff {
            // Buffer has not been painted at this corner's inner anchor yet; keep it square and
            // defer caching until the client finishes painting.
            incomplete = true;
            return vec![0; ch_u];
        }
        let mut trims = Vec::with_capacity(ch_u);
        for y in 0..ch_u {
            let row = y * cw_u * 4;
            let mut trim = 0u16;
            if from_right {
                for x in (0..cw_u).rev() {
                    if bytes[row + x * 4 + 3] >= cutoff {
                        break;
                    }
                    trim += 1;
                }
            } else {
                for x in 0..cw_u {
                    if bytes[row + x * 4 + 3] >= cutoff {
                        break;
                    }
                    trim += 1;
                }
            }
            trims.push(trim);
        }
        trims
    };

    let tl = scan_corner(bx0, by0, false, true);
    let tr = scan_corner(bx0 + bw - cw, by0, true, true);
    let bl = scan_corner(bx0, by0 + bh - ch, false, false);
    let br = scan_corner(bx0 + bw - cw, by0 + bh - ch, true, false);

    emit_trims(ch, &tl, &tr, &bl, &br, rects);
    if !incomplete {
        with_states(surf, |states| {
            if let Some(cell) = states.data_map.get::<Mutex<Option<SurfaceChopCache>>>()
                && let Ok(mut guard) = cell.lock()
            {
                *guard = Some(SurfaceChopCache {
                    tex_size: key_tex,
                    clip_buf: key_clip,
                    ch,
                    tl,
                    tr,
                    bl,
                    br,
                });
            }
        });
    }
    true
}

/// Extracts the visible physical-pixel rectangles of an undecorated Wayland surface tree (such as
/// a CSD window or popup, including any child subsurfaces) whose window geometry `geo` sits at
/// layout position `window_loc`.
///
/// For each surface in the tree whose clipped bounds intersect `geo`: if the surface's committed
/// `opaque_region` already covers the clipped area, emits the single rectangle in O(1); otherwise
/// trims transparent corners and margins via [`scan_shm_alpha_region`] (for `ARGB8888` SHM
/// buffers) or cached [`scan_gles_alpha_region`] (for GPU/DMA-BUF buffers such as Chromium and
/// GTK4), falling back to the clipped bounds when opaque or unreadable.
fn push_surface_chop_rects(
    renderer: Option<&mut GlesRenderer>,
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    window_loc: Point<i32, Logical>,
    geo: Rectangle<i32, Logical>,
    origin: Point<i32, Logical>,
    scale: f64,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) {
    use smithay::backend::renderer::gles::GlesTexture;
    use smithay::backend::renderer::utils::RendererSurfaceState;
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    use smithay::wayland::compositor::{
        RectangleKind, SubsurfaceCachedState, SurfaceAttributes, TraversalAction, with_states,
        with_surface_tree_downward,
    };

    if geo.size.w <= 0 || geo.size.h <= 0 {
        return;
    }

    let mut nodes: Vec<(WlSurface, Point<i32, Logical>)> = Vec::new();
    with_surface_tree_downward(
        surface,
        (true, Point::<i32, Logical>::from((0, 0))),
        |_s, states, &(is_root, parent_loc)| {
            let loc = if is_root {
                parent_loc
            } else {
                let mut sub = states.cached_state.get::<SubsurfaceCachedState>();
                parent_loc + sub.current().location
            };
            TraversalAction::DoChildren((false, loc))
        },
        |s, _, &(_, loc)| {
            nodes.push((s.clone(), loc));
        },
        |_, _, _| true,
    );

    let mut renderer = renderer;
    let renderer_id = renderer.as_ref().map(|r| r.context_id());
    let geo_x0 = geo.loc.x;
    let geo_y0 = geo.loc.y;
    let geo_x1 = geo.loc.x.saturating_add(geo.size.w);
    let geo_y1 = geo.loc.y.saturating_add(geo.size.h);

    let before = rects.len();
    for (surf, sub_loc) in nodes {
        let info = with_states(&surf, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let current = attrs.current();
            let buf_scale = current.buffer_scale.max(1);
            let buf_transform = current.buffer_transform.into();
            let opaque_rects = current.opaque_region.as_ref().map(|r| r.rects.clone());
            drop(attrs);

            let buffer = surface_wl_buffer(states);
            let mut surf_size: Option<(i32, i32)> = None;
            let mut gles_tex: Option<GlesTexture> = None;
            if let Some(mutex) = states.data_map.get::<Mutex<RendererSurfaceState>>()
                && let Ok(rs) = mutex.try_lock()
            {
                if let Some(sz) = rs.surface_size() {
                    surf_size = Some((sz.w, sz.h));
                }
                if let Some(rid) = renderer_id.as_ref() {
                    gles_tex = rs.texture::<GlesTexture>(rid.clone()).cloned();
                }
            }
            if surf_size.is_none()
                && let Some(buf) = buffer.as_ref()
            {
                surf_size = with_buffer_contents(buf, |_, _, spec| {
                    (spec.width / buf_scale, spec.height / buf_scale)
                })
                .ok();
            }
            (surf_size, opaque_rects, buffer, gles_tex, buf_transform)
        });

        let (Some((sw, sh)), opaque_rects, buffer, gles_tex, buf_transform) = info else {
            continue;
        };
        if sw <= 0 || sh <= 0 {
            continue;
        }
        let sx0 = sub_loc.x.max(geo_x0);
        let sy0 = sub_loc.y.max(geo_y0);
        let sx1 = sub_loc.x.saturating_add(sw).min(geo_x1);
        let sy1 = sub_loc.y.saturating_add(sh).min(geo_y1);
        if sx1 <= sx0 || sy1 <= sy0 {
            continue;
        }
        let local_clip = Rectangle::new(
            (sx0 - sub_loc.x, sy0 - sub_loc.y).into(),
            (sx1 - sx0, sy1 - sy0).into(),
        );
        let surface_geo = Rectangle::new(
            (
                window_loc.x - geo.loc.x + sub_loc.x - origin.x,
                window_loc.y - geo.loc.y + sub_loc.y - origin.y,
            )
                .into(),
            (sw, sh).into(),
        );
        let push_clipped = |rects: &mut Vec<(i32, i32, i32, i32)>| {
            let lx = window_loc.x + (sx0 - geo.loc.x) - origin.x;
            let ly = window_loc.y + (sy0 - geo.loc.y) - origin.y;
            let x0 = (f64::from(lx) * scale).floor() as i32;
            let y0 = (f64::from(ly) * scale).floor() as i32;
            let x1 = (f64::from(lx + (sx1 - sx0)) * scale).ceil() as i32;
            let y1 = (f64::from(ly + (sy1 - sy0)) * scale).ceil() as i32;
            if x1 > x0 && y1 > y0 {
                rects.push((x0, y0, x1 - x0, y1 - y0));
            }
        };

        let fully_opaque = opaque_rects.as_ref().is_some_and(|region| {
            let mut has_subtract = false;
            let mut covers = false;
            for (kind, r) in region {
                match kind {
                    RectangleKind::Add => {
                        if r.loc.x <= local_clip.loc.x
                            && r.loc.y <= local_clip.loc.y
                            && r.loc.x.saturating_add(r.size.w)
                                >= local_clip.loc.x.saturating_add(local_clip.size.w)
                            && r.loc.y.saturating_add(r.size.h)
                                >= local_clip.loc.y.saturating_add(local_clip.size.h)
                        {
                            covers = true;
                        }
                    }
                    RectangleKind::Subtract => has_subtract = true,
                }
            }
            covers && !has_subtract
        });
        if fully_opaque {
            push_clipped(rects);
            continue;
        }
        if let Some(buf) = buffer.as_ref()
            && scan_shm_alpha_region(
                buf,
                surface_geo,
                Some(local_clip),
                scale,
                SURFACE_ALPHA_CUTOFF,
                rects,
            )
        {
            continue;
        }
        if let (Some(r), Some(tex)) = (renderer.as_deref_mut(), gles_tex.as_ref())
            && scan_gles_alpha_region(
                r,
                &surf,
                tex,
                surface_geo,
                local_clip,
                buf_transform,
                scale,
                SURFACE_ALPHA_CUTOFF,
                rects,
            )
        {
            continue;
        }
        push_clipped(rects);
    }
    // Never let a mapped surface vanish during a transient buffer swap where surface_size is
    // momentarily unavailable.
    if rects.len() == before {
        let lx = window_loc.x - origin.x;
        let ly = window_loc.y - origin.y;
        let x0 = (f64::from(lx) * scale).floor() as i32;
        let y0 = (f64::from(ly) * scale).floor() as i32;
        let x1 = (f64::from(lx + geo.size.w) * scale).ceil() as i32;
        let y1 = (f64::from(ly + geo.size.h) * scale).ceil() as i32;
        if x1 > x0 && y1 > y0 {
            rects.push((x0, y0, x1 - x0, y1 - y0));
        }
    }
}

/// Computes the serialized Y-X banded [`crate::chop::ChopMask`] for `output` at the instant this
/// frame is rendered, covering every visible non-wallpaper surface with alpha-trimmed curved
/// corners (managed windows + SSD frames, CSD windows, popups, X11 override-redirect windows,
/// top/overlay layers such as panels and notifications, WM overlays, ghosts, and drag icons).
fn output_chop_mask(
    state: &AppState,
    mut renderer: Option<&mut GlesRenderer>,
    output: &Output,
    origin: Point<i32, Logical>,
    size: (i32, i32),
    scale: f64,
    drag_icon: Option<(
        &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
        Point<f64, Logical>,
    )>,
) -> Option<Arc<[u8]>> {
    use smithay::desktop::PopupManager;
    use smithay::wayland::shell::wlr_layer::Layer;
    let wm = state.wm.as_ref().filter(|wm| wm.shown_apart)?;
    let (Ok(w), Ok(h)) = (u16::try_from(size.0), u16::try_from(size.1)) else {
        return None;
    };
    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
    // Where the rectangles of each window, popup, and layer end (`ChopMask::encode_shapes`).
    let mut ends: Vec<usize> = Vec::new();
    let push_logical =
        |rects: &mut Vec<(i32, i32, i32, i32)>, rx: i32, ry: i32, rw: i32, rh: i32| {
            if rw <= 0 || rh <= 0 {
                return;
            }
            let lx = rx - origin.x;
            let ly = ry - origin.y;
            let x0 = (f64::from(lx) * scale).floor() as i32;
            let y0 = (f64::from(ly) * scale).floor() as i32;
            let x1 = (f64::from(lx + rw) * scale).ceil() as i32;
            let y1 = (f64::from(ly + rh) * scale).ceil() as i32;
            if x1 > x0 && y1 > y0 {
                rects.push((x0, y0, x1 - x0, y1 - y0));
            }
        };

    for window in state.space.elements_for_output(output) {
        if window
            .x11_surface()
            .and_then(|s| s.window_type())
            .is_some_and(|t| t == smithay::xwayland::xwm::WmWindowType::Desktop)
        {
            continue;
        }
        let Some(loc) = state.space.element_location(window) else {
            continue;
        };
        let geo = window.geometry();
        let id = wayland::frontend::window_meta(window).map(|m| m.id);
        let frame = id.and_then(|id| wm.frames.get(&id));
        if let Some(effect) = id.and_then(|id| wm.effects.get(&id).copied()) {
            if effect.alpha > 0.0 && effect.rect.w > 0 && effect.rect.h > 0 {
                push_logical(
                    &mut rects,
                    effect.rect.x,
                    effect.rect.y,
                    effect.rect.w,
                    effect.rect.h,
                );
                if let Some(frame) = frame {
                    let client = id
                        .and_then(|id| wm.rects.get(&id).copied())
                        .unwrap_or(crate::wm::Rect::new(loc.x, loc.y, geo.size.w, geo.size.h));
                    let sx = f64::from(effect.rect.w) / f64::from(client.w.max(1));
                    let sy = f64::from(effect.rect.h) / f64::from(client.h.max(1));
                    wayland::wm::push_frame_chop(
                        frame,
                        (f64::from(effect.rect.x), f64::from(effect.rect.y)),
                        (sx, sy),
                        origin,
                        scale,
                        &mut rects,
                    );
                }
            }
        } else if let Some(frame) = frame {
            push_logical(&mut rects, loc.x, loc.y, geo.size.w, geo.size.h);
            wayland::wm::push_frame_chop(
                frame,
                (f64::from(loc.x), f64::from(loc.y)),
                (1.0, 1.0),
                origin,
                scale,
                &mut rects,
            );
        } else if let Some(root) = window.wl_surface() {
            push_surface_chop_rects(
                renderer.as_deref_mut(),
                &root,
                loc,
                geo,
                origin,
                scale,
                &mut rects,
            );
        } else {
            push_logical(&mut rects, loc.x, loc.y, geo.size.w, geo.size.h);
        }
        ends.push(rects.len());
        if let Some(root) = window.wl_surface() {
            for (popup, at) in PopupManager::popups_for_surface(&root) {
                let pgeo = popup.geometry();
                let pat = loc + at;
                push_surface_chop_rects(
                    renderer.as_deref_mut(),
                    popup.wl_surface(),
                    pat,
                    pgeo,
                    origin,
                    scale,
                    &mut rects,
                );
                ends.push(rects.len());
            }
        }
    }

    for overlay in wm.overlays.values() {
        wayland::wm::push_overlay_chop(overlay, origin, scale, &mut rects);
        ends.push(rects.len());
    }

    for (&id, ghost) in &wm.ghosts {
        let client_rect = wm.effects.get(&id).map_or(ghost.geometry, |e| e.rect);
        push_logical(
            &mut rects,
            client_rect.x,
            client_rect.y,
            client_rect.w,
            client_rect.h,
        );
        if let Some(frame) = &ghost.frame {
            let sx = f64::from(client_rect.w) / f64::from(ghost.geometry.w.max(1));
            let sy = f64::from(client_rect.h) / f64::from(ghost.geometry.h.max(1));
            wayland::wm::push_frame_chop(
                frame,
                (f64::from(client_rect.x), f64::from(client_rect.y)),
                (sx, sy),
                origin,
                scale,
                &mut rects,
            );
        }
        ends.push(rects.len());
    }

    if let Some((surface, at)) = drag_icon {
        let icon_geo = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0));
        push_logical(
            &mut rects,
            origin.x + at.x.floor() as i32 + icon_geo.loc.x,
            origin.y + at.y.floor() as i32 + icon_geo.loc.y,
            icon_geo.size.w,
            icon_geo.size.h,
        );
        ends.push(rects.len());
    }

    let layer_map = layer_map_for_output(output);
    let zone = layer_map.non_exclusive_zone();
    let logical_w = (f64::from(size.0) / scale).round() as i32;
    let logical_h = (f64::from(size.1) / scale).round() as i32;
    let to_px = |v: i32| {
        ((f64::from(v.max(0)) * scale).round() as i32).clamp(0, i32::from(u16::MAX)) as u16
    };
    let insets = if zone.size.w > 0 && zone.size.h > 0 {
        [
            to_px(zone.loc.y).min(h),
            to_px(logical_h - zone.loc.y.saturating_add(zone.size.h)).min(h),
            to_px(zone.loc.x).min(w),
            to_px(logical_w - zone.loc.x.saturating_add(zone.size.w)).min(w),
        ]
    } else {
        [0; 4]
    };
    for surface in layer_map.layers() {
        if matches!(surface.layer(), Layer::Top | Layer::Overlay)
            && let Some(geo) = layer_map.layer_geometry(surface)
        {
            push_layer_chop_rects(surface, geo, scale, &mut rects);
            ends.push(rects.len());
        }
    }

    crate::chop::ChopMask::encode_shapes((w, h), &rects, &ends, insets).map(Arc::from)
}

/// The surface whose buffer is an output's frame as it stands, or why there is none.
///
/// Decided from the frame's element list every frame, as a display compositor picks direct
/// scanout: the topmost element on the output has to be a surface drawn over exactly the
/// output, unscaled, uncropped, untransformed, at full alpha, and opaque throughout, so its
/// buffer holds the frame pixel for pixel and hides everything under it. A cursor drawn into
/// the frame, a watermark, an overlay or frame of the window manager, a layer surface, a
/// popup, or a second window on the output is on top of it or beside it, and ends the direct
/// path the frame it appears. The client whose buffer qualifies is the usual full-screen
/// case: a game, a kiosk browser, a maximized window under a policy that frames none.
fn scanout_candidate<R>(
    elements: &[CompositionElements<R, WaylandSurfaceRenderElement<R>>],
    size: (i32, i32),
    scale: f64,
) -> Result<&WaylandSurfaceRenderElement<R>, &'static str>
where
    R: smithay::backend::renderer::Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + 'static,
{
    let full = Rectangle::<i32, Physical>::from_size(size.into());
    let scale = Scale::from(scale);
    let Some(top) = elements.iter().find(|e| e.geometry(scale).overlaps(full)) else {
        return Err("nothing is on the output");
    };
    let surface = match top {
        CompositionElements::Space(SpaceRenderElements::Surface(s))
        | CompositionElements::Surface(s)
            if s.kind() != Kind::Cursor =>
        {
            s
        }
        _ => return Err("something is drawn over the window"),
    };
    if surface.alpha() < 1.0 {
        return Err("the window is translucent");
    }
    if surface.geometry(scale) != full {
        return Err("the window does not cover the output");
    }
    if surface.transform() != Transform::Normal {
        return Err("the buffer is transformed");
    }
    let buffer_full = Rectangle::<f64, smithay::utils::Buffer>::from_size(
        (f64::from(size.0), f64::from(size.1)).into(),
    );
    if surface.src() != buffer_full {
        return Err("the buffer is scaled or cropped");
    }
    if !full
        .subtract_rects(surface.opaque_regions(scale).iter().copied())
        .is_empty()
    {
        return Err("the window is not opaque throughout");
    }
    Ok(surface)
}

/// A client's dmabuf the zero-copy session encodes as it stands, with its description for the
/// log, and a hold on the buffer, or why the session cannot take it: both hardware sessions
/// import one of the four packed 8-bit RGB formats at their own width and height, so only a
/// buffer of the capture's size qualifies, and of no more planes than the session's encoder
/// imports (`planes`: VA-API maps a compressed layout's metadata plane, NVENC one plane), and
/// laid out linearly where the encoder takes no modifier with it (`modifiers`, false for i965,
/// whose import reads a client's Y-tiled buffer as rows, a checkerboard), and of a layout the
/// encoder's driver reads (`reader`: radeonsi misreads DCC). What the driver then makes of its
/// modifier and pitch only the import says, and a refusal there ends the direct path for the
/// capture (`WlEncodeControls::scanout_refused`).
fn scanout_dmabuf<R: smithay::backend::renderer::Renderer + ImportAll>(
    surface: &WaylandSurfaceRenderElement<R>,
    size: (i32, i32),
    planes: usize,
    modifiers: bool,
    reader: DmabufReader,
) -> Result<(Dmabuf, SurfaceBuffer, String), &'static str> {
    let buffer = surface.buffer();
    let dmabuf = get_dmabuf(buffer).map_err(|_| "the window's buffer is in system memory")?;
    if (dmabuf.width() as i32, dmabuf.height() as i32) != size {
        return Err("the buffer is not the size of the capture");
    }
    if dmabuf.num_planes() > planes {
        return Err("the buffer has more planes than the encoder imports");
    }
    let format = dmabuf.format();
    if !matches!(
        format.code,
        Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888
    ) {
        return Err("the buffer's format is not one the encoder imports");
    }
    if !modifiers && !matches!(format.modifier, Modifier::Linear | Modifier::Invalid) {
        return Err("the encoder takes no tiled buffer without its modifier");
    }
    if !reader.reads(u64::from(format.modifier)) {
        return Err("the encoder's driver misreads the buffer's layout");
    }
    let what = format!(
        "{:?} dmabuf (modifier {:#x})",
        format.code,
        u64::from(format.modifier)
    );
    Ok((dmabuf.clone(), buffer.clone(), what))
}

/// A client's shm buffer the readback path encodes where it lies, with its description for
/// the log, or why not: the rows have to be what the pool's are, B,G,R,A (`ARGB8888` or
/// `XRGB8888`) packed at the capture's width, since the encoders read them at that pitch.
fn scanout_shm<R: smithay::backend::renderer::Renderer + ImportAll>(
    surface: &WaylandSurfaceRenderElement<R>,
    size: (i32, i32),
) -> Result<(SurfaceBuffer, String), &'static str> {
    use smithay::reexports::wayland_server::protocol::wl_shm;
    let buffer = surface.buffer();
    let layout = with_buffer_contents(buffer, |_, len, data| {
        let fits = matches!(
            data.format,
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
        ) && (data.width, data.height) == size
            && data.stride == size.0.saturating_mul(4)
            && data.offset >= 0
            && (data.offset as usize).saturating_add(
                (data.height.max(0) as usize).saturating_mul(data.stride.max(0) as usize),
            ) <= len;
        fits.then(|| format!("{:?} shm buffer", data.format))
    })
    .map_err(|_| "the window's buffer is on the GPU")?;
    layout
        .map(|what| (buffer.clone(), what))
        .ok_or("the buffer's format or layout is not the pool's")
}

/// The error `encode_shm_rows` returns where the client's pool no longer holds the frame.
const SHM_GONE: &str = "the client's shm buffer is gone";

/// Run `encode` on the rows of a client's shm buffer a frame names (`WlFrame::shm`), `height`
/// rows of `width` pixels packed four bytes each: the pool's mapping is valid only inside this
/// call, so the encode runs inside it, handed the buffer's data as well, which tells the buffer
/// apart for an encoder that keeps its rows page-locked past the call. `SHM_GONE` where the pool
/// was resized or destroyed under the frame.
fn encode_shm_rows<T>(
    buffer: &SurfaceBuffer,
    width: i32,
    height: i32,
    encode: impl FnOnce(&[u8], &encoders::client_pins::RowsOwner) -> Result<T, String>,
) -> Result<T, String> {
    use smithay::reexports::wayland_server::Resource;
    let owner = buffer.object_data().ok_or_else(|| SHM_GONE.to_string())?;
    with_buffer_contents(buffer, |ptr, len, data| {
        let stride = (width.max(0) as usize) * 4;
        let offset = data.offset.max(0) as usize;
        let needed = (height.max(0) as usize) * stride;
        if data.stride.max(0) as usize != stride || offset.saturating_add(needed) > len {
            return Err(SHM_GONE.to_string());
        }
        // The encoders read the rows on threads of their own, which smithay's guard leaves to die
        // of the SIGBUS of a pool shrunk under them.
        let reads = SharedReads::of(ptr, len).ok_or_else(|| SHM_GONE.to_string())?;
        // SAFETY: smithay maps the pool for `len` bytes for the span of this closure and the
        // rows lie within them, and `reads` keeps a page the client's file no longer has
        // readable. The mapping NVENC uploads a registered buffer from lies outside both guards
        // and is read by the device alone (`ClientPins::claim`).
        let rows = &unsafe { std::slice::from_raw_parts(ptr, len) }[offset..offset + needed];
        let encoded = encode(rows, owner);
        if reads.cut() {
            return Err(SHM_GONE.to_string());
        }
        encoded
    })
    .map_err(|_| SHM_GONE.to_string())?
}

/// The seat's keymap as XKB_KEYMAP_FORMAT_TEXT_V1, empty where the seat has no keyboard.
fn seat_keymap_text(state: &mut AppState) -> String {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return String::new();
    };
    keyboard.with_xkb_state(state, |context| match context.xkb().lock() {
        Ok(guard) => {
            // SAFETY: the keymap is only read, while the guard is held, and no reference to it
            // outlives this block.
            let keymap = unsafe { guard.keymap() };
            keymap.get_as_string(smithay::input::keyboard::xkb::KEYMAP_FORMAT_TEXT_V1)
        }
        Err(_) => String::new(),
    })
}

/// Drop a host-capture session whose compositor connection has ended, stopping every
/// capture it fed: their displays leave the alive set, so `is_capturing` turns false and the
/// consumer rebuilds them (the next start reconnects), and no input is written to a dead
/// connection. The same signal X11 gives when its capture thread ends.
fn reap_dead_host(state: &mut AppState) {
    if !state.host.as_ref().is_some_and(|h| !h.alive()) {
        return;
    }
    eprintln!("[HostCapture] host compositor connection lost; captures stop until restarted.");
    let ids: Vec<u32> = state
        .output_nodes
        .iter()
        .filter(|n| n.capture.is_some())
        .map(|n| n.id)
        .collect();
    for id in ids {
        stop_capture_on_display(state, id);
        // stop_capture_on_display cleared this display's outcome; overwrite it with the
        // host-death reason so capture_state reports why the pipeline went down (input is
        // black-holed to a dead connection until a fresh start rebuilds against a new one).
        set_wayland_capture_err(
            id,
            Some("host compositor connection lost; capture stopped".to_string()),
        );
    }
    state
        .pending_screenshots
        .fail_all("Host compositor connection lost");
    state.host = None;
    state.host_clipboard.set(None);
    *crate::wayland::pwcapture::HOST_POINTER.lock().unwrap() = None;
    state.host_mode_refusals.clear();
    state.host_size_late.clear();
    // Nothing will answer the requests still in flight: their geometry readers get
    // what the outputs show now.
    let pending: Vec<_> = state.host_layout_pending.drain().collect();
    for (id, p) in pending {
        answer_geometry_waiters(state, id, p.geometry_waiters);
    }
}

/// Stop the capture bound to `display_id`, leaving the output (and every other display's
/// capture) running.
fn stop_capture_on_display(state: &mut AppState, display_id: u32) {
    let Some(idx) = state.node_idx_for_id(display_id) else {
        return;
    };
    if let Some(mut cap) = state.output_nodes[idx].capture.take() {
        crate::log::debug!("[Wayland] Capture loop stopped (display {display_id}).");
        let (join, encode_join) = teardown_capture(&mut cap);
        drop_zero_copy(&mut cap, &mut state.zero_copy_reaper);
        release_host_inflight(state.host.as_ref(), &mut cap, display_id, true);
        state.deliver_reaper.extend(join);
        state.encode_reaper.extend(encode_join);
    }
    wayland_alive().lock().unwrap().remove(&display_id);
    set_wayland_capture_err(display_id, None);
    set_wayland_active_codec(display_id, None);
    report::wayland_reports()
        .lock()
        .unwrap()
        .remove(&display_id);
    state.host_size_late.remove(&display_id);
    if let Some(p) = state.host_layout_pending.remove(&display_id) {
        answer_geometry_waiters(state, display_id, p.geometry_waiters);
    }
}

/// The geometry `get_realized_geometry` reports for `display_id`: the live capture's size
/// and scale, else the output's current mode, else zeros for an unknown display.
fn realized_geometry(state: &AppState, display_id: u32) -> (i32, i32, f64) {
    state
        .node_idx_for_id(display_id)
        .map(|idx| {
            let node = &state.output_nodes[idx];
            match node.capture.as_ref() {
                Some(c) => (c.settings.width, c.settings.height, c.settings.scale),
                None => node
                    .output
                    .current_mode()
                    .map(|m| {
                        (
                            m.size.w,
                            m.size.h,
                            node.output.current_scale().fractional_scale(),
                        )
                    })
                    .unwrap_or((0, 0, 0.0)),
            }
        })
        .unwrap_or((0, 0, 0.0))
}

/// Answer geometry readers parked behind a host layout request with what `display_id`
/// captures now.
fn answer_geometry_waiters(
    state: &AppState,
    display_id: u32,
    waiters: Vec<std::sync::mpsc::Sender<(i32, i32, f64)>>,
) {
    if waiters.is_empty() {
        return;
    }
    let info = realized_geometry(state, display_id);
    for w in waiters {
        let _ = w.send(info);
    }
}

/// What the mode a host announced means for a capture configured at `want`, once the host
/// has ruled on the layout request: `Some(size)` when the capture must follow a different
/// mode the host runs, `None` when nothing changes — the host runs the requested size, or
/// its mode is unknown and the capture keeps gating on the size it asked for. The verdict
/// itself is not consulted: a host may answer `succeeded` for a mode it did not take
/// (Hyprland acknowledges a custom mode it rejected), so the announced size decides. It has
/// arrived by the time any verdict does, both riding the one host connection in order.
fn host_layout_resolution(want: (i32, i32), current: Option<(i32, i32)>) -> Option<(i32, i32)> {
    current.filter(|&c| c != want)
}

/// Periods without a fresh host frame before the timer treats the host as quiet and, in
/// streaming mode, re-encodes the retained frame to hold the rate. A live host's frames come
/// about a period apart, so a tick landing a hair ahead of one must not publish a duplicate
/// the fresh frame then waits behind.
const HOST_QUIET_PERIODS: f64 = 1.5;

/// How long a quiet host's retained frame goes on being encoded after its last change, after a key
/// frame, or after the bitrate moved. A still screen's cleanup counts still frames, and a host sends
/// none once its screen holds still, so without these the page keeps the picture the motion left, or
/// the one a stream opened with. A cleanup lasts the frames of `REFINE_S` at most, which a quiet host
/// is given one each `HOST_QUIET_PERIODS`, and starts once the screen held still for a moment.
const HOST_REFINE_S: f64 = pipeline::REFINE_S * HOST_QUIET_PERIODS + 2.0;

/// Refused mode requests in a row for one display before the log says plainly what to do: a
/// host that keeps its own mode is asked again on every client resize, and each refusal
/// restarts the capture at the mode the host runs.
const HOST_MODE_REFUSALS_BEFORE_HINT: u32 = 3;

/// Settle the host layout requests answered since the last tick, against the mode each host
/// announced. A host already running the requested size needs nothing: the capture was
/// configured for it and its frames flow. A host running anything else — a request it
/// refused, acknowledged without applying, or never answered by the deadline, and a host
/// with no layout management at all — has the capture re-sized to that mode through the same
/// in-place reconfigure a resize takes, so it never gates on a size the host will not
/// produce, and the mismatch becomes the capture's caveat. Geometry readers parked behind a
/// request answer once it is settled, with the size actually captured.
fn reconcile_host_layouts(state: &mut AppState) {
    revisit_late_host_sizes(state);
    if state.host_layout_pending.is_empty() {
        return;
    }
    let ids: Vec<u32> = state.host_layout_pending.keys().copied().collect();
    for id in ids {
        // An earlier iteration's restart may have reaped the host (and every request).
        let Some(pending) = state.host_layout_pending.get(&id) else {
            continue;
        };
        let mut late = false;
        let host_mode = match state.host.as_ref() {
            Some(host) => match host.layout_outcome(pending.epoch) {
                // Unanswered: the host has not ruled, so its announced mode may still be
                // the one from before the request.
                None => continue,
                Some(_) if host.output_size_pending(id) => {
                    // The portal session feeding this output is still opening, or its stream
                    // has not negotiated a size: wait for that size, as long as a host may take
                    // to rule, rather than settle on the output's own mode, which may be
                    // another monitor's; past that, settle on it and revisit once the size
                    // comes (`revisit_late_host_sizes`).
                    if pending.issued.elapsed() < wayland::host::LAYOUT_DEADLINE {
                        continue;
                    }
                    late = true;
                    host_layout_resolution(pending.want, host.current_output_size(id))
                }
                Some(_) => host_layout_resolution(pending.want, host.current_output_size(id)),
            },
            None => None,
        };
        let Some(pending) = state.host_layout_pending.remove(&id) else {
            continue;
        };
        if late {
            state.host_size_late.insert(id, pending.epoch);
        }
        if host_mode.is_none() {
            state.host_mode_refusals.remove(&id);
        }
        if let Some((rw, rh)) = host_mode {
            let (w, h) = pending.want;
            let restart = state
                .node_idx_for_id(id)
                .and_then(|idx| state.output_nodes[idx].capture.as_ref())
                .map(|cap| (cap.callback.clone(), cap.settings.clone()));
            if let Some((cb, mut settings)) = restart {
                settings.width = rw;
                settings.height = rh;
                // Video codecs even-mask their dimensions, so an odd host mode is followed as
                // closely as the encoder can; asking again would only loop.
                let followed = if settings.codec.is_video() {
                    (rw & !1, rh & !1)
                } else {
                    (rw, rh)
                };
                if followed != (w, h) {
                    eprintln!(
                        "[HostCapture] host runs {rw}x{rh} for display {id} ({w}x{h} not applied); capturing at that size."
                    );
                    let refusals = {
                        let n = state.host_mode_refusals.entry(id).or_insert(0);
                        *n += 1;
                        *n
                    };
                    if refusals == HOST_MODE_REFUSALS_BEFORE_HINT {
                        eprintln!(
                            "[HostCapture] display {id}: the host keeps its own mode; a manual resolution of {rw}x{rh} stops the capture restarting on every resize."
                        );
                    }
                    start_capture_on_display(state, id, cb, settings);
                    let mismatch = if refusals >= HOST_MODE_REFUSALS_BEFORE_HINT {
                        format!(
                            "host runs {rw}x{rh} ({w}x{h} not applied; set a manual resolution of {rw}x{rh})"
                        )
                    } else {
                        format!("host runs {rw}x{rh} ({w}x{h} not applied)")
                    };
                    let own = wayland_capture_err().lock().unwrap().get(&id).cloned();
                    set_wayland_capture_err(
                        id,
                        Some(match own {
                            Some(e) => format!("{mismatch}; {e}"),
                            None => mismatch,
                        }),
                    );
                }
            }
        }
        // Settled either way: the restart, if any, runs at the size the host has, so the
        // readers need not wait for the host to acknowledge it again.
        answer_geometry_waiters(state, id, pending.geometry_waiters);
    }
}

/// Settle again, against its stream's size, a request that settled on the output's own mode
/// because the portal stream feeding it had not negotiated by `LAYOUT_DEADLINE` (a consent
/// dialog still open, a slow backend): it goes back in as an answered request for the
/// capture's current size, unless a newer request for the display is in flight.
fn revisit_late_host_sizes(state: &mut AppState) {
    if state.host_size_late.is_empty() {
        return;
    }
    let Some(host) = state.host.as_ref() else {
        state.host_size_late.clear();
        return;
    };
    let ready: Vec<(u32, u64)> = state
        .host_size_late
        .iter()
        .filter(|(id, _)| !host.output_size_pending(**id))
        .map(|(id, epoch)| (*id, *epoch))
        .collect();
    for (id, epoch) in ready {
        state.host_size_late.remove(&id);
        if state.host_layout_pending.contains_key(&id) {
            continue;
        }
        let Some(want) = state
            .node_idx_for_id(id)
            .and_then(|idx| state.output_nodes[idx].capture.as_ref())
            .map(|cap| (cap.settings.width, cap.settings.height))
        else {
            continue;
        };
        state.host_layout_pending.insert(
            id,
            wayland::frontend::PendingHostLayout {
                epoch,
                issued: Instant::now(),
                want,
                geometry_waiters: Vec::new(),
            },
        );
    }
}

/// Start (or in-place reconfigure) the capture bound to output `display_id`: reprogram the
/// output's mode/scale/refresh, size the render targets, fullscreen the display's windows at
/// the new logical size, resolve the encode path (zero-copy vs readback), and spawn the
/// delivery (and readback-mode encode) threads. The single-display behavior of the former
/// global StartCapture is preserved exactly for display 0.
/// Bring up the readback encode path (pixman readback → pool → encode thread) for a
/// capture whose zero-copy session is absent or just died. Mirrors the start-capture
/// bootstrap: u64::MAX content generations mark every pool slot stale so each one is
/// read back before its first publish, whatever the damage says.
fn bootstrap_readback_pool(
    cap: &mut wayland::frontend::WlCapture,
    display_id: u32,
    use_gpu: bool,
    try_gpu: bool,
    prior: Option<FrameEncoder>,
    predecessor: Option<std::thread::JoinHandle<Option<FrameEncoder>>>,
) {
    let Some(deliver_tx) = cap.deliver_tx.clone() else {
        return;
    };
    let settings = cap.settings.clone();
    let pool = Arc::new(WlFramePool::new(
        WL_POOL_SURFACES,
        (settings.width.max(0) as usize) * (settings.height.max(0) as usize) * 4,
    ));
    cap.pool_last_render = vec![0; WL_POOL_SURFACES];
    cap.render_seq = 0;
    cap.pool_content_gen = vec![u64::MAX; WL_POOL_SURFACES];
    cap.content_gen = 0;
    let c = &cap.encode_controls;
    c.bitrate_kbps
        .store(settings.video_bitrate_kbps, Ordering::Relaxed);
    c.vbv_mult_milli.store(
        (settings.video_vbv_multiplier * 1000.0).round() as i32,
        Ordering::Relaxed,
    );
    c.fps_bits
        .store(settings.target_fps.max(1.0).to_bits(), Ordering::Relaxed);
    c.link_kbps
        .store(settings.video_link_kbps, Ordering::Relaxed);
    let cfg = WlEncodeConfig {
        settings,
        display_id,
        use_gpu,
        try_gpu,
        prior,
        predecessor,
        zero_copy: None,
        host: false,
        recording_sink: cap.recording_sink.as_ref().map(Arc::downgrade),
        deliver_tx,
        controls: cap.encode_controls.clone(),
        stats: cap.encode_stats.clone(),
        report: cap.report.clone(),
    };
    let pool2 = pool.clone();
    cap.encode_join = Some(
        thread::Builder::new()
            .name(format!("wl-encode-{display_id}"))
            .spawn(move || wayland_encode_loop(&pool2, cfg))
            .expect("failed to spawn wl-encode thread"),
    );
    cap.encode_pool = Some(pool);
}

/// `WL_POOL_SURFACES` zero-copy render targets the size of the capture, or `None` where the
/// GPU refuses one.
fn alloc_zero_copy_ring(
    gbm: &RawGbmDevice<std::fs::File>,
    settings: &CaptureSettings,
    display_id: u32,
) -> Option<Vec<(BufferObject<()>, Dmabuf)>> {
    let mut ring = Vec::with_capacity(WL_POOL_SURFACES);
    for _ in 0..WL_POOL_SURFACES {
        match alloc_render_target(
            gbm,
            settings.width.max(0) as u32,
            settings.height.max(0) as u32,
            GbmFormat::Argb8888,
        ) {
            Ok(bo) => {
                let dmabuf = create_dmabuf_from_bo(&bo);
                ring.push((bo, dmabuf));
            }
            Err(e) => {
                eprintln!(
                    "[Wayland] Display {display_id}: zero-copy render target {}x{} not allocated ({e:?}).",
                    settings.width, settings.height
                );
                return None;
            }
        }
    }
    Some(ring)
}

/// Start a zero-copy capture's encode thread on `encoder`, a session the calloop opened on the
/// renderer's EGL display, on `ring`'s render targets.
fn bootstrap_zero_copy_pool(
    cap: &mut wayland::frontend::WlCapture,
    ring: Vec<(BufferObject<()>, Dmabuf)>,
    display_id: u32,
    encoder: FrameEncoder,
    egl_display: *const std::ffi::c_void,
    host: bool,
) {
    let Some(deliver_tx) = cap.deliver_tx.clone() else {
        return;
    };
    let settings = cap.settings.clone();
    let pool = Arc::new(WlFramePool::of(
        ring.iter().map(|(_, dmabuf)| dmabuf.clone()).collect(),
    ));
    cap.gpu_ring = ring;
    cap.pool_last_render = vec![0; WL_POOL_SURFACES];
    cap.render_seq = 0;
    let session = Arc::new(Mutex::new(Some(encoder)));
    cap.zero_copy = Some(session.clone());
    let c = &cap.encode_controls;
    c.bitrate_kbps
        .store(settings.video_bitrate_kbps, Ordering::Relaxed);
    c.vbv_mult_milli.store(
        (settings.video_vbv_multiplier * 1000.0).round() as i32,
        Ordering::Relaxed,
    );
    c.fps_bits
        .store(settings.target_fps.max(1.0).to_bits(), Ordering::Relaxed);
    c.link_kbps
        .store(settings.video_link_kbps, Ordering::Relaxed);
    let cfg = WlEncodeConfig {
        settings,
        display_id,
        use_gpu: true,
        try_gpu: true,
        prior: None,
        predecessor: None,
        zero_copy: Some(ZeroCopySession {
            encoder: session,
            egl_display: egl_display as usize,
        }),
        host,
        recording_sink: cap.recording_sink.as_ref().map(Arc::downgrade),
        deliver_tx,
        controls: cap.encode_controls.clone(),
        stats: cap.encode_stats.clone(),
        report: cap.report.clone(),
    };
    let pool2 = pool.clone();
    cap.encode_join = Some(
        thread::Builder::new()
            .name(format!("wl-encode-{display_id}"))
            .spawn(move || wayland_encode_loop(&pool2, cfg))
            .expect("failed to spawn wl-encode thread"),
    );
    cap.gpu_pool = Some(pool);
}

fn start_capture_on_display(
    state: &mut AppState,
    display_id: u32,
    cb: Option<Arc<dyn crate::sink::FrameSink>>,
    mut settings: CaptureSettings,
) {
    // The cursor worker outlives individual captures, so the starting settings have to
    // reach it here — same point X11 applies the cap — or it keeps the previous capture's.
    let _ = state
        .cursor_tx
        .send(CursorJob::SetSizeCap(settings.cursor_size_cap));

    // Fresh attempt: drop any prior outcome so a stale caveat cannot read as this start's.
    set_wayland_capture_err(display_id, None);

    let Some(node_idx) = state.node_idx_for_id(display_id) else {
        eprintln!("[Wayland] StartCapture: no output with display id {display_id}.");
        set_wayland_capture_err(
            display_id,
            Some(format!("no output with display id {display_id}")),
        );
        return;
    };
    let stream_report = report::StreamReport::new("wayland");
    report::wayland_reports()
        .lock()
        .unwrap()
        .insert(display_id, stream_report.clone());
    let _report = report::enter(&stream_report);
    report::size(settings.width, settings.height);
    let mut node = state.output_nodes.remove(node_idx);
    // Geometry readers parked behind a layout request this start supersedes: they ride
    // on to this start's request, or answer at its end if no host is involved.
    let mut geometry_waiters = state
        .host_layout_pending
        .remove(&display_id)
        .map(|p| p.geometry_waiters)
        .unwrap_or_default();

    if settings.encode_node_index < -1 {
        let picked = if state.auto_gpu_selected {
            render_node_index(&state.render_node_path)
        } else {
            first_render_node_index()
        };
        if let Some(idx) = picked {
            settings.encode_node_index = idx;
        }
    }

    if settings.codec.is_video() {
        settings.width &= !1;
        settings.height &= !1;
    }

    // Tear down this display's previous capture first; its hardware sessions are the
    // reuse candidates below (zero-copy inline, readback via the encode config).
    let mut prior_zero_copy: Option<FrameEncoder> = None;
    let mut prior_encode_join: Option<std::thread::JoinHandle<Option<FrameEncoder>>> = None;
    let mut prior_deliver_join: Option<std::thread::JoinHandle<()>> = None;
    if let Some(mut old) = node.capture.take() {
        (prior_deliver_join, prior_encode_join) = teardown_capture(&mut old);
        // The outgoing thread stops after the frame in flight, which is the most this waits.
        prior_zero_copy = old.zero_copy.take().and_then(|z| z.lock().unwrap().take());
        release_host_inflight(state.host.as_ref(), &mut old, display_id, true);
    }

    // Bind only after the old capture is gone: its sink unlinks the socket path in
    // Drop, which would strip a fresh bind's filesystem name and leave every later
    // recorder connect with ENOENT.
    let recording_sink = crate::recording_sink::RecordingSink::try_bind(
        &settings.recording_socket,
        settings.target_fps,
    );

    // Host-capture mode: connect on first use. The display's mode is requested from
    // the host further down, without waiting for an answer; a host that keeps its own
    // mode (refusal, or no layout management — KWin) has this capture re-sized to it
    // when the verdict arrives (`reconcile_host_layouts`), the same way a failed GBM
    // resize falls back to the live mode.
    let host_capture = !settings.wayland_host_display.is_empty();
    reap_dead_host(state);
    if host_capture && state.host.is_none() {
        // Capture buffers come from the same render node the encoder imports
        // from, resolved via its live fd (the path string is not retained in
        // auto mode); each capture thread opens its own device handle.
        let gbm_path = if state.use_gpu {
            state.gbm_device.as_ref().and_then(|dev| {
                use std::os::fd::{AsFd as _, AsRawFd as _};
                let fd = dev.as_fd().as_raw_fd();
                std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
            })
        } else {
            None
        };
        // The dmabuf formats the encoder's display imports are what a portal stream may
        // offer the compositor for zero-copy frames; a CPU session offers none.
        let dma_formats: Vec<(u32, Vec<u64>)> = match (&state.gles_renderer, state.use_gpu) {
            (Some(renderer), true) => {
                let formats = renderer.egl_context().display().dmabuf_texture_formats();
                [Fourcc::Xrgb8888, Fourcc::Argb8888]
                    .into_iter()
                    .map(|code| {
                        (
                            code as u32,
                            formats
                                .iter()
                                .filter(|f| f.code == code)
                                .map(|f| u64::from(f.modifier))
                                .collect(),
                        )
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        match crate::wayland::host::HostSession::connect(
            &settings.wayland_host_display,
            gbm_path,
            state.host_frame_tx.clone(),
            dma_formats,
            state.cursor_tx.clone(),
        ) {
            Ok(h) => {
                println!(
                    "[HostCapture] capturing host compositor '{}' ({} outputs).",
                    settings.wayland_host_display,
                    h.output_count()
                );
                state.host_clipboard.set(Some(h.clipboard()));
                state.host = Some(h);
                // The host's pointer stands in for the compositor's from here on, None until
                // its first cursor meta.
                *crate::wayland::pwcapture::HOST_POINTER.lock().unwrap() = Some(None);
            }
            Err(e) => {
                eprintln!(
                    "[HostCapture] connect '{}' failed: {e}",
                    settings.wayland_host_display
                );
                set_wayland_capture_err(
                    display_id,
                    Some(format!(
                        "host compositor '{}' connect failed ({e}); capturing locally",
                        settings.wayland_host_display
                    )),
                );
            }
        }
    }
    // A failed connect leaves this display compositing locally, so its frames follow the
    // local renderer again.
    let host_capture = host_capture && state.host.is_some();
    let mut monitor_scale = (host_capture
        && state.host.as_ref().is_some_and(|h| h.scales_monitor()))
    .then(|| {
        let (size, scale) = crate::wayland::mutterclient::fit_scale(
            (settings.width, settings.height),
            settings.scale,
            settings.codec.is_video(),
        );
        if size != (settings.width, settings.height) || f64::from(scale) != settings.scale {
            println!(
                "[HostCapture] display {display_id}: {}x{} at scale {:.3} asked for; Mutter gets {}x{} at {scale:.3}.",
                settings.width, settings.height, settings.scale, size.0, size.1
            );
        }
        (settings.width, settings.height) = size;
        report::size(settings.width, settings.height);
        scale
    });
    if host_capture && let Some(host) = &state.host {
        // The node's layout offset rides along so the host's heads mirror
        // selkies' union layout (input coordinates already assume it).
        host.set_layout(display_id, node.pos.0, node.pos.1);
    }

    // A view captures a rectangle of a screen it does not own, so its size is the
    // rectangle's and the screen keeps the mode its owner gave it. Resizing here would
    // shrink the session to one display's worth of desk, which is the whole point of
    // cutting several out of one screen.
    if node.owner.is_none() {
        // Never panic the compositor thread: an output momentarily without a current
        // mode falls back to the requested geometry so the reconfigure below is a
        // no-op for size/refresh instead of unwrap-panicking.
        let target_refresh = (settings.display_rate() * 1000.0).round() as i32;
        let (current_w, current_h, current_refresh) = match node.output.current_mode() {
            Some(m) => (m.size.w, m.size.h, m.refresh),
            None => (settings.width, settings.height, target_refresh),
        };
        let current_scale = node.output.current_scale().fractional_scale();

        if current_w != settings.width
            || current_h != settings.height
            || (current_scale - settings.scale).abs() > 0.001
            || current_refresh != target_refresh
        {
            // Allocate the GPU backing for the new dimensions BEFORE committing
            // anything: if the driver refuses (VRAM exhaustion, dimensions it will
            // not back), the whole reconfigure is skipped and the previous mode +
            // buffers stay live. A failed resize must degrade to "no resize", never
            // panic the compositor thread.
            let mut new_offscreen = None;
            let mut gbm_resize_failed = false;
            if state.use_gpu
                && let Some(gbm) = state.gbm_device.as_mut()
            {
                match alloc_render_target(
                    gbm,
                    settings.width as u32,
                    settings.height as u32,
                    GbmFormat::Argb8888,
                ) {
                    Ok(bo) => {
                        let dmabuf = create_dmabuf_from_bo(&bo);
                        new_offscreen = Some((bo, dmabuf));
                    }
                    Err(e) => {
                        eprintln!(
                            "[Wayland] GBM buffer resize to {}x{} failed ({:?}); keeping previous output mode.",
                            settings.width, settings.height, e
                        );
                        gbm_resize_failed = true;
                    }
                }
            }
            if gbm_resize_failed {
                // The mode commit below is skipped wholesale, so the rest of this
                // StartCapture (encoder setup, stored settings) must see the
                // dimensions actually live.
                set_wayland_capture_err(
                    display_id,
                    Some(format!(
                        "GPU buffer resize to {}x{} refused; kept {current_w}x{current_h}",
                        settings.width, settings.height
                    )),
                );
                settings.width = current_w;
                settings.height = current_h;
                settings.scale = current_scale;
                if let Some(scale) = monitor_scale.as_mut() {
                    *scale = crate::wayland::mutterclient::fit_scale(
                        (current_w, current_h),
                        current_scale,
                        settings.codec.is_video(),
                    )
                    .1;
                }
                settings.display_fps = f64::from(current_refresh) / 1000.0;
                settings.target_fps = settings.target_fps.min(settings.display_fps);
            } else {
                println!(
                    "[Wayland] Configuring Output {} ({}): {}x{} @ {:.2} FPS (Scale {:.2})",
                    display_id,
                    node.output.name(),
                    settings.width,
                    settings.height,
                    settings.display_rate(),
                    settings.scale
                );
                let new_mode = OutputMode {
                    size: (settings.width, settings.height).into(),
                    refresh: target_refresh,
                };
                node.output.change_current_state(
                    Some(new_mode),
                    Some(Transform::Normal),
                    Some(OutputScale::Fractional(settings.scale)),
                    Some(Point::from(node.pos)),
                );
                node.output.set_preferred(new_mode);
                // Capture clients allocate to our announced size; a stale size means
                // every frame they submit from now on fails buffer validation.
                for cs in state
                    .copy_sessions
                    .iter()
                    .filter(|cs| cs.output.upgrade().as_ref() == Some(&node.output))
                {
                    if let Some(c) = wayland::frontend::output_capture_constraints(
                        &node.output,
                        state.gles_renderer.as_ref(),
                        &state.render_node_path,
                    ) {
                        cs.session.update_constraints(c);
                    }
                }

                let pixel_count =
                    (settings.width.max(0) as usize) * (settings.height.max(0) as usize);
                node.frame_buffer = vec![0u8; pixel_count * 4];
                node.target_seeded = false;

                if let Some(off) = new_offscreen.take() {
                    node.offscreen_buffer = Some(off);
                }
            }
        }

        let out = node.output.clone();
        configure_windows_for_mode(
            state,
            display_id,
            &out,
            settings.width,
            settings.height,
            settings.scale,
        );
    } else if state.use_gpu {
        // A view keeps the rectangle its capture asks for, and its GPU render
        // target has to follow: it was allocated at the view's creation size,
        // and a zero-copy encoder handed a stale-size dmabuf fails every frame
        // (the EGLImage and VAAPI imports both refuse it) while readback
        // delivers the old rectangle's content. Same degrade-to-no-resize
        // semantics as the screen branch above.
        let have = node
            .offscreen_buffer
            .as_ref()
            .map(|(bo, _)| (bo.width() as i32, bo.height() as i32));
        if have != Some((settings.width, settings.height))
            && let Some(gbm) = state.gbm_device.as_mut()
        {
            match alloc_render_target(
                gbm,
                settings.width as u32,
                settings.height as u32,
                GbmFormat::Argb8888,
            ) {
                Ok(bo) => {
                    let dmabuf = create_dmabuf_from_bo(&bo);
                    node.offscreen_buffer = Some((bo, dmabuf));
                    node.damage_tracker = OutputDamageTracker::new(
                        (settings.width, settings.height),
                        settings.scale,
                        Transform::Normal,
                    );
                    node.content_tracker = None;
                    node.view_size = (settings.width, settings.height);
                    node.view_scale = settings.scale;
                    node.frame_buffer = vec![
                        0u8;
                        (settings.width.max(0) as usize)
                            * (settings.height.max(0) as usize)
                            * 4
                    ];
                    node.target_seeded = false;
                    crate::log::debug!(
                        "[Wayland] View {display_id} render target resized to {}x{}.",
                        settings.width,
                        settings.height
                    );
                }
                Err(e) => {
                    eprintln!(
                        "[Wayland] GBM view buffer resize to {}x{} failed ({:?}); keeping previous target.",
                        settings.width, settings.height, e
                    );
                    set_wayland_capture_err(
                        display_id,
                        Some(format!(
                            "GPU view buffer resize to {}x{} refused",
                            settings.width, settings.height
                        )),
                    );
                }
            }
        }
    }

    let use_cpu_explicit = settings.use_cpu || settings.encode_node_index == -1;
    let gpu_intent = settings.codec.is_video() && !use_cpu_explicit;

    let mut different_gpu = false;
    if gpu_intent {
        let encode_node_idx = settings.encode_node_index.max(0);
        if !state.render_node_path.is_empty()
            && !state
                .render_node_path
                .contains(&render_node_name(encode_node_idx))
        {
            different_gpu = true;
        }
    }

    let mut video_encoder: Option<FrameEncoder> = None;
    if gpu_intent && state.use_gpu && !different_gpu {
        let egl_display = state
            .gles_renderer
            .as_ref()
            .map(|r| r.egl_context().display().get_display_handle().handle)
            .unwrap_or(std::ptr::null());
        video_encoder = encoders::select_frame_encoder(
            &mut settings,
            FrameSource::Dmabuf { egl_display },
            prior_zero_copy.take(),
            "Wayland",
        );
        if video_encoder.is_none() {
            set_wayland_capture_err(
                display_id,
                Some(format!(
                    "no zero-copy {} encoder on the render node; using readback encode",
                    settings.codec.display()
                )),
            );
        }
    }
    drop(prior_zero_copy);

    let rendered = if state.use_gpu {
        format!("rendered on {}", state.render_node_path)
    } else {
        "rendered in software (Pixman)".to_string()
    };
    match video_encoder.as_ref() {
        Some(enc) => {
            report::capture("dmabuf", true);
            println!(
                "[Wayland] Zero-copy capture: output {display_id} {}x{} {rendered}, encoded in place on {}.",
                settings.width,
                settings.height,
                enc.backend_name()
            );
        }
        None => {
            let why = if different_gpu {
                "the encode node is another GPU"
            } else if !settings.codec.is_video() {
                "JPEG encodes on the CPU"
            } else if use_cpu_explicit {
                "software encoding selected"
            } else if !state.use_gpu {
                "no GPU renderer"
            } else {
                "no zero-copy encoder on the render node"
            };
            report::capture("readback", false);
            report::zero_copy_available(gpu_intent && state.use_gpu && !different_gpu);
            report::capture_reason(why);
            println!(
                "[Wayland] Readback capture: output {display_id} {}x{} {rendered}, read back for the encode thread ({why}).",
                settings.width, settings.height
            );
        }
    }

    // Point this display's host capture thread at the size the encoder was just
    // configured for and ask the host for that mode. The compositor keeps running (CU,
    // clipboard callbacks, input fallbacks) but its renderer is bypassed. The buffer
    // type follows the consumer settled on above: dmabufs only for a zero-copy encoder,
    // shm frames for every CPU path (use_cpu, JPEG, readback). The host's
    // answer is not waited for here — this thread carries input and every other
    // display — but polled by the render tick, which re-sizes this capture should the
    // host keep a different mode; frames gate until the sizes agree.
    if host_capture && let Some(host) = &state.host {
        let epoch = host.start_capture(
            display_id,
            (settings.width, settings.height),
            video_encoder.as_ref().map(FrameEncoder::dmabuf_reader),
            settings.capture_cursor,
            settings.target_fps,
            monitor_scale,
        );
        state.host_layout_pending.insert(
            display_id,
            wayland::frontend::PendingHostLayout {
                epoch,
                issued: Instant::now(),
                want: (settings.width, settings.height),
                geometry_waiters: std::mem::take(&mut geometry_waiters),
            },
        );
    }

    if recording_sink.is_some() && !settings.codec.is_video() {
        eprintln!(
            "[recording_sink] WARNING: recording_socket is set but the codec is JPEG. The \
             recording socket requires a video stream; set a video codec on the Python \
             CaptureSettings to produce a recordable output."
        );
    }

    // Every display's capture composites its own watermark, uploaded at this output's
    // scale and placed against this output's frame dimensions.
    let watermark_output_scale = node.output.current_scale().fractional_scale();
    node.overlay_state
        .load_watermark(&settings.watermark_path, watermark_output_scale);
    if display_id == 0 {
        state.settings = settings.clone();
        if state.cursor_callback_set
            && let Some(icon) = state.current_cursor_icon.clone()
        {
            state.send_cursor_image(&icon);
        }
    }
    state.render_cursor_on_framebuffer = settings.capture_cursor;

    let mut cap = wayland::frontend::WlCapture {
        settings: settings.clone(),
        callback: cb.clone(),
        zero_copy: None,
        gpu_pool: None,
        gpu_ring: Vec::new(),
        host_still: None,
        host_inflight: Vec::new(),
        scanout_inflight: Vec::new(),
        direct: None,
        target_bind_refusals: 0,
        published: 0,
        host_retained_use: 0,
        recording_sink,
        deliver_tx: None,
        deliver_join: None,
        deliver_discard: None,
        encode_pool: None,
        encode_join: None,
        encode_controls: Arc::new(WlEncodeControls::new(video_encoder.as_ref())),
        encode_stats: Arc::new(WlEncodeStats::new()),
        report: stream_report.clone(),
        pool_last_render: Vec::new(),
        render_seq: 0,
        pool_content_gen: Vec::new(),
        content_gen: 0,
        frame_counter: 0,
        pending_force_idr: false,
        needs_full_render: true,
        client_redraw: false,
        pace: FramePace::windowed(),
        change_pending: false,
        pending_commits: Vec::new(),
        last_change: None,
        merge_hold: None,
        room_hold: None,
        host_merged: None,
        host_refine_until: None,
        callbacks_at: None,
        owed_callbacks: Vec::new(),
        commit_rhythm: Vec::new(),
        source: None,
    };

    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Delivery>(1);
        let discard = Arc::new(AtomicBool::new(false));
        let thread_discard = discard.clone();
        let predecessor = prior_deliver_join;
        let (width, height) = (settings.width, settings.height);
        // With no consumer (internal recorder-owned capture) the delivery thread
        // only drains the channel: the recorder already consumed the frames at the
        // delivery-layer tap, upstream of this per-consumer handoff.
        let join = thread::spawn(move || {
            // The predecessor capture's deliver thread finishes first, off the
            // event loop: encoded stripes reach the consumer in capture order across
            // a reconfigure, and a stale pre-teardown stripe can never land
            // after this capture's first frame.
            if let Some(handle) = predecessor {
                let _ = handle.join();
            }
            match cb {
                Some(cb) => {
                    crate::boost_thread_priority(-10);
                    if !thread_discard.load(Ordering::Relaxed) && !SHUTDOWN.load(Ordering::Relaxed)
                    {
                        // Stamped here, past every tile the predecessor delivered.
                        cb.still(crate::still::opening(width, height));
                    }
                    while let Ok(delivery) = rx.recv() {
                        if thread_discard.load(Ordering::Relaxed)
                            || SHUTDOWN.load(Ordering::Relaxed)
                        {
                            continue;
                        }
                        match delivery {
                            Delivery::Frame(stripes) => {
                                stream_report.tally(&stripes);
                                cb.frames(stripes);
                            }
                            Delivery::ChoppedFrame(stripes, chop) => {
                                stream_report.tally(&stripes);
                                cb.frames_with_chop(stripes, Some(chop));
                            }
                            Delivery::Still(updates) => cb.still(updates),
                        }
                    }
                }
                None => while rx.recv().is_ok() {},
            }
        });
        cap.deliver_tx = Some(tx);
        cap.deliver_discard = Some(discard);
        cap.deliver_join = Some(join);
    }

    // A zero-copy session whose render targets cannot be allocated, or that the renderer has
    // refused to bind, leaves the capture to a readback path that still tries the GPU, as one
    // given up mid-stream does.
    let mut zero_copy_refused = false;
    if let Some(encoder) = video_encoder {
        cap.encode_stats.n_stripes.store(1, Ordering::Relaxed);
        *cap.encode_stats.desc.lock().unwrap() = encoder_desc(&settings, Some(&encoder), true);
        set_wayland_active_codec(display_id, Some(settings.codec));
        log_stream_settings("Wayland", &settings, 1, Some(&encoder));
        let egl_display = state
            .gles_renderer
            .as_ref()
            .map(|r| r.egl_context().display().get_display_handle().handle)
            .unwrap_or(std::ptr::null());
        let ring = if state.zero_copy_targets_refused && !host_capture {
            Err("the renderer cannot bind the zero-copy render targets")
        } else {
            state
                .gbm_device
                .as_ref()
                .and_then(|gbm| alloc_zero_copy_ring(gbm, &settings, display_id))
                .ok_or("the zero-copy render targets could not be allocated")
        };
        match ring {
            Ok(ring) => bootstrap_zero_copy_pool(
                &mut cap,
                ring,
                display_id,
                encoder,
                egl_display,
                host_capture,
            ),
            Err(why) => {
                drop(encoder);
                eprintln!(
                    "[Wayland] Display {display_id}: zero-copy capture not started ({why}); using readback encode."
                );
                zero_copy_refused = true;
                report::capture("readback", false);
                report::capture_reason(why);
                if host_capture && let Some(h) = state.host.as_ref() {
                    h.set_buffer_type(display_id, None);
                }
            }
        }
    }
    if cap.gpu_pool.is_none() {
        bootstrap_readback_pool(
            &mut cap,
            display_id,
            // Host frames land in the pool as BGRA whatever the local renderer is; only
            // a GLES readback of our own compositing produces RGBA.
            state.use_gpu && !host_capture,
            gpu_intent && (zero_copy_refused || !state.use_gpu || different_gpu),
            None,
            prior_encode_join.take(),
        );
    }
    // A zero-copy start has no successor encode thread to inherit the outgoing readback
    // session, so the outgoing thread is reaped instead.
    state.encode_reaper.extend(prior_encode_join);
    // Force the keyframe unconditionally: the damage tracker and offscreen buffer
    // stay warm across stop/start, so a restarted capture on a static screen
    // otherwise produces no damage, no first frame, and no IDR in either path.
    cap.request_idr();

    node.capture = Some(cap);
    // The start reprogrammed this output, and until a client answers at the new size the
    // compositor paints its clear color over whatever the client does not cover — a
    // freshly created output, whose session window is still parked at a placeholder size,
    // is covered by none of it. Those frames are held rather than streamed as a blank
    // screen; the deadline releases an output no client ever draws on.
    node.content_hold_until = Some(Instant::now() + WL_CONTENT_HOLD);
    state.output_nodes.insert(node_idx, node);
    advertise_refresh(state, display_id);
    state.capture_started = true;
    wayland_alive().lock().unwrap().insert(display_id);
    answer_geometry_waiters(state, display_id, geometry_waiters);
}

/// One output's render + capture tick: composite the elements overlapping this output
/// (positions made output-local by subtracting its layout origin), track damage, feed the
/// display's own encode path, and answer a pending screenshot on the primary. Returns true
/// when the tick was skipped because this display's encode pool was still busy (the caller
/// then retries shortly instead of waiting a full frame interval).
/// Stamp the watermark element onto `target` in place — no clear, so the
/// captured content underneath stays — returning the draw's sync point for the
/// encoder to wait on.
fn draw_host_watermark(
    renderer: &mut GlesRenderer,
    overlay: &crate::encoders::overlay::OverlayState,
    target: &mut Dmabuf,
    size: (i32, i32),
) -> Result<SyncPoint, String> {
    let elem = overlay
        .get_watermark_element(renderer)
        .ok_or("watermark element unavailable")?;
    let mut fb = renderer.bind(target).map_err(|e| format!("bind: {e:?}"))?;
    let mut frame = renderer
        .render(&mut fb, (size.0, size.1).into(), Transform::Normal)
        .map_err(|e| format!("render: {e:?}"))?;
    let dst = elem.geometry(1.0.into());
    let local = Rectangle::from_size(dst.size);
    elem.draw(&mut frame, elem.src(), dst, &[local], &[], None)
        .map_err(|e| format!("draw: {e:?}"))?;
    frame.finish().map_err(|e| format!("finish: {e:?}"))
}

/// Re-compose `src` (the retained host frame) into `target`, with the watermark where `overlay`
/// is given: the path a moving watermark needs, since re-drawing over the same retained buffer
/// would leave trails.
fn compose_host_frame(
    renderer: &mut GlesRenderer,
    overlay: Option<&crate::encoders::overlay::OverlayState>,
    cursor: Option<(&wayland::host::CursorSprite, (i32, i32))>,
    src: &Dmabuf,
    target: &mut Dmabuf,
    size: (i32, i32),
) -> Result<SyncPoint, String> {
    let elem = match overlay {
        Some(overlay) => Some(
            overlay
                .get_watermark_element(renderer)
                .ok_or("watermark element unavailable")?,
        ),
        None => None,
    };
    // The host's cursor sprite over everything else, where this display paints it.
    let cursor_elem = match cursor {
        Some((sprite, at)) => {
            let buffer = MemoryRenderBuffer::from_slice(
                &sprite.rgba,
                Fourcc::Abgr8888,
                (sprite.width, sprite.height),
                1,
                Transform::Normal,
                None,
            );
            Some(
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    Point::<f64, Physical>::from((f64::from(at.0), f64::from(at.1))),
                    &buffer,
                    Some(1.0),
                    None,
                    None,
                    Kind::Cursor,
                )
                .map_err(|e| format!("cursor upload: {e:?}"))?,
            )
        }
        None => None,
    };
    let tex = renderer
        .import_dmabuf(src, None)
        .map_err(|e| format!("import: {e:?}"))?;
    let mut fb = renderer.bind(target).map_err(|e| format!("bind: {e:?}"))?;
    let full: Rectangle<i32, Physical> = Rectangle::from_size((size.0, size.1).into());
    let mut frame = renderer
        .render(&mut fb, (size.0, size.1).into(), Transform::Normal)
        .map_err(|e| format!("render: {e:?}"))?;
    frame
        .render_texture_from_to(
            &tex,
            Rectangle::from_size((f64::from(size.0), f64::from(size.1)).into()),
            full,
            &[full],
            // Opaque: the capture format's undefined alpha must not blend, it
            // would leave the target's previous content (and stamped
            // watermarks) underneath.
            &[full],
            Transform::Normal,
            1.0,
            None,
            &[],
        )
        .map_err(|e| format!("texture: {e:?}"))?;
    if let Some(elem) = elem {
        let dst = elem.geometry(1.0.into());
        let local = Rectangle::from_size(dst.size);
        elem.draw(&mut frame, elem.src(), dst, &[local], &[], None)
            .map_err(|e| format!("draw: {e:?}"))?;
    }
    if let Some(elem) = cursor_elem {
        let dst = elem.geometry(1.0.into());
        let local = Rectangle::from_size(dst.size);
        elem.draw(&mut frame, elem.src(), dst, &[local], &[], None)
            .map_err(|e| format!("cursor draw: {e:?}"))?;
    }
    frame.finish().map_err(|e| format!("finish: {e:?}"))
}

fn warn_once_host_cursor(e: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("[HostCapture] painting the host's cursor into the frames failed: {e}");
    }
}

/// Say once that host buffers of a layout the encoder misreads are composed on the GPU before
/// the encode, the path their frames take from then on.
fn note_host_layout_composed(modifier: u64) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        println!(
            "[HostCapture] the encoder's driver misreads the host's buffers (modifier {modifier:#x}); composing them on the GPU for the encode."
        );
    }
}

fn warn_once_host_layout(e: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("[HostCapture] composing a host buffer the encoder misreads failed: {e}");
    }
}

fn warn_once_host_watermark(e: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("[HostCapture] watermark compositing failed: {e}");
    }
}

/// Copy full rows from `src` (tight `width*4` stride) into an Argb8888/Xrgb8888 shm
/// buffer, honoring the destination's own offset and stride.
fn copy_rows_into_shm(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    src: &[u8],
    width: i32,
    height: i32,
) -> Result<(), String> {
    use smithay::wayland::shm::with_buffer_contents_mut;
    let src_stride = (width.max(0) as usize) * 4;
    if src.len() < src_stride * (height.max(0) as usize) {
        return Err("source smaller than advertised".into());
    }
    with_buffer_contents_mut(buffer, |ptr, len, spec| {
        if spec.width < width || spec.height < height {
            return Err("shm buffer smaller than the output".to_string());
        }
        let dst_stride = spec.stride as usize;
        let offset = spec.offset as usize;
        if dst_stride < src_stride || len < offset + dst_stride * (height as usize) {
            return Err("shm stride or length mismatch".to_string());
        }
        // SAFETY: smithay maps the pool writable for `len` bytes for the span of this closure,
        // and nothing else in this process holds it meanwhile.
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        for y in 0..height as usize {
            dst[offset + y * dst_stride..][..src_stride]
                .copy_from_slice(&src[y * src_stride..][..src_stride]);
        }
        Ok(())
    })
    .map_err(|e| format!("{e:?}"))?
}

/// The GPU target the last render composited into: `source`, a zero-copy capture's target
/// still on the calloop, or else the output's own.
fn composited_target(
    node: &wayland::frontend::OutputNode,
    source: Option<&Dmabuf>,
) -> Result<Dmabuf, String> {
    source
        .or(node.offscreen_buffer.as_ref().map(|(_, dmabuf)| dmabuf))
        .cloned()
        .ok_or_else(|| "no composited buffer".to_string())
}

/// Copies `region` of `target` into a buffer to map. Smithay leaves a framebuffer it copied from
/// with no buffer to read, and keeps one framebuffer per dmabuf, so a blit from the same target
/// would copy nothing from then on, without an error.
fn copy_target(
    renderer: &mut GlesRenderer,
    target: &smithay::backend::renderer::gles::GlesTarget<'_>,
    region: Rectangle<i32, smithay::utils::Buffer>,
    format: Fourcc,
) -> Result<
    smithay::backend::renderer::gles::GlesMapping,
    smithay::backend::renderer::gles::GlesError,
> {
    use smithay::backend::renderer::gles::ffi;
    let mapping = renderer.copy_framebuffer(target, region, format);
    if selects_read_buffer(renderer) {
        // SAFETY: the copy left the target's framebuffer bound, and nothing ran in between.
        renderer.with_context(|gl| unsafe { gl.ReadBuffer(ffi::COLOR_ATTACHMENT0) })?;
    }
    mapping
}

/// Complete parked ext-image-copy-capture frames for this output from the frame the
/// render pass just produced. A dmabuf target is filled by one GPU blit from the
/// composited buffer (`composited_target`); an shm target by one readback (GLES) or one
/// row copy (pixman). With no damage, a session that has already received content keeps
/// its frame parked, so a static screen costs capture clients nothing.
fn service_copy_frames(
    state: &mut AppState,
    node: &mut wayland::frontend::OutputNode,
    source: Option<&Dmabuf>,
    width: i32,
    height: i32,
    damage_rects: &[Rectangle<i32, Physical>],
) {
    use smithay::backend::renderer::{Blit, BufferType, ExportMem, TextureFilter, buffer_type};
    use smithay::utils::Buffer as BufferCoords;

    if state.copy_sessions.is_empty() {
        return;
    }
    let time = state.clock.now();
    for i in 0..state.copy_sessions.len() {
        {
            let cs = &state.copy_sessions[i];
            if cs.output.upgrade().as_ref() != Some(&node.output)
                || cs.pending.is_none()
                || (damage_rects.is_empty() && cs.delivered_once)
            {
                continue;
            }
        }
        let first = !state.copy_sessions[i].delivered_once;
        let frame = state.copy_sessions[i].pending.take().unwrap();
        let buffer = frame.buffer();
        let full = Rectangle::<i32, Physical>::new((0, 0).into(), (width, height).into());
        let result: Result<(), String> = match buffer_type(&buffer) {
            Some(BufferType::Dma) => (|| {
                let renderer = state.gles_renderer.as_mut().ok_or("no GLES renderer")?;
                let mut client = smithay::wayland::dmabuf::get_dmabuf(&buffer)
                    .map_err(|e| e.to_string())?
                    .clone();
                let mut composited = composited_target(node, source)?;
                let src = renderer
                    .bind(&mut composited)
                    .map_err(|e| format!("{e:?}"))?;
                let mut dst = renderer.bind(&mut client).map_err(|e| format!("{e:?}"))?;
                // ready() promises readable contents, and implicit dmabuf sync cannot
                // be relied on cross-process on every driver: wait out the blit fence
                // (microseconds) before declaring the frame done.
                let sync = renderer
                    .blit(&src, &mut dst, full, full, TextureFilter::Linear)
                    .map_err(|e| format!("{e:?}"))?;
                if !wait_render_fence(&sync, node.id) {
                    return Err("blit fence not signaled".to_string());
                }
                Ok(())
            })(),
            Some(BufferType::Shm) => (|| {
                if let Some(renderer) = state.gles_renderer.as_mut() {
                    let mut composited = composited_target(node, source)?;
                    let fb = renderer
                        .bind(&mut composited)
                        .map_err(|e| format!("{e:?}"))?;
                    let full = Rectangle::new((0, 0).into(), (width, height).into());
                    let mapping = copy_target(renderer, &fb, full, Fourcc::Argb8888)
                        .map_err(|e| format!("{e:?}"))?;
                    let data = renderer
                        .map_texture(&mapping)
                        .map_err(|e| format!("{e:?}"))?;
                    copy_rows_into_shm(&buffer, data, width, height)
                } else {
                    copy_rows_into_shm(&buffer, &node.frame_buffer, width, height)
                }
            })(),
            _ => Err("unsupported buffer type".into()),
        };
        match result {
            Ok(()) => {
                let damage: Option<Vec<Rectangle<i32, BufferCoords>>> = if first {
                    None
                } else {
                    Some(
                        damage_rects
                            .iter()
                            .map(|r| {
                                Rectangle::new(
                                    (r.loc.x, r.loc.y).into(),
                                    (r.size.w, r.size.h).into(),
                                )
                            })
                            .collect(),
                    )
                };
                frame.success(Transform::Normal, damage, time);
                state.copy_sessions[i].delivered_once = true;
            }
            Err(e) => {
                eprintln!("[Wayland] copy-capture frame failed: {e}");
                frame.fail(CaptureFailureReason::Unknown);
            }
        }
    }
}

/// Answer the frame callbacks of a surface-backed cursor. Xwayland and libwayland-cursor
/// clients wait for the cursor surface's frame callback before attaching their next
/// sprite, so a cursor surface that never gets one stops updating after its first sprite.
fn send_cursor_frame(state: &AppState, output: &Output, time: impl Into<Duration>) {
    if let Some(CursorImageStatus::Surface(surface)) = &state.current_cursor_icon {
        send_frames_surface_tree(surface, output, time, Some(Duration::ZERO), |_, _| {
            Some(output.clone())
        });
    }
}

/// Hotspot of a surface-backed cursor, in the surface's logical coordinates (zero when the
/// client set none). The sprite is placed at pointer - hotspot, like named and X11 cursors.
fn cursor_surface_hotspot(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Point<i32, smithay::utils::Logical> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<std::sync::Mutex<smithay::input::pointer::CursorImageAttributes>>()
            .and_then(|attrs| attrs.lock().ok().map(|guard| guard.hotspot))
            .unwrap_or_default()
    })
}

/// Longest a render tick waits for the GPU to finish a frame before giving that frame up.
pub(crate) const RENDER_FENCE_TIMEOUT: Duration = Duration::from_millis(500);

/// Reads `target` back as RGBA into `dst`. The read runs in a frame of the target: binding a
/// dmabuf leaves the framebuffer smithay keeps for it to be made current by a frame, so a bare
/// read on a tick that drew nothing would read whichever framebuffer was current.
fn read_back_rgba(
    renderer: &mut GlesRenderer,
    target: &mut smithay::backend::renderer::gles::GlesTarget<'_>,
    width: i32,
    height: i32,
    dst: &mut [u8],
) {
    if let Err(e) = read_back_rgba_result(renderer, target, width, height, dst, false) {
        eprintln!("[Wayland] Readback failed: {e}");
    }
}

/// `glBufferStorageEXT`, which GLES has only through `GL_EXT_buffer_storage`.
type BufferStorageFn = unsafe extern "system" fn(u32, isize, *const std::ffi::c_void, u32);

const GL_MAP_READ_BIT: u32 = 0x0001;
const GL_MAP_PERSISTENT_BIT_EXT: u32 = 0x0040;
const GL_MAP_COHERENT_BIT_EXT: u32 = 0x0080;
const GL_CLIENT_STORAGE_BIT_EXT: u32 = 0x0200;
/// Pixel-pack buffers kept at once, as many screenshots as the process admits.
const READBACK_SLOTS_MAX: usize = computer_use::MAX_SCREENSHOT_REQUESTS;
/// How long an unused pixel-pack buffer is kept for the next screenshot.
const READBACK_SLOT_IDLE: Duration = Duration::from_secs(10);

/// The persistently mapped pixel-pack buffers GLES screenshots, and the refreshes of a zero-copy
/// session's still screen in a set of their own, are read back into, so the compositor only issues
/// the transfer and the caller copies the pixels out once the GPU has written them. Without
/// `GL_EXT_buffer_storage`, or with `PIXELFLUX_SCREENSHOT_SYNC` set, the compositor reads a
/// screenshot back synchronously into the caller's buffer instead, and leaves a still screen to the
/// video. Declared ahead of the renderer in [`AppState`](wayland::frontend::AppState), so its drop
/// forgets every mapping, waiting out a copy under way, before the GL context goes away.
#[derive(Default)]
pub(crate) struct ScreenshotReadbacks {
    slots: Vec<(Arc<computer_use::ReadbackSlot>, Instant)>,
    /// The entry point, once looked up: `None` before the first GLES screenshot.
    storage: Option<Option<BufferStorageFn>>,
    /// The bytes a buffer has at least, so reads of differing small sizes share one.
    least: usize,
}

impl ScreenshotReadbacks {
    /// Whether the renderer was found to have no such buffers.
    fn unavailable(&self) -> bool {
        matches!(self.storage, Some(None))
    }

    /// The set still screens are read back into.
    fn of_stills() -> Self {
        Self {
            slots: Vec::new(),
            storage: None,
            least: still::BAND_BYTES,
        }
    }

    fn lookup(gl: &smithay::backend::renderer::gles::ffi::Gles2) -> Option<BufferStorageFn> {
        if std::env::var_os("PIXELFLUX_SCREENSHOT_SYNC").is_some_and(|v| !v.is_empty() && v != "0")
        {
            return None;
        }
        // SAFETY: GL_EXTENSIONS is a NUL-terminated string the context owns.
        let extensions = unsafe {
            let names = gl.GetString(smithay::backend::renderer::gles::ffi::EXTENSIONS);
            if names.is_null() {
                return None;
            }
            std::ffi::CStr::from_ptr(names as *const std::ffi::c_char)
                .to_string_lossy()
                .into_owned()
        };
        if !extensions
            .split(' ')
            .any(|name| name == "GL_EXT_buffer_storage")
        {
            return None;
        }
        // SAFETY: a non-null address of the extension's entry point has its signature.
        unsafe {
            // A GL context is current, so its EGL display, made by `egl_display`, has
            // libEGL open.
            #[allow(clippy::disallowed_methods)]
            let address = smithay::backend::egl::get_proc_address("glBufferStorageEXT");
            (!address.is_null())
                .then(|| std::mem::transmute::<*const std::ffi::c_void, BufferStorageFn>(address))
        }
    }

    /// A free slot of `len` bytes, made when none is; `None` sends the screenshot down the
    /// synchronous readback.
    fn acquire(
        &mut self,
        gl: &smithay::backend::renderer::gles::ffi::Gles2,
        len: usize,
        now: Instant,
    ) -> Option<Arc<computer_use::ReadbackSlot>> {
        let storage = (*self.storage.get_or_insert_with(|| Self::lookup(gl)))?;
        let len = len.max(self.least);
        if let Some((slot, used)) = self
            .slots
            .iter_mut()
            .find(|(slot, _)| !slot.in_use() && slot.size == len)
        {
            *used = now;
            return Some(Arc::clone(slot));
        }
        if self.slots.len() >= READBACK_SLOTS_MAX {
            let free = self.slots.iter().position(|(slot, _)| !slot.in_use())?;
            Self::delete(gl, &self.slots.swap_remove(free).0);
        }
        let slot = Arc::new(Self::create(gl, storage, len)?);
        self.slots.push((Arc::clone(&slot), now));
        Some(slot)
    }

    fn create(
        gl: &smithay::backend::renderer::gles::ffi::Gles2,
        storage: BufferStorageFn,
        len: usize,
    ) -> Option<computer_use::ReadbackSlot> {
        use smithay::backend::renderer::gles::ffi;
        let size = isize::try_from(len).ok()?;
        let access = GL_MAP_READ_BIT | GL_MAP_PERSISTENT_BIT_EXT | GL_MAP_COHERENT_BIT_EXT;
        // SAFETY: plain GL calls on the current context; the mapping is checked before use.
        unsafe {
            let mut id = 0;
            gl.GenBuffers(1, &mut id);
            gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, id);
            storage(
                ffi::PIXEL_PACK_BUFFER,
                size,
                std::ptr::null(),
                access | GL_CLIENT_STORAGE_BIT_EXT,
            );
            let ptr = gl.MapBufferRange(ffi::PIXEL_PACK_BUFFER, 0, size, access);
            gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, 0);
            if ptr.is_null() || gl.GetError() != ffi::NO_ERROR {
                gl.DeleteBuffers(1, &id);
                return None;
            }
            Some(computer_use::ReadbackSlot::new(id, ptr as *const u8, len))
        }
    }

    fn delete(
        gl: &smithay::backend::renderer::gles::ffi::Gles2,
        slot: &computer_use::ReadbackSlot,
    ) {
        use smithay::backend::renderer::gles::ffi;
        slot.unmap();
        // SAFETY: the slot is free and forgotten, so nothing reads the mapping any more.
        unsafe {
            gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, slot.id);
            gl.UnmapBuffer(ffi::PIXEL_PACK_BUFFER);
            gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, 0);
            gl.DeleteBuffers(1, &slot.id);
        }
    }

    /// Whether a free slot has gone unused long enough to be deleted.
    fn has_idle(&self, now: Instant) -> bool {
        self.slots
            .iter()
            .any(|(slot, used)| !slot.in_use() && now.duration_since(*used) >= READBACK_SLOT_IDLE)
    }

    fn reap_idle(&mut self, gl: &smithay::backend::renderer::gles::ffi::Gles2, now: Instant) {
        self.slots.retain(|(slot, used)| {
            let idle = !slot.in_use() && now.duration_since(*used) >= READBACK_SLOT_IDLE;
            if idle {
                Self::delete(gl, slot);
            }
            !idle
        });
    }
}

impl Drop for ScreenshotReadbacks {
    fn drop(&mut self) {
        for (slot, _) in &self.slots {
            slot.unmap();
        }
    }
}

/// Whether a readback names the buffer it reads, which OpenGL ES can from 3.0 on, the version
/// smithay has its blit from. Its `copy_framebuffer`, which a `wlr-screencopy` into shared memory
/// runs, leaves the target with no read buffer, and `glReadPixels` refuses a target without one,
/// so each direct readback selects the color attachment again. An older context has neither the
/// call nor a way to lose the buffer.
fn selects_read_buffer(renderer: &GlesRenderer) -> bool {
    renderer
        .capabilities()
        .contains(&smithay::backend::renderer::gles::Capability::Blit)
}

/// Start reading `rect` of the bound target of `width` x `height` back into a pixel-pack buffer
/// and return the readback the caller waits for, or `None` where the buffers are unavailable.
fn read_back_rgba_async(
    renderer: &mut GlesRenderer,
    readbacks: &mut ScreenshotReadbacks,
    target: &mut smithay::backend::renderer::gles::GlesTarget<'_>,
    width: i32,
    height: i32,
    rect: Rectangle<i32, Physical>,
) -> Option<Result<computer_use::GpuReadback, String>> {
    use smithay::backend::renderer::gles::ffi;
    let len = screenshot_len(rect.size.w, rect.size.h)?;
    let now = Instant::now();
    let slot = renderer
        .with_context(|gl| readbacks.acquire(gl, len, now))
        .ok()??;
    let select = selects_read_buffer(renderer);
    Some((|| {
        let mut frame = renderer
            .render(target, (width, height).into(), Transform::Normal)
            .map_err(|e| format!("Screenshot readback failed: {e:?}"))?;
        let error = frame
            .with_context(|gl| unsafe {
                if select {
                    gl.ReadBuffer(ffi::COLOR_ATTACHMENT0);
                }
                gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, slot.id);
                gl.ReadPixels(
                    rect.loc.x,
                    rect.loc.y,
                    rect.size.w,
                    rect.size.h,
                    ffi::RGBA,
                    ffi::UNSIGNED_BYTE,
                    std::ptr::null_mut(),
                );
                gl.BindBuffer(ffi::PIXEL_PACK_BUFFER, 0);
                gl.GetError()
            })
            .map_err(|e| format!("Screenshot readback failed: {e:?}"))?;
        if error != ffi::NO_ERROR {
            return Err(format!("Screenshot readback GL error: 0x{error:x}"));
        }
        // The frame's fence follows the transfer, so the caller waits for exactly that.
        let sync = frame
            .finish()
            .map_err(|e| format!("Screenshot readback failed: {e:?}"))?;
        Ok(computer_use::GpuReadback { slot, sync, len })
    })())
}

/// Read the next band of a still screen's refresh back from the bound target, a frame that
/// changed nothing since the encode thread asked for it, and keep the refresh for the next tick
/// while bands are left. Where every buffer is still taken, the band waits for the next tick;
/// where there can be none, the screen is left to the video.
fn read_still(
    renderer: &mut GlesRenderer,
    readbacks: &mut ScreenshotReadbacks,
    target: &mut smithay::backend::renderer::gles::GlesTarget<'_>,
    cap: &wayland::frontend::WlCapture,
    mut read: still::StillRead,
) {
    let period = capture_period(cap);
    let Some(band) = read.next_band(period) else {
        return;
    };
    let (width, height) = (cap.settings.width, cap.settings.height);
    match read_back_rgba_async(renderer, readbacks, target, width, height, band) {
        Some(Ok(pixels)) => read.push(band, pixels),
        Some(Err(e)) => {
            crate::log::debug!("[Still] {e}.");
            return;
        }
        None if readbacks.unavailable() => return read.leave(),
        None => {}
    }
    if read.next_band(period).is_some() {
        cap.encode_controls
            .still_read
            .lock()
            .unwrap()
            .get_or_insert(read);
    }
}

/// Screenshot reads also check GL errors before any pixels can be handed to the caller.
fn read_back_rgba_result(
    renderer: &mut GlesRenderer,
    target: &mut smithay::backend::renderer::gles::GlesTarget<'_>,
    width: i32,
    height: i32,
    dst: &mut [u8],
    check_error: bool,
) -> Result<(), String> {
    if check_error
        && (width <= 0 || height <= 0 || dst.len() < width as usize * height as usize * 4)
    {
        return Err("Screenshot readback buffer is too small".to_string());
    }
    let select = selects_read_buffer(renderer);
    let error = renderer
        .render(target, (width, height).into(), Transform::Normal)
        .and_then(|mut frame| {
            frame.with_context(|gl| unsafe {
                use smithay::backend::renderer::gles::ffi;
                if select {
                    gl.ReadBuffer(ffi::COLOR_ATTACHMENT0);
                }
                gl.ReadPixels(
                    0,
                    0,
                    width,
                    height,
                    ffi::RGBA,
                    ffi::UNSIGNED_BYTE,
                    dst.as_mut_ptr() as *mut std::ffi::c_void,
                );
                if check_error { gl.GetError() } else { 0 }
            })
        })
        .map_err(|e| format!("Screenshot readback failed: {e:?}"))?;
    if error != 0 {
        return Err(format!("Screenshot readback GL error: 0x{error:x}"));
    }
    Ok(())
}

/// Where a screenshot's pixels are once its output has rendered.
enum ShotPixels {
    /// The render's own CPU pixels: the pool slot while one is held, else the frame buffer.
    Rendered,
    /// Already in the buffer the caller receives.
    Owned(computer_use::ScreenshotBuffer),
    /// On their way from the GPU, for the caller to wait for and copy out.
    Gpu(computer_use::GpuReadback),
}

/// The byte length of one `width` x `height` RGBA frame, `None` for an empty or overflowing one.
fn screenshot_len(width: i32, height: i32) -> Option<usize> {
    usize::try_from(width)
        .ok()
        .zip(usize::try_from(height).ok())
        .filter(|(w, h)| *w > 0 && *h > 0)
        .and_then(|(w, h)| w.checked_mul(h))
        .and_then(|n| n.checked_mul(4))
}

/// Copy exactly one complete frame into a caller's buffer, excluding any scratch-buffer
/// capacity from an older size.
fn screenshot_pixels(
    pixels: &[u8],
    width: i32,
    height: i32,
) -> Result<computer_use::ScreenshotBuffer, String> {
    let expected = screenshot_len(width, height)
        .ok_or_else(|| "Screenshot dimensions are invalid".to_string())?;
    let pixels = pixels
        .get(..expected)
        .ok_or_else(|| "Screenshot readback produced incomplete pixels".to_string())?;
    Ok(computer_use::ScreenshotBuffer::copy_of(pixels))
}

/// Reject truncated host mappings instead of retaining pixels from an earlier frame.
fn validate_host_screenshot(
    frame: &wayland::host::HostCpuFrame,
    width: i32,
    height: i32,
) -> Result<computer_use::ScreenshotPixelFormat, String> {
    if width <= 0 || height <= 0 {
        return Err("Screenshot host dimensions are invalid".to_string());
    }
    let src_bpp = match frame.format {
        f if f == wl_shm::Format::Bgr888 as u32 || f == wl_shm::Format::Rgb888 as u32 => 3,
        f if f == wl_shm::Format::Xrgb8888 as u32
            || f == wl_shm::Format::Argb8888 as u32
            || f == wl_shm::Format::Xbgr8888 as u32
            || f == wl_shm::Format::Abgr8888 as u32 =>
        {
            4
        }
        _ => return Err("Screenshot host pixel format is unsupported".to_string()),
    };
    let row = (width as usize)
        .checked_mul(src_bpp)
        .ok_or_else(|| "Screenshot host dimensions overflow".to_string())?;
    let required = (height as usize - 1)
        .checked_mul(frame.stride)
        .and_then(|n| n.checked_add(row))
        .and_then(|n| n.checked_add(frame.offset));
    if frame.stride < row || required.is_none_or(|n| n > (*frame.map).as_ref().len()) {
        return Err("Screenshot host frame is incomplete".to_string());
    }
    Ok(
        if frame.format == wl_shm::Format::Xrgb8888 as u32
            || frame.format == wl_shm::Format::Xbgr8888 as u32
        {
            computer_use::ScreenshotPixelFormat::Bgrx
        } else {
            computer_use::ScreenshotPixelFormat::Bgra
        },
    )
}

#[cfg(test)]
mod screenshot_frame_tests {
    use super::{screenshot_pixels, validate_host_screenshot};
    use crate::computer_use::ScreenshotPixelFormat;
    use crate::wayland::host::HostCpuFrame;
    use smithay::reexports::wayland_server::protocol::wl_shm;
    use std::sync::Arc;

    #[test]
    fn screenshot_readbacks_forget_their_mappings_before_the_context_goes() {
        let mapping = [0u8; 8];
        // SAFETY: `mapping` outlives the copies below.
        let slot = Arc::new(unsafe {
            crate::computer_use::ReadbackSlot::new(3, mapping.as_ptr(), mapping.len())
        });
        let held = Arc::clone(&slot);
        let then = std::time::Instant::now();
        let mut readbacks = super::ScreenshotReadbacks::default();
        readbacks.slots.push((slot, then));
        // A slot a screenshot holds is never idle; a free one is, once unused long enough.
        assert!(!readbacks.has_idle(then + super::READBACK_SLOT_IDLE));
        drop(readbacks);
        assert_eq!(
            held.copy_out(8).err().as_deref(),
            Some("Screenshot compositor stopped"),
            "a screenshot still holding a slot cannot read a mapping its context let go"
        );
        let mut idle = super::ScreenshotReadbacks::default();
        // SAFETY: as above.
        let free = Arc::new(unsafe {
            crate::computer_use::ReadbackSlot::new(4, mapping.as_ptr(), mapping.len())
        });
        idle.slots.push((free, then));
        assert!(!idle.has_idle(then));
        assert!(idle.has_idle(then + super::READBACK_SLOT_IDLE));
    }

    #[test]
    fn screenshot_owns_only_the_current_frame_pixels() {
        let mut source = vec![1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99];
        let pixels = screenshot_pixels(&source, 2, 1).unwrap();
        source.fill(0);
        assert_eq!(&*pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn screenshot_rejects_invalid_dimensions_and_short_pixels() {
        for (width, height) in [(0, 1), (1, 0), (-1, 2), (2, -1), (2, 2)] {
            assert!(screenshot_pixels(&[0; 12], width, height).is_err());
        }
    }

    fn host_frame(
        bytes: usize,
        stride: usize,
        offset: usize,
        format: wl_shm::Format,
    ) -> HostCpuFrame {
        HostCpuFrame {
            map: Arc::new(vec![0u8; bytes]),
            offset,
            stride,
            format: format as u32,
        }
    }

    #[test]
    fn screenshot_validates_host_rows_offset_and_truncation() {
        for (format, row) in [(wl_shm::Format::Argb8888, 8), (wl_shm::Format::Bgr888, 6)] {
            let stride = row + 4;
            let required = 3 + stride + row;
            assert!(
                validate_host_screenshot(&host_frame(required, stride, 3, format), 2, 2).is_ok()
            );
            assert!(
                validate_host_screenshot(&host_frame(required - 1, stride, 3, format), 2, 2)
                    .is_err()
            );
            assert!(
                validate_host_screenshot(&host_frame(required, row - 1, 3, format), 2, 2).is_err()
            );
        }
    }

    #[test]
    fn screenshot_retains_host_alpha_semantics_after_bgra_conversion() {
        for (source, expected) in [
            (wl_shm::Format::Xrgb8888, ScreenshotPixelFormat::Bgrx),
            (wl_shm::Format::Xbgr8888, ScreenshotPixelFormat::Bgrx),
            (wl_shm::Format::Argb8888, ScreenshotPixelFormat::Bgra),
            (wl_shm::Format::Abgr8888, ScreenshotPixelFormat::Bgra),
            (wl_shm::Format::Rgb888, ScreenshotPixelFormat::Bgra),
            (wl_shm::Format::Bgr888, ScreenshotPixelFormat::Bgra),
        ] {
            assert_eq!(
                validate_host_screenshot(&host_frame(16, 8, 0, source), 2, 2).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn screenshot_rejects_unsupported_host_formats_and_dimensions() {
        let mut frame = host_frame(16, 8, 0, wl_shm::Format::Argb8888);
        assert!(validate_host_screenshot(&frame, 0, 2).is_err());
        assert!(validate_host_screenshot(&frame, 2, 0).is_err());
        frame.offset = usize::MAX;
        assert!(validate_host_screenshot(&frame, 2, 2).is_err());
        frame.offset = 0;
        frame.format = u32::MAX;
        assert!(validate_host_screenshot(&frame, 2, 2).is_err());
    }
}

/// Wait, bounded, for a render's fence to signal before the tick reuses or releases the
/// buffers it sampled.
///
/// A client buffer a render read can be released and destroyed by the client's next commit
/// (a nested session swaps its swapchain across a mode change); without implicit dmabuf
/// fencing the driver then frees it under an unfinished read and faults the channel, after
/// which no fence of the context signals. The bound turns that into a logged, dropped frame
/// rather than a compositor thread parked forever. The wait is one `eglClientWaitSync` to the
/// deadline, flushing whatever commands still queue ahead of the fence; a fence-less sync
/// point is reached at once.
fn wait_render_fence(sync: &SyncPoint, display_id: u32) -> bool {
    let reached = match sync.get::<EGLFence>() {
        Some(fence) => fence
            .client_wait(Some(RENDER_FENCE_TIMEOUT), true)
            .unwrap_or(false),
        None => sync.wait().is_ok(),
    };
    if !reached {
        eprintln!(
            "[Wayland] Display {display_id}: render fence not signaled within {:?}; frame dropped.",
            RENDER_FENCE_TIMEOUT
        );
    }
    reached
}

/// Render every output that is due for `trigger`, and say whether a readback pool was still
/// busy. The nodes are taken out of the state so each per-output render can borrow the shared
/// renderer/space alongside its own damage tracker and buffers.
fn render_pass(state: &mut AppState, trigger: TickTrigger) -> bool {
    let drivers: Vec<bool> = state
        .output_nodes
        .iter()
        .map(|n| drives_screen(&state.output_nodes, n))
        .collect();
    let mut nodes = std::mem::take(&mut state.output_nodes);
    let mut any_pool_busy = false;
    for (node, drives) in nodes.iter_mut().zip(drivers) {
        if render_node_tick(state, node, trigger, drives) {
            any_pool_busy = true;
        }
    }
    state.output_nodes = nodes;
    any_pool_busy
}

/// Whether the change `cap` waits on is held for the next one (`WlCapture::holds_change`). A
/// host's frame held so is taken at once as the display's content without a frame: the host
/// copies into two buffers, one of them the content on screen, and a frame left waiting in the
/// queue would leave it nowhere to copy the next frame the hold waits for. The next frame
/// rendered publishes it (`WlCapture::host_merged`).
fn merge_held_host_frame(
    host: Option<&wayland::host::HostSession>,
    id: u32,
    cap: &mut wayland::frontend::WlCapture,
    now: Instant,
) -> bool {
    let period = capture_period(cap);
    let holding = cap.merge_hold.is_some();
    if !cap.holds_change(period, now) {
        return false;
    }
    if !holding
        && let Some(host) = host
        && host.has_output_for(id)
        && let Some(frame) = host.try_take_frame(id)
    {
        // A frame of another size is retained unpublished, as the render path keeps it.
        if (frame.width, frame.height) == (cap.settings.width, cap.settings.height) {
            let merged = cap
                .host_merged
                .get_or_insert_with(|| (Vec::new(), frame.stamp_ns));
            merged.0.extend(frame.damage.iter().copied());
            merged.1 = frame.stamp_ns;
        }
        retain_host_frame(host, Some(cap), id, frame);
    }
    true
}

/// Render each capture a change waits on (`WlCapture::change_pending`: a client's commit,
/// input, a host frame) once its period is open: a change takes its period's frame as it
/// lands, the X11 captures' schedule, rather than waiting for the frame timer. A capture whose
/// period a frame already took keeps waiting, and the timer wakes as the next one opens; one
/// the pacing holds for a source's next frame waits for the next change
/// (`WlCapture::holds_change`). While a client draws at the cadence, its commit renders as it
/// lands and every other change waits for its next frame instead (`WlCapture::follows_source`).
fn serve_changes(state: &mut AppState) {
    let now = Instant::now();
    let host = state.host.as_ref();
    let open: Vec<u32> = state
        .output_nodes
        .iter_mut()
        .filter_map(|n| {
            let cap = n.capture.as_mut()?;
            let period = capture_period(cap);
            if !cap.change_pending || cap.stream_hold(now).is_some() {
                return None;
            }
            if let Some(go) = cap.follows_source(TickTrigger::Damage, period, now) {
                return go.then_some(n.id);
            }
            if !cap.pace.due(TickTrigger::Damage, period, now) {
                return None;
            }
            if !merge_held_host_frame(host, n.id, cap, now) {
                return Some(n.id);
            }
            None
        })
        .collect();
    if open.is_empty() {
        return;
    }
    state.space.refresh();
    for id in open {
        render_display(state, id, TickTrigger::Damage);
    }
}

/// Answer the frame callbacks of each captured display's clients once a window, on its boundary:
/// the vblank a display gives them. A change renders as it lands (`serve_changes`), and a
/// client drawing on frame callbacks takes its clock from them, which the boundaries keep even.
/// The frame timer wakes at every boundary while a display captures, and calls this each time.
fn answer_frame_callbacks(state: &mut AppState) {
    use smithay::reexports::wayland_server::Resource;
    let now = Instant::now();
    let time = state.clock.now();
    for i in 0..state.output_nodes.len() {
        let node = &state.output_nodes[i];
        let Some(cap) = node.capture.as_ref() else {
            continue;
        };
        if state
            .host
            .as_ref()
            .is_some_and(|h| h.has_output_for(node.id))
        {
            continue;
        }
        let Some(opened) = cap.pace.window_opened(capture_period(cap), now) else {
            continue;
        };
        if cap.callbacks_at.is_some_and(|at| at >= opened) {
            continue;
        }
        // A client whose last commit is not rendered yet is answered once it is: asked to draw
        // again meanwhile, it would draw frames a busy capture never shows. The others keep
        // the boundary as their vblank, and so does every client of a stream thinner than its
        // display, which is not to slow the applications to the stream's rate.
        let output = node.output.clone();
        let mut owed = Vec::new();
        let owes = !cap.settings.thins_stream();
        if drives_screen(&state.output_nodes, node) {
            for window in state.space.elements_for_output(&output) {
                if let Some(surface) = window.wl_surface()
                    && owes
                    && cap.pending_commits.contains(&surface.id())
                {
                    owed.push(surface.id());
                    continue;
                }
                window.send_frame(&output, time, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                });
            }
            for layer in layer_map_for_output(&output).layers() {
                if owes && cap.pending_commits.contains(&layer.wl_surface().id()) {
                    owed.push(layer.wl_surface().id());
                    continue;
                }
                layer.send_frame(&output, time, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                });
            }
        }
        if let Some(cap) = state.output_nodes[i].capture.as_mut() {
            cap.callbacks_at = Some(opened);
            cap.owed_callbacks = owed;
        }
    }
}

/// One display's render tick, for a trigger that concerns that display alone.
fn render_display(state: &mut AppState, display_id: u32, trigger: TickTrigger) {
    let drives = state
        .output_nodes
        .iter()
        .find(|n| n.id == display_id)
        .is_some_and(|n| drives_screen(&state.output_nodes, n));
    let mut nodes = std::mem::take(&mut state.output_nodes);
    if let Some(node) = nodes.iter_mut().find(|n| n.id == display_id) {
        render_node_tick(state, node, trigger, drives);
    }
    state.output_nodes = nodes;
}

/// Views share one output, so its clients are driven once a frame, by the fastest display
/// capturing that screen (ties go to the lowest number) -- a client asked to draw once per
/// view would render as many times a frame as there are displays over it, one asked by nobody
/// (the screen itself is often captured by views alone) would freeze on the frame it first
/// painted, and one driven by a slower sibling would stream stale frames on the faster display.
fn drives_screen(
    nodes: &[wayland::frontend::OutputNode],
    node: &wayland::frontend::OutputNode,
) -> bool {
    let screen = node.owner.unwrap_or(node.id);
    let fps = |n: &wayland::frontend::OutputNode| {
        n.capture
            .as_ref()
            .map(|c| c.settings.display_rate())
            .unwrap_or(0.0)
    };
    let own_fps = fps(node);
    !nodes.iter().any(|n| {
        n.owner.unwrap_or(n.id) == screen
            && n.capture.is_some()
            && (fps(n) > own_fps || (fps(n) == own_fps && n.id < node.id))
    })
}

/// One display's frame: decide whether this tick produces one, reserve a pool buffer, take
/// the host's frame or compose the output's own, publish it to the encode thread, and answer
/// the clients' frame callbacks and presentation feedback. True where the encoder still holds
/// every pool buffer and the tick is skipped.
///
/// The output's own frame is its element list (`composition_elements`), rendered by the GL
/// renderer into a zero-copy target or read back, or by pixman straight into a pool buffer.
/// Where that list is one opaque surface over exactly the output and nothing else
/// (`scanout_candidate`), the frame is the client's buffer and nothing is drawn: a zero-copy
/// session is handed the dmabuf itself and the pixman path's encode thread reads the shm
/// buffer's rows where they lie, each held for the client until the encode is done
/// (`WlCapture::scanout_inflight`); the damage trackers record the frame either way, so a
/// later composite repaints what changed meanwhile. Wayland otherwise costs a render pass X11
/// never pays, since X11 clients draw into the one framebuffer the capture reads, and this is
/// the one case where the compositor can skip its own.
fn render_node_tick(
    state: &mut AppState,
    node: &mut wayland::frontend::OutputNode,
    trigger: TickTrigger,
    drives_screen: bool,
) -> bool {
    state.pending_screenshots.prune(Instant::now());
    let take_screenshot = state.pending_screenshots.contains(node.id);
    // Copy-capture clients take the whole screen, which only the screen itself composites.
    let copy_frame_wanted = node.owner.is_none() && state.copy_frame_pending_for(&node.output);
    if node.capture.is_none() && !take_screenshot && !copy_frame_wanted {
        return false;
    }

    // Per-display frame pacing under the one shared timer, and under input, unless a client
    // drawing at the cadence paces the display (`WlCapture::follows_source`).
    if let Some(cap) = node.capture.as_mut()
        && !take_screenshot
    {
        let (period, now) = (capture_period(cap), Instant::now());
        let due = match cap.follows_source(trigger, period, now) {
            Some(go) => go,
            None => cap.pace.due(trigger, period, now),
        };
        if !due || cap.stream_hold(now).is_some() {
            return false;
        }
    }

    let output = node.output.clone();
    let origin: Point<i32, smithay::utils::Logical> = node.pos.into();
    let output_scale_val = output.current_scale().fractional_scale();
    let (width, height) = match node.capture.as_ref() {
        Some(c) => (c.settings.width, c.settings.height),
        None if node.owner.is_some() => node.view_size,
        None => output
            .current_mode()
            .map(|m| (m.size.w, m.size.h))
            .unwrap_or((0, 0)),
    };
    if width <= 0 || height <= 0 {
        return false;
    }
    if node.frame_buffer.len() < (width as usize) * (height as usize) * 4 {
        node.frame_buffer = vec![0u8; (width as usize) * (height as usize) * 4];
    }
    // A view's tracker is static, so a display that changed resolution, or whose
    // screen changed scale, needs a new one; a screen's follows its output on its own.
    if node.owner.is_some()
        && (node.view_size != (width, height) || (node.view_scale - output_scale_val).abs() > 1e-6)
    {
        node.damage_tracker =
            OutputDamageTracker::new((width, height), output_scale_val, Transform::Normal);
        node.content_tracker = None;
        node.view_size = (width, height);
        node.view_scale = output_scale_val;
    }
    let logical_w = (f64::from(width) / output_scale_val).round();
    let logical_h = (f64::from(height) / output_scale_val).round();

    // A reconfigured or freshly created output composites its clear color wherever a client
    // has not yet answered the new size; publishing is held until one covers the output so
    // that gray never reaches the stream. Compositing continues, so the frame callbacks the
    // waited-on clients redraw on keep flowing and the hold cannot deadlock on itself. Host
    // capture streams the host compositor's own frames and has no such gap.
    let hold_frame = match node.content_hold_until {
        Some(deadline)
            if state.host.is_none()
                && Instant::now() < deadline
                && !wayland::frontend::output_content_covers(
                    &state.space,
                    node.owner.unwrap_or(node.id),
                    logical_w,
                    logical_h,
                ) =>
        {
            true
        }
        Some(_) => {
            node.content_hold_until = None;
            false
        }
        None => false,
    };

    // A recorder connecting counts as an IDR request, kept armed across skipped ticks.
    if let Some(cap) = node.capture.as_mut()
        && cap
            .recording_sink
            .as_ref()
            .map(|s| s.should_force_idr())
            .unwrap_or(false)
    {
        cap.request_idr();
    }
    let requested_idr = node
        .capture
        .as_ref()
        .map(|c| c.pending_force_idr)
        .unwrap_or(false);
    // A client keyframe request lands on the hardware path's atomic (RequestIdr sets
    // it whenever an encode pool exists); host mode consults it — without consuming —
    // to decide whether a static screen must re-encode its retained frame.
    let hw_idr_pending = node
        .capture
        .as_ref()
        .map(|c| c.encode_controls.force_idr.load(Ordering::Relaxed))
        .unwrap_or(false);
    let want_idr_for_host = requested_idr || hw_idr_pending;

    // A dead encode thread (a panic, a zero-copy session given up) cannot drain its pool:
    // every publish would park the slot and each tick would silently skip while
    // is_capturing still reports true. A readback path is rebuilt in place, reusing a
    // cleanly handed-back readback session if any.
    if let Some(cap) = node.capture.as_mut()
        && cap.encode_join.as_ref().is_some_and(|j| j.is_finished())
    {
        let host_owned = state
            .host
            .as_ref()
            .is_some_and(|h| h.has_output_for(node.id));
        let prior = cap.encode_join.take().and_then(|j| j.join().ok().flatten());
        if let Some(pool) = cap.encode_pool.take() {
            pool.shutdown();
        }
        if end_zero_copy(cap, &mut state.zero_copy_reaper) {
            let _report = report::enter(&cap.report);
            report::capture("readback", false);
            report::capture_reason("the zero-copy encoder failed repeatedly and was given up");
            release_host_inflight(state.host.as_ref(), cap, node.id, true);
            // The host has to switch to buffers the readback path can read back on the CPU.
            if host_owned && let Some(h) = state.host.as_ref() {
                h.set_buffer_type(node.id, None);
            }
        } else {
            eprintln!("[Wayland] encode thread died; rebuilding the readback path.");
        }
        let s = &cap.settings;
        let try_gpu = s.codec.is_video() && !(s.use_cpu || s.encode_node_index == -1);
        // Host frames reach the pool as BGRA; only our own GLES readback produces RGBA.
        bootstrap_readback_pool(
            cap,
            node.id,
            state.use_gpu && !host_owned,
            try_gpu,
            prior,
            None,
        );
        cap.request_idr();
    }

    let mut pool_slot: Option<(usize, Vec<u8>)> = None;
    if !hold_frame
        && let Some(cap) = node.capture.as_mut()
        && let Some(pool) = cap.encode_pool.clone()
    {
        let last = pool.ahead(|ahead| cap.encode_controls.coded.get(ahead));
        if cap.waits_for_room(last, want_idr_for_host, Instant::now()) {
            return true;
        }
        pool_slot = pool.try_begin();
        if pool_slot.is_none() {
            return true;
        }
    }
    // A zero-copy session composites into a target the encode thread does not hold, held
    // frames too, so each target's age counts every render.
    let mut gpu_slot: Option<(usize, Dmabuf)> = None;
    if let Some(cap) = node.capture.as_ref()
        && let Some(ref pool) = cap.gpu_pool
    {
        gpu_slot = pool.try_begin();
        if gpu_slot.is_none() {
            return true;
        }
    }

    let loc_enum = node
        .capture
        .as_ref()
        .map(|c| c.settings.watermark_location_enum)
        .unwrap_or(state.settings.watermark_location_enum);
    node.overlay_state.update_position(width, height, loc_enum);

    // Host-capture mode: the host compositor already blitted this display's frame
    // into one of our buffers (screencopy); adopt it in place of compositing. Its tick
    // is recorded below, once it is known a frame will be published. A composite's timer
    // tick is recorded here; any other once the render says whether it drew anything.
    let host_mode = state
        .host
        .as_ref()
        .map(|h| h.has_output_for(node.id))
        .unwrap_or(false);
    let tick_at = Instant::now();
    if !host_mode && let Some(cap) = node.capture.as_mut() {
        if trigger == TickTrigger::Timer {
            let period = capture_period(cap);
            let paced = FramePace::input_paced(state.input_interval, period);
            cap.pace.ticked(trigger, period, tick_at, paced);
        }
        cap.changes_rendered();
    }

    // The cursor is composited only on the output the pointer is on, at that output's
    // scale; its position is output-local.
    let pointer_local: Option<Point<f64, smithay::utils::Logical>> =
        state.pointer_shown_at().and_then(|pos| {
            let rect = Rectangle::<f64, smithay::utils::Logical>::new(
                origin.to_f64(),
                (logical_w, logical_h).into(),
            );
            if rect.contains(pos) {
                Some(pos - origin.to_f64())
            } else {
                None
            }
        });

    // The picture's capture time for the stats: compositing is this path's capture.
    let composite_ns = crate::clock::now_ns();
    let mut render_success = false;
    let mut screenshot_result = None;
    let mut render_sync = None;
    let mut damage_rects: Vec<Rectangle<i32, Physical>> = Vec::new();
    let needs_full = node
        .capture
        .as_ref()
        .map(|c| c.needs_full_render || c.client_redraw)
        .unwrap_or(!node.target_seeded);
    // A redraw for a client's key frame alone, until something is found to have changed.
    let mut stands = node
        .capture
        .as_ref()
        .is_some_and(|c| c.client_redraw && !c.needs_full_render);

    if state.host.is_some() && !host_mode {
        // No host output backs this display (start_capture already warned):
        // produce nothing rather than the compositor's own empty content.
        cancel_slots(node, &mut pool_slot, &mut gpu_slot);
        return false;
    }
    // A dmabuf handed to the GPU encoder in place of the slot's own: in host mode the new or
    // retained host frame, else a covering client's buffer (`scanout_candidate`); and whether
    // it is the retained host frame itself rather than a composite of it.
    let mut source_dmabuf: Option<Dmabuf> = None;
    let mut host_enc_retained = false;
    let mut new_stamp: Option<i64> = None;
    // Host software frames arrive BGRA, so anything reading this display's frame buffer
    // back has to know it is not the GLES readback's RGBA.
    let mut screenshot_format = if state.use_gpu {
        computer_use::ScreenshotPixelFormat::Rgba
    } else {
        computer_use::ScreenshotPixelFormat::Bgra
    };
    if host_mode {
        const RETAINED_OK: u8 = 0;
        const RETAINED_NONE: u8 = 1;
        // The host produced the buffer type this display's consumer cannot take; each
        // direction has its own recovery below.
        const RETAINED_CPU_FRAME: u8 = 2;
        const RETAINED_GPU_FRAME: u8 = 3;
        let host_idx = node.id;
        let gpu_encoder = node
            .capture
            .as_ref()
            .map(|c| c.zero_copy.is_some())
            .unwrap_or(false);
        // The session steps out of `state` while frames are adopted so the
        // renderer can composite the watermark / serve screenshot readbacks.
        let host = state.host.take().unwrap();
        if let Some(cap) = node.capture.as_mut() {
            release_host_inflight(Some(&host), cap, host_idx, false);
        }
        // A frame of another size than this capture's is not encoded (the CPU path would blit
        // old-pitch rows into a new-size buffer, and HW encoders cannot take a mismatched
        // dmabuf), but it is the host's newest picture, so it is retained: a host that keeps
        // its own mode brings the capture back to its size, and a quiet one may send nothing
        // else for that capture to show.
        let expect = node
            .capture
            .as_ref()
            .map(|c| (c.settings.width, c.settings.height));
        let new_frame = match (host.try_take_frame(host_idx), expect) {
            (Some(f), Some((w, h))) if f.width != w || f.height != h => {
                retain_host_frame(&host, node.capture.as_mut(), host_idx, f);
                None
            }
            (f, _) => f,
        };
        let have_new = new_frame.is_some();
        new_stamp = new_frame.as_ref().map(|f| f.stamp_ns);
        // A host frame taken while a hold waited for the next (`serve_changes`) is content not yet
        // published, as a fresh frame's is.
        let merged = node
            .capture
            .as_ref()
            .is_some_and(|c| c.host_merged.is_some());
        // The host's cursor where this display paints it into the frames itself (a session that
        // streams it as metadata while the consumer wants it painted): a move or a new sprite
        // is published like a new frame, over the retained content, with its own damage.
        let host_cursor = host.cursor_frame(host_idx, (width, height));
        let cursor_moved = !host_cursor.damage.is_empty();
        // Streaming mode wants a constant-rate stream (the client's decoder pipeline
        // is built for it), so re-encode the retained frame every tick like the
        // compositor path does. Outside streaming mode, stay damage-driven once a still
        // screen had its time to be cleaned up (`HOST_REFINE_S`), waking
        // only for a pending IDR (a viewer opening its keyframe gate), a screenshot
        // request, or a bouncing watermark that must keep moving.
        let streaming = node
            .capture
            .as_ref()
            .map(|c| c.settings.video_streaming_mode)
            .unwrap_or(false);
        let wm_active = node.overlay_state.is_active();
        let wm_animated = wm_active && node.overlay_state.is_animated();
        // Without a fresh frame, retained content is published for a reason of its own: a
        // keyframe request, a screenshot, a moving watermark, or streaming mode's constant
        // rate once the host has gone quiet. A live host's next frame is imminent and
        // renders through its own wake, so the timer is held off rather than publishing a
        // duplicate that frame would then queue behind.
        let now = Instant::now();
        let period = node.capture.as_ref().map(capture_period);
        let host_quiet = node.capture.as_ref().is_none_or(|cap| {
            cap.pace
                .since_last_tick(now)
                .is_none_or(|since| since >= capture_period(cap).mul_f64(HOST_QUIET_PERIODS))
        });
        if !have_new && host_quiet {
            host.detach_retained(host_idx);
            if let Some(cap) = node.capture.as_mut() {
                detach_retained_gpu(
                    state.gles_renderer.as_mut(),
                    state.gbm_device.as_ref(),
                    &host,
                    cap,
                    host_idx,
                    (width, height),
                );
            }
        }
        if (have_new || merged || cursor_moved || want_idr_for_host)
            && let Some(cap) = node.capture.as_mut()
        {
            cap.host_refine_until = Some(now + Duration::from_secs_f64(HOST_REFINE_S));
        }
        // Frames of the retained content follow a quiet host: all along in streaming mode, else
        // while the still screen may be cleaned up.
        let repeats = streaming
            || node
                .capture
                .as_ref()
                .and_then(|c| c.host_refine_until)
                .is_some_and(|until| now < until);
        if !have_new
            && !merged
            && !cursor_moved
            && !want_idr_for_host
            && !take_screenshot
            && !wm_animated
            && !(repeats && host_quiet)
        {
            // Nothing the cursor draws changed: its pending news, if any, is served.
            host.cursor_drawn(host_idx, &host_cursor);
            cancel_slots(node, &mut pool_slot, &mut gpu_slot);
            if let Some(cap) = node.capture.as_mut()
                && let Some(period) = period
            {
                let held = if repeats {
                    cap.pace
                        .last_tick
                        .map_or(now, |last| last + period.mul_f64(HOST_QUIET_PERIODS))
                } else {
                    now + period
                };
                cap.pace.defer(held.max(now + Duration::from_millis(1)));
            }
            state.host = Some(host);
            return false;
        }
        if let Some(cap) = node.capture.as_mut()
            && let Some(period) = period
        {
            cap.pace.ticked(trigger, period, now, false);
            cap.changes_rendered();
        }
        let (merged_damage, merged_stamp) =
            match node.capture.as_mut().and_then(|c| c.host_merged.take()) {
                Some((damage, stamp)) => (damage, Some(stamp)),
                None => (Vec::new(), None),
            };
        if new_stamp.is_none() {
            new_stamp = merged_stamp;
        }
        let fresh = have_new || merged;
        if let Some(f) = new_frame {
            retain_host_frame(&host, node.capture.as_mut(), host_idx, f);
        }
        // Consume the (new or prior) retained frame's content into the pool slot /
        // GPU dmabuf. The frame stays retained for the next IDR. The CPU path
        // blends the watermark in place; the GPU path composites it below. Damage
        // is the fresh blit's; a re-encode of retained content has none of its own.
        let mut wm_drawn = false;
        // Whether the frame carries `host_cursor` as it should look.
        let mut cursor_painted = host_cursor.sprite().is_none();
        let outcome = host.with_retained(host_idx, |r| {
            let Some(f) = r else { return RETAINED_NONE };
            // A frame of another size waits for a capture of its size, and a screenshot asked
            // for meanwhile stays queued for a frame of this one, or until its deadline.
            if (f.width, f.height) != (width, height) {
                return RETAINED_NONE;
            }
            damage_rects = if have_new {
                f.damage.iter().chain(&merged_damage).copied().collect()
            } else {
                merged_damage.clone()
            };
            if let Some(cpu) = f.cpu.as_ref() {
                if gpu_encoder {
                    return RETAINED_CPU_FRAME;
                }
                if take_screenshot {
                    screenshot_result =
                        Some(validate_host_screenshot(cpu, width, height).map(|format| {
                            screenshot_format = format;
                            ShotPixels::Rendered
                        }));
                }
                if let Some((_, ref mut buf)) = pool_slot {
                    cpu.write_bgra(f.width, f.height, buf);
                    if wm_active {
                        node.overlay_state.blend_bgra(
                            buf,
                            (f.width as usize) * 4,
                            f.width,
                            f.height,
                        );
                        wm_drawn = true;
                    }
                    host_cursor.blend_bgra(buf, (f.width as usize) * 4, (f.width, f.height));
                }
                cpu.write_bgra(f.width, f.height, &mut node.frame_buffer);
                if wm_active {
                    node.overlay_state.blend_bgra(
                        &mut node.frame_buffer,
                        (f.width as usize) * 4,
                        f.width,
                        f.height,
                    );
                }
                host_cursor.blend_bgra(
                    &mut node.frame_buffer,
                    (f.width as usize) * 4,
                    (f.width, f.height),
                );
                cursor_painted = true;
            } else if let Some(dmabuf) = f.dmabuf.as_ref() {
                if !gpu_encoder {
                    return RETAINED_GPU_FRAME;
                }
                source_dmabuf = Some(dmabuf.clone());
                host_enc_retained = true;
            }
            RETAINED_OK
        });
        // A fresh blit may still be in flight on the GPU when the compositor announces it.
        if fresh && let Some(src) = source_dmabuf.as_ref() {
            wayland::host::wait_gpu_done(src);
        }
        // GPU path: composite the watermark and the host's cursor, and serve screenshot
        // readbacks with the renderer. Anchored watermarks are stamped once onto each fresh
        // blit and ride along with retained re-encodes. A bouncing watermark, a cursor this
        // display paints, or a host buffer of a layout the encoder's driver misreads
        // re-composes retained content into this display's offscreen target every tick
        // (drawing in place would trail).
        let reader = node
            .capture
            .as_ref()
            .map_or(DmabufReader::Any, |c| c.encode_controls.reader());
        if let Some(src) = source_dmabuf.clone() {
            if take_screenshot && matches!(src.format().code, Fourcc::Xrgb8888 | Fourcc::Xbgr8888) {
                screenshot_format = computer_use::ScreenshotPixelFormat::Rgbx;
            }
            if let Some(renderer) = state.gles_renderer.as_mut() {
                if wm_active && !wm_animated && fresh {
                    let mut target = src.clone();
                    match draw_host_watermark(
                        renderer,
                        &node.overlay_state,
                        &mut target,
                        (width, height),
                    ) {
                        Ok(sync) => {
                            render_sync = Some(sync);
                            wm_drawn = true;
                        }
                        Err(e) => warn_once_host_watermark(&e),
                    }
                }
                let cursor = host_cursor.sprite();
                let misread = !reader.reads(u64::from(src.format().modifier));
                if (wm_active && wm_animated) || cursor.is_some() || misread {
                    let target = match gpu_slot.as_mut() {
                        Some((_, target)) => Some(target),
                        None => node.offscreen_buffer.as_mut().map(|(_, target)| target),
                    };
                    let overlay = (wm_active && wm_animated).then_some(&node.overlay_state);
                    match target
                        .ok_or_else(|| "no composite target".to_string())
                        .and_then(|target| {
                            compose_host_frame(
                                renderer,
                                overlay,
                                cursor,
                                &src,
                                target,
                                (width, height),
                            )
                            .map(|sync| (sync, target.clone()))
                        }) {
                        Ok((sync, target)) => {
                            if misread {
                                note_host_layout_composed(u64::from(src.format().modifier));
                            }
                            render_sync = Some(sync);
                            source_dmabuf = Some(target);
                            host_enc_retained = false;
                            wm_drawn |= overlay.is_some();
                            cursor_painted = true;
                        }
                        Err(e) if cursor.is_some() => warn_once_host_cursor(&e),
                        Err(e) if overlay.is_some() => warn_once_host_watermark(&e),
                        Err(e) => warn_once_host_layout(&e),
                    }
                }
            }
            if take_screenshot && let Some(renderer) = state.gles_renderer.as_mut() {
                let mut shot = source_dmabuf.clone().unwrap_or(src);
                screenshot_result = Some((|| {
                    let fb = renderer
                        .bind(&mut shot)
                        .map_err(|e| format!("Screenshot bind failed: {e:?}"))?;
                    let rect = Rectangle::new((0, 0).into(), (width, height).into());
                    let mapping = renderer
                        .copy_framebuffer(&fb, rect, Fourcc::Abgr8888)
                        .map_err(|e| format!("Screenshot copy failed: {e:?}"))?;
                    let data = renderer
                        .map_texture(&mapping)
                        .map_err(|e| format!("Screenshot map failed: {e:?}"))?;
                    if Some(data.len()) != screenshot_len(width, height) {
                        return Err("Screenshot readback produced incomplete pixels".to_string());
                    }
                    Ok(ShotPixels::Owned(computer_use::ScreenshotBuffer::copy_of(
                        data,
                    )))
                })());
            }
        }
        // A still screen's refresh reads the frame the encoder is given; a change gives it up.
        if let Some(cap) = node.capture.as_ref()
            && let Some(read) = cap.encode_controls.take_still_read()
            && !fresh
            && !cursor_moved
            && !wm_animated
            && let Some(mut shown) = source_dmabuf.clone()
            && let Some(renderer) = state.gles_renderer.as_mut()
            && let Ok(mut target) = renderer.bind(&mut shown)
        {
            read_still(renderer, &mut state.still_readbacks, &mut target, cap, read);
        }
        if wm_drawn && let Some(rect) = node.overlay_state.damage_rect(width, height) {
            damage_rects.push(rect);
        }
        if outcome == RETAINED_OK && cursor_painted {
            damage_rects.extend(host_cursor.damage.iter().copied());
            host.cursor_drawn(host_idx, &host_cursor);
        }
        state.host = Some(host);
        if outcome != RETAINED_OK {
            cancel_slots(node, &mut pool_slot, &mut gpu_slot);
            // A frame type this display's consumer cannot take is recovered from rather
            // than warned about: either side of the mismatch would otherwise stream
            // nothing for the life of the capture.
            if outcome == RETAINED_GPU_FRAME {
                // The host is blitting into dmabufs a CPU encoder cannot read; ask it
                // for shm frames. Frames resume once the capture thread reallocates,
                // and the request is idempotent, so repeating it per tick costs nothing.
                if let Some(h) = state.host.as_ref() {
                    h.set_buffer_type(node.id, None);
                }
            } else if outcome == RETAINED_CPU_FRAME
                && let Some(cap) = node.capture.as_mut()
            {
                // The host hands out software frames only (no zwp_linux_dmabuf v3),
                // so the zero-copy session has nothing to import: demote it to the
                // readback path, which encodes those frames as they arrive.
                eprintln!(
                    "[HostCapture] host delivers software frames; demoting the zero-copy encoder to readback encode."
                );
                let _report = report::enter(&cap.report);
                report::capture("readback", false);
                report::zero_copy_available(false);
                report::capture_reason("the host compositor delivers software frames only");
                end_zero_copy(cap, &mut state.zero_copy_reaper);
                let predecessor = cap.encode_join.take();
                release_host_inflight(state.host.as_ref(), cap, node.id, true);
                let s = &cap.settings;
                let try_gpu = s.codec.is_video() && !(s.use_cpu || s.encode_node_index == -1);
                bootstrap_readback_pool(cap, node.id, false, try_gpu, None, predecessor);
                cap.request_idr();
                // The consumer is now a CPU one, so the host stops preferring GPU slots.
                if let Some(h) = state.host.as_ref() {
                    h.set_buffer_type(node.id, None);
                }
            }
            return false;
        }
        render_success = true;
    }

    if !host_mode && let Some(cap) = node.capture.as_mut() {
        release_scanout_inflight(cap, false);
    }
    // Whether a covering client's buffer may stand in for the composite this tick: a
    // screenshot and a copy-capture client read a composited target, a held frame is
    // composited to be dropped, and a session that refused one client buffer composites for
    // good. A zero-copy session takes a dmabuf and the pixman path an shm buffer; the readback
    // path on the GL renderer composites, since its pool is RGBA and a client's shm buffer is
    // not.
    let direct_wanted: Result<(), &'static str> = if take_screenshot {
        Err("a screenshot reads the composite")
    } else if copy_frame_wanted {
        Err("a copy-capture client reads the composite")
    } else if hold_frame {
        Err("the frames are held")
    } else if node
        .capture
        .as_ref()
        .is_some_and(|c| c.encode_controls.scanout_refused.load(Ordering::Relaxed))
    {
        Err("the encoder refused a client's buffer")
    } else {
        Ok(())
    };
    let scanout_planes = node.capture.as_ref().map_or(1, |c| {
        c.encode_controls.scanout_planes.load(Ordering::Relaxed) as usize
    });
    let scanout_modifiers = node
        .capture
        .as_ref()
        .is_some_and(|c| c.encode_controls.scanout_modifiers.load(Ordering::Relaxed));
    let scanout_reader = node
        .capture
        .as_ref()
        .map_or(DmabufReader::Any, |c| c.encode_controls.reader());
    // The hold on a client buffer encoded as it stands this tick, kept until the encode is
    // done with it: a dmabuf a zero-copy session imports, or an shm buffer whose rows the
    // readback encode reads in place.
    let mut scanout_hold: Option<SurfaceBuffer> = None;
    let mut shm_hold: Option<SurfaceBuffer> = None;
    let cursor_time = Duration::from_millis(u64::from(state.clock.now().as_millis()));
    let drag_icon = state
        .dnd_icon
        .as_ref()
        .zip(pointer_local)
        .map(|((surface, offset), pointer)| (surface, pointer + offset.to_f64()));
    let software_cursor = |pos| SoftwareCursor {
        theme: &state.cursor_helper,
        icon: &state.current_cursor_icon,
        pos,
        time: cursor_time,
    };

    let apart = state.wm.as_ref().is_some_and(|w| w.shown_apart);
    let clear_rgba = if apart {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        [0.1, 0.1, 0.1, 1.0]
    };

    if !host_mode && state.use_gpu {
        // The zero-copy target the renderer refused often enough to give the session up.
        let mut refused_target: Option<String> = None;
        if let Some(renderer) = state.gles_renderer.as_mut() {
            let mut cap = node.capture.as_mut();
            // A zero-copy target's age counts the renders since it last took one.
            let slot_id = gpu_slot.as_ref().map(|(id, _)| *id);
            let slot_age = slot_id.map(|id| {
                cap.as_ref().map_or(0, |c| {
                    if c.pool_last_render[id] == 0 {
                        0
                    } else {
                        (c.render_seq + 1 - c.pool_last_render[id]) as usize
                    }
                })
            });
            let scene = FrameScene {
                space: &state.space,
                wm: state.wm.as_ref(),
                cursor: pointer_local
                    .filter(|_| state.render_cursor_on_framebuffer)
                    .map(software_cursor),
                drag_icon,
                overlay: &node.overlay_state,
                output: &output,
                origin,
                size: (width, height),
                scale: output_scale_val,
            };
            let elements = composition_elements(renderer, &scene);
            // What changed since the last frame, for a zero-copy session's encoder, whatever the
            // target's age.
            let changed = slot_id
                .and_then(|_| {
                    node.content_tracker
                        .get_or_insert_with(|| {
                            OutputDamageTracker::from_mode_source(
                                node.damage_tracker.mode().clone(),
                            )
                        })
                        .damage_output(1, &elements)
                        .ok()
                })
                .map(|(damage, _)| damage.cloned().unwrap_or_default());
            if stands {
                // The output's own tracker says so where no zero-copy target needs its own.
                stands = match changed.as_ref() {
                    Some(changed) => changed.is_empty(),
                    None => node
                        .damage_tracker
                        .damage_output(1, &elements)
                        .is_ok_and(|(damage, _)| damage.is_none_or(Vec::is_empty)),
                };
            }
            // A still screen's refresh reads the composite; a change, or a frame the encoder
            // missed, gives it up.
            let still_read = slot_id
                .and(cap.as_deref())
                .and_then(|c| c.encode_controls.take_still_read())
                .filter(|_| !needs_full && changed.as_ref().is_some_and(Vec::is_empty));
            let direct_wanted = if still_read.is_some() {
                Err("a still screen is read back")
            } else {
                direct_wanted
            };
            // Only a zero-copy session imports a client's buffer; the readback path composites.
            let direct = match (direct_wanted, slot_id) {
                (Ok(()), Some(_)) => {
                    scanout_candidate(&elements, (width, height), output_scale_val).and_then(|s| {
                        scanout_dmabuf(
                            s,
                            (width, height),
                            scanout_planes,
                            scanout_modifiers,
                            scanout_reader,
                        )
                    })
                }
                (Err(why), _) => Err(why),
                (Ok(()), None) => Err("the readback path composites"),
            };
            if let Some(c) = cap.as_deref_mut() {
                let said = direct
                    .as_ref()
                    .map(|(_, _, what)| what.clone())
                    .map_err(|why| *why);
                note_direct(c, node.id, &said);
            }
            match direct {
                Ok((client, hold, _)) => {
                    let full = Rectangle::<i32, Physical>::from_size((width, height).into());
                    // The client's own damage is the frame's, read through the same tracker
                    // the composite reads it from; the output's tracker records the frame as
                    // well, so a slot composited later is repainted for everything since the
                    // frame it last took.
                    damage_rects = changed.unwrap_or_else(|| vec![full]);
                    let _ = node.damage_tracker.damage_output(1, &elements);
                    // No render frees what the renderer imported of buffers the client dropped.
                    let _ = renderer.cleanup_texture_cache();
                    render_success = true;
                    source_dmabuf = Some(client);
                    scanout_hold = Some(hold);
                    if let (Some(id), Some(c)) = (slot_id, cap.as_deref_mut()) {
                        c.render_seq += 1;
                        // The slot took no render, so its next one draws it whole.
                        c.pool_last_render[id] = 0;
                    }
                }
                Err(_) => {
                    let target = match gpu_slot.as_mut() {
                        Some((_, dmabuf)) => Some(dmabuf),
                        // A screen resized ahead of the capture restart that follows has a
                        // target for the frame the restart will ask for, not for this one.
                        None => node
                            .offscreen_buffer
                            .as_mut()
                            .filter(|(bo, _)| {
                                (bo.width() as i32, bo.height() as i32) == (width, height)
                            })
                            .map(|(_, dmabuf)| dmabuf),
                    };
                    if let Some(dmabuf) = target {
                        let whole = node.overlay_state.is_animated() || needs_full;
                        let render_age = if whole { 0 } else { slot_age.unwrap_or(1) };
                        // Drawn whole for the slot's sake, no render having taken it yet.
                        let fresh = !whole && slot_age == Some(0);
                        match renderer.bind(dmabuf) {
                            Ok(mut frame) => {
                                if let Some(c) = cap.as_deref_mut() {
                                    note_target_bind(c, false);
                                }
                                match node.damage_tracker.render_output(
                                    renderer, &mut frame, render_age, &elements, clear_rgba,
                                ) {
                                    Ok(result) => {
                                        render_success = true;
                                        if let Some(damage) = result.damage {
                                            damage_rects = damage.clone();
                                        }
                                        if wait_render_fence(&result.sync, node.id) {
                                            if let Some(c) = cap.as_deref_mut() {
                                                c.needs_full_render = false;
                                                c.client_redraw = false;
                                            }
                                        } else {
                                            // The tracker counts the unfinished frame as
                                            // drawn, so the target is published to nobody
                                            // and redrawn whole next tick.
                                            render_success = false;
                                            damage_rects.clear();
                                            if let Some(c) = cap.as_deref_mut() {
                                                c.needs_full_render = true;
                                            }
                                        }
                                        if render_success
                                            && let Some(changed) = changed.filter(|_| {
                                                render_age > 1 || fresh || still_read.is_some()
                                            })
                                        {
                                            damage_rects = changed;
                                        }
                                    }
                                    Err(e) => crate::log::debug!(
                                        "[Wayland] Output {}: render failed: {e:?}.",
                                        node.id
                                    ),
                                }
                                if let (Some(id), Some(c)) = (slot_id, cap.as_deref_mut()) {
                                    c.render_seq += 1;
                                    c.pool_last_render[id] =
                                        if render_success { c.render_seq } else { 0 };
                                }
                                if render_success
                                    && let Some(read) = still_read
                                    && let Some(c) = cap.as_deref()
                                {
                                    read_still(
                                        renderer,
                                        &mut state.still_readbacks,
                                        &mut frame,
                                        c,
                                        read,
                                    );
                                }
                                if let Some(c) = cap {
                                    if !damage_rects.is_empty() {
                                        c.content_gen += 1;
                                    }
                                    if let Some((id, ref mut buf)) = pool_slot {
                                        // No-damage ticks skip the readback, so a pooled
                                        // buffer can lag the offscreen target whenever the
                                        // encoder held the other slot across a tick; one
                                        // catch-up readback keeps every published buffer
                                        // current.
                                        if render_success && take_screenshot {
                                            screenshot_result = read_back_rgba_async(
                                                renderer,
                                                &mut state.screenshot_readbacks,
                                                &mut frame,
                                                width,
                                                height,
                                                Rectangle::from_size((width, height).into()),
                                            )
                                            .map(|readback| readback.map(ShotPixels::Gpu));
                                        }
                                        if render_success
                                            && take_screenshot
                                            && screenshot_result.is_none()
                                        {
                                            let result = read_back_rgba_result(
                                                renderer, &mut frame, width, height, buf, true,
                                            );
                                            if result.is_ok() {
                                                c.pool_content_gen[id] = c.content_gen;
                                            } else {
                                                render_success = false;
                                                c.needs_full_render = true;
                                            }
                                            screenshot_result =
                                                Some(result.map(|()| ShotPixels::Rendered));
                                        } else if render_success
                                            && c.pool_content_gen[id] != c.content_gen
                                        {
                                            read_back_rgba(
                                                renderer, &mut frame, width, height, buf,
                                            );
                                            c.pool_content_gen[id] = c.content_gen;
                                        }
                                    }
                                }
                                if render_success && pool_slot.is_none() && take_screenshot {
                                    screenshot_result = read_back_rgba_async(
                                        renderer,
                                        &mut state.screenshot_readbacks,
                                        &mut frame,
                                        width,
                                        height,
                                        Rectangle::from_size((width, height).into()),
                                    )
                                    .map(|readback| readback.map(ShotPixels::Gpu));
                                }
                                if render_success
                                    && pool_slot.is_none()
                                    && take_screenshot
                                    && screenshot_result.is_none()
                                {
                                    let mut pixels = computer_use::ScreenshotBuffer::with_len(
                                        screenshot_len(width, height).unwrap_or(0),
                                    );
                                    screenshot_result = Some(
                                        read_back_rgba_result(
                                            renderer,
                                            &mut frame,
                                            width,
                                            height,
                                            &mut pixels,
                                            true,
                                        )
                                        .map(|()| ShotPixels::Owned(pixels)),
                                    );
                                }
                            }
                            Err(e) => {
                                eprintln!("Failed to bind buffer: {:?}", e);
                                if slot_id.is_some()
                                    && let Some(c) = cap
                                {
                                    // The content tracker counts this tick's changes as shown.
                                    c.needs_full_render = true;
                                    if note_target_bind(c, true) {
                                        refused_target = Some(format!("{e:?}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Nothing reaches the encoder while its target is refused, and the display's own
        // target, which the readback path draws into, is one the renderer may still bind.
        if let Some(error) = refused_target
            && let Some((_, target)) = gpu_slot.as_ref()
            && let Some(cap) = node.capture.as_mut()
        {
            let what = format!(
                "{}x{} {:?} modifier {:#x} pitch {}",
                target.width(),
                target.height(),
                target.format().code,
                u64::from(target.format().modifier),
                target.strides().next().unwrap_or(0)
            );
            if demote_zero_copy_to_readback(
                cap,
                &mut state.zero_copy_reaper,
                node.id,
                "the renderer cannot bind the zero-copy render targets",
            ) {
                eprintln!(
                    "[Wayland] Output {}: the renderer refused the zero-copy render target ({what}) {HW_ERROR_RECOVERY_THRESHOLD} times in a row ({error}); switching to readback encode.",
                    node.id
                );
                state.zero_copy_targets_refused = true;
            }
        }
    } else if !host_mode && let Some(renderer) = state.pixman_renderer.as_mut() {
        let mut cap = node.capture.as_mut();
        let buf_age = match pool_slot {
            Some((id, _)) => cap
                .as_ref()
                .map(|c| {
                    if c.pool_last_render[id] == 0 {
                        0
                    } else {
                        (c.render_seq + 1 - c.pool_last_render[id]) as usize
                    }
                })
                .unwrap_or(0),
            None => 0,
        };
        let scene = FrameScene {
            space: &state.space,
            wm: state.wm.as_ref(),
            cursor: pointer_local
                .filter(|_| state.render_cursor_on_framebuffer)
                .map(software_cursor),
            drag_icon,
            overlay: &node.overlay_state,
            output: &output,
            origin,
            size: (width, height),
            scale: output_scale_val,
        };
        let elements = composition_elements(renderer, &scene);
        let whole = node.overlay_state.is_animated() || needs_full;
        let render_age = if whole { 0 } else { buf_age };
        // Drawn whole for the slot's sake, no render having taken it yet.
        let fresh = !whole && buf_age == 0 && pool_slot.is_some();
        let changed = node
            .content_tracker
            .get_or_insert_with(|| {
                OutputDamageTracker::from_mode_source(node.damage_tracker.mode().clone())
            })
            .damage_output(1, &elements)
            .ok()
            .map(|(damage, _)| damage.cloned().unwrap_or_default());
        stands &= changed.as_ref().is_some_and(Vec::is_empty);
        // A client's shm buffer stands in for the composite only where a pool buffer would
        // take it, since the encode thread reads the rows the frame names.
        let direct = match (direct_wanted, pool_slot.as_ref()) {
            (Ok(()), Some(_)) => scanout_candidate(&elements, (width, height), output_scale_val)
                .and_then(|s| scanout_shm(s, (width, height))),
            (Err(why), _) => Err(why),
            (Ok(()), None) => Err("no pool buffer takes the frame"),
        };
        if let Some(c) = cap.as_deref_mut() {
            let said = direct
                .as_ref()
                .map(|(_, what)| what.clone())
                .map_err(|why| *why);
            note_direct(c, node.id, &said);
        }
        match direct {
            Ok((client, _)) => {
                let full = Rectangle::<i32, Physical>::from_size((width, height).into());
                // The client's own damage is the frame's; the output's tracker records the
                // frame too, so a slot composited later is repainted for everything since
                // the frame it last took.
                damage_rects = changed.unwrap_or_else(|| vec![full]);
                let _ = node.damage_tracker.damage_output(1, &elements);
                render_success = true;
                shm_hold = Some(client);
                if let Some(c) = cap.as_deref_mut() {
                    c.render_seq += 1;
                    if let Some((id, _)) = pool_slot {
                        // The slot took no render, so its next one draws it whole.
                        c.pool_last_render[id] = 0;
                    }
                }
            }
            Err(_) => {
                let ptr = match pool_slot {
                    Some((_, ref mut buf)) => buf.as_mut_ptr() as *mut u32,
                    None => node.frame_buffer.as_mut_ptr() as *mut u32,
                };
                let mut image = unsafe {
                    pixman::Image::from_raw_mut(
                        pixman::FormatCode::A8R8G8B8,
                        width as usize,
                        height as usize,
                        ptr,
                        (width as usize) * 4,
                        false,
                    )
                    .expect("Failed to create pixman image")
                };
                match renderer.bind(&mut image) {
                    Ok(mut frame) => {
                        match node
                            .damage_tracker
                            .render_output(renderer, &mut frame, render_age, &elements, clear_rgba)
                        {
                            Ok(result) => {
                                render_success = true;
                                if let Some(c) = cap.as_deref_mut() {
                                    c.needs_full_render = false;
                                    c.client_redraw = false;
                                }
                                if let Some(damage) = result.damage {
                                    damage_rects = damage.clone();
                                }
                                if let Some(changed) = changed.filter(|_| render_age > 1 || fresh) {
                                    damage_rects = changed;
                                }
                            }
                            Err(e) => crate::log::debug!(
                                "[Wayland] Output {}: render failed: {e:?}.",
                                node.id
                            ),
                        }
                        if let Some(c) = cap {
                            c.render_seq += 1;
                            if render_success && let Some((id, _)) = pool_slot {
                                c.pool_last_render[id] = c.render_seq;
                            }
                        }
                    }
                    Err(e) => eprintln!("Failed to bind pixman image: {:?}", e),
                }
            }
        }
    }

    if take_screenshot && render_success {
        if !host_mode && !state.use_gpu {
            screenshot_result = Some(Ok(ShotPixels::Rendered));
        }
        if !host_mode
            && matches!(&screenshot_result, Some(Ok(ShotPixels::Rendered)))
            && let Some((_, buf)) = pool_slot.as_ref()
        {
            screenshot_result = Some(screenshot_pixels(buf, width, height).map(ShotPixels::Owned));
        }
    }
    if render_success {
        // A zero-copy target took the frame, so the output's own one missed it.
        node.target_seeded = gpu_slot.is_none();
    }
    if !host_mode
        && trigger != TickTrigger::Timer
        && let Some(cap) = node.capture.as_mut()
    {
        let drew = render_success && (!damage_rects.is_empty() || want_idr_for_host);
        cap.pace
            .record_tick(trigger, capture_period(cap), tick_at, drew);
    }
    // A captured display answers its clients' frame callbacks on its window boundaries
    // (`answer_frame_callbacks`), or at the render a boundary waited for for the clients it
    // skipped; host capture and an uncaptured output as they render.
    let answer_all = node.capture.is_none() || host_mode;
    let answer_now =
        |surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface| {
            use smithay::reexports::wayland_server::Resource;
            answer_all
                || node
                    .capture
                    .as_ref()
                    .is_some_and(|c| c.owed_callbacks.contains(&surface.id()))
        };
    if render_success && drives_screen {
        let time = state.clock.now();
        // The composited frame is what the capture consumes, so this render is also the
        // presentation moment for wp_presentation feedback.
        let mut feedback = OutputPresentationFeedback::new(&output);
        for window in state.space.elements_for_output(&output) {
            if answer_all || window.wl_surface().is_some_and(|s| answer_now(&s)) {
                window.send_frame(&output, time, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                });
            }
            window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }
        // Panels, backgrounds, and other layer-shell surfaces are composited from the
        // layer map rather than the space, so they need the callback separately: one
        // that never arrives leaves a client which draws on frame callbacks showing
        // whatever it painted first, for as long as the session lasts.
        for layer in layer_map_for_output(&output).layers() {
            if answer_now(layer.wl_surface()) {
                layer.send_frame(&output, time, Some(Duration::ZERO), |_, _| {
                    Some(output.clone())
                });
            }
            layer.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }
        if let Some(cap) = node.capture.as_mut() {
            cap.owed_callbacks.clear();
        }
        send_cursor_frame(state, &output, time);
        let refresh = match node.capture.as_ref() {
            Some(c) => Refresh::Fixed(Duration::from_secs_f64(
                1.0 / c.settings.display_rate().max(1.0),
            )),
            None => Refresh::Unknown,
        };
        node.frame_seq += 1;
        feedback.presented(
            time,
            refresh,
            node.frame_seq,
            wp_presentation_feedback::Kind::Vsync,
        );
    }
    // Host mode composites nothing locally, so capture clients' frames stay parked.
    if render_success && !host_mode && copy_frame_wanted {
        service_copy_frames(
            state,
            node,
            gpu_slot.as_ref().map(|(_, dmabuf)| dmabuf),
            width,
            height,
            &damage_rects,
        );
    }
    let carries = !damage_rects.is_empty()
        || want_idr_for_host
        || node
            .capture
            .as_ref()
            .is_some_and(|c| c.settings.video_streaming_mode);
    let frame_chop = if render_success && !hold_frame && !host_mode && apart {
        let mut gles = state.gles_renderer.take();
        let chop_drag_icon = state
            .dnd_icon
            .as_ref()
            .zip(pointer_local)
            .map(|((surface, offset), pointer)| (surface, pointer + offset.to_f64()));
        let mask = output_chop_mask(
            state,
            gles.as_mut(),
            &output,
            origin,
            (width, height),
            output_scale_val,
            chop_drag_icon,
        );
        state.gles_renderer = gles;
        mask
    } else {
        None
    };
    if render_success
        && !hold_frame
        && let Some(cap) = node.capture.as_mut()
    {
        if let Some(pool) = cap.encode_pool.as_ref() {
            if let Some((id, buf)) = pool_slot.take() {
                cap.published += 1;
                if carries {
                    cap.pace.carried(tick_at);
                }
                if let Some(hold) = shm_hold.as_ref() {
                    cap.scanout_inflight.push((cap.published, hold.clone()));
                }
                pool.publish(WlFrame {
                    id,
                    buf,
                    source: None,
                    scanout: false,
                    shm: shm_hold.take(),
                    frame_id: cap.frame_counter,
                    damage: std::mem::take(&mut damage_rects),
                    stands,
                    is_animated: node.overlay_state.is_animated(),
                    captured_ns: new_stamp.unwrap_or(composite_ns),
                    chop: frame_chop,
                });
                cap.frame_counter = cap.frame_counter.wrapping_add(1);
            }
        } else if let Some(pool) = cap.gpu_pool.clone()
            && let Some((id, dmabuf)) = gpu_slot.take()
        {
            // A host watermark composited on the GPU is finished before the encode reads it.
            if render_sync
                .take()
                .is_some_and(|sync| !wait_render_fence(&sync, node.id))
            {
                pool.cancel(id, dmabuf);
            } else {
                cap.published += 1;
                if carries {
                    cap.pace.carried(tick_at);
                }
                if host_enc_retained {
                    cap.host_retained_use = cap.published;
                }
                let scanout = scanout_hold.is_some();
                if let Some(hold) = scanout_hold.take() {
                    cap.scanout_inflight.push((cap.published, hold));
                }
                pool.publish(WlFrame {
                    id,
                    buf: dmabuf,
                    source: source_dmabuf.take(),
                    scanout,
                    shm: None,
                    frame_id: cap.frame_counter,
                    damage: std::mem::take(&mut damage_rects),
                    stands,
                    is_animated: node.overlay_state.is_animated(),
                    captured_ns: new_stamp.unwrap_or(composite_ns),
                    chop: frame_chop,
                });
                cap.frame_counter = cap.frame_counter.wrapping_add(1);
            }
        }
    }
    cancel_slots(node, &mut pool_slot, &mut gpu_slot);
    if take_screenshot
        && let Some(request) = state.pending_screenshots.take(node.id, Instant::now())
    {
        let result = screenshot_result
            .unwrap_or_else(|| Err("Screenshot render produced no pixels".to_string()))
            .and_then(|pixels| {
                if !render_success {
                    return Err("Screenshot render failed".to_string());
                }
                let pixels = match pixels {
                    ShotPixels::Owned(pixels) => computer_use::ScreenshotPixels::Ready(pixels),
                    ShotPixels::Rendered => computer_use::ScreenshotPixels::Ready(
                        screenshot_pixels(&node.frame_buffer, width, height)?,
                    ),
                    ShotPixels::Gpu(readback) => computer_use::ScreenshotPixels::Gpu(readback),
                };
                Ok(computer_use::ScreenshotFrame {
                    pixels,
                    width: width as u32,
                    height: height as u32,
                    format: screenshot_format,
                })
            });
        let result = if request.canceled.load(Ordering::Acquire) {
            Err("Screenshot canceled".to_string())
        } else if Instant::now() >= request.deadline {
            Err("Screenshot timed out".to_string())
        } else {
            result
        };
        let _ = request.resp.send(result);
    }
    false
}

/// True when the rectangles `(x, y, w, h)` overlap: strict interior intersection, so
/// touching edges do not count and empty (non-positive-dimension) rectangles never
/// overlap anything. Arithmetic is widened so extreme coordinates cannot wrap.
fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    let (ax, ay, aw, ah) = (
        i64::from(a.0),
        i64::from(a.1),
        i64::from(a.2),
        i64::from(a.3),
    );
    let (bx, by, bw, bh) = (
        i64::from(b.0),
        i64::from(b.1),
        i64::from(b.2),
        i64::from(b.3),
    );
    aw > 0
        && ah > 0
        && bw > 0
        && bh > 0
        && ax < bx + bw
        && bx < ax + aw
        && ay < by + bh
        && by < ay + ah
}

/// An overlapping output as `(id, flavor, rect)`, where flavor names which rectangle
/// pair matched and rect is `(x, y, width, height)`.
type OutputOverlap = (u32, &'static str, (i32, i32, i32, i32));

/// The first live screen (excluding `skip_id`; views stand behind their owner's
/// rectangle) whose rectangle overlaps a candidate placement. Both rectangle flavors are checked — logical
/// (Space layout, scale-divided) and physical (mode pixels at the same origin) — because
/// input injection and cursor compositing key off the physical rects while window layout
/// keys off the logical ones, and neither may overlap.
fn find_output_overlap(
    nodes: &[wayland::frontend::OutputNode],
    skip_id: Option<u32>,
    logical: (i32, i32, i32, i32),
    physical: (i32, i32, i32, i32),
) -> Option<OutputOverlap> {
    for n in nodes {
        if Some(n.id) == skip_id {
            continue;
        }
        if n.owner.is_some() {
            continue;
        }
        if let Some(geo) = n.logical_geometry() {
            let other = (geo.loc.x, geo.loc.y, geo.size.w, geo.size.h);
            if rects_overlap(logical, other) {
                return Some((n.id, "logical", other));
            }
        }
        if let Some(mode) = n.output.current_mode() {
            let other = (n.pos.0, n.pos.1, mode.size.w, mode.size.h);
            if rects_overlap(physical, other) {
                return Some((n.id, "physical", other));
            }
        }
    }
    None
}

/// Create an additional output mapped into the layout at `(x, y)`. Fails (false) on a
/// duplicate id, non-positive geometry/scale, a rectangle overlapping a live output, or a
/// GPU render-target allocation failure. Under host capture the host's output count bounds
/// screens alone: a view backs no output of the host's. Only Create/Reposition placements are
/// validated: a capture reconfigure (StartCapture on an existing output) resizes UNVALIDATED, so
/// keeping a multi-step relayout overlap-free at every step is the caller's ordering
/// responsibility.
fn create_output_on(
    state: &mut AppState,
    id: u32,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    scale: f64,
) -> bool {
    if state.node_idx_for_id(id).is_some() || width <= 0 || height <= 0 || scale <= 0.0 {
        return false;
    }
    // Host-capture mode: displays map onto host outputs by rank, so an output beyond
    // the host's count would exist but never receive a frame. Refuse it instead.
    if let Some(host) = state.host.as_ref() {
        let capacity = host.output_count();
        let screens = state
            .output_nodes
            .iter()
            .filter(|n| n.owner.is_none())
            .count();
        if screens >= capacity {
            eprintln!(
                "[Wayland] CreateOutput {id}: rejected, the host compositor has {capacity} output(s) and all are backing displays."
            );
            return false;
        }
    }
    let logical_size = (
        (f64::from(width) / scale).round() as i32,
        (f64::from(height) / scale).round() as i32,
    );
    if let Some((oid, flavor, other)) = find_output_overlap(
        &state.output_nodes,
        None,
        (x, y, logical_size.0, logical_size.1),
        (x, y, width, height),
    ) {
        eprintln!(
            "[Wayland] CreateOutput {id}: rejected, {flavor} rect {}x{}+{x}+{y} overlaps output {oid} at {}x{}+{}+{}.",
            if flavor == "logical" {
                logical_size.0
            } else {
                width
            },
            if flavor == "logical" {
                logical_size.1
            } else {
                height
            },
            other.2,
            other.3,
            other.0,
            other.1,
        );
        return false;
    }
    let output = Output::new(
        format!("HEADLESS-{}", id + 1),
        PhysicalProperties {
            size: (width, height).into(),
            subpixel: Subpixel::Unknown,
            make: "Pixelflux".into(),
            model: "Virtual".into(),
            serial_number: format!("{:03}", id + 1),
        },
    );
    let mode = OutputMode {
        size: (width, height).into(),
        refresh: 60_000,
    };
    output.change_current_state(
        Some(mode),
        Some(Transform::Normal),
        Some(OutputScale::Fractional(scale)),
        Some((x, y).into()),
    );
    output.set_preferred(mode);
    let mut offscreen = None;
    if state.use_gpu {
        let Some(gbm) = state.gbm_device.as_mut() else {
            return false;
        };
        match alloc_render_target(gbm, width as u32, height as u32, GbmFormat::Argb8888) {
            Ok(bo) => {
                let dmabuf = create_dmabuf_from_bo(&bo);
                offscreen = Some((bo, dmabuf));
            }
            Err(e) => {
                eprintln!(
                    "[Wayland] CreateOutput {id}: GBM allocation {width}x{height} failed ({e:?})."
                );
                return false;
            }
        }
    }
    state.space.map_output(&output, (x, y));
    let global = output.create_global::<AppState>(&state.dh);
    let damage_tracker = OutputDamageTracker::from_output(&output);
    if let Some(host) = state.host.as_ref() {
        host.set_layout(id, x, y);
    }
    println!("[Wayland] Output {id} created: {width}x{height} @ ({x}, {y}) scale {scale:.2}.");
    state.output_nodes.push(wayland::frontend::OutputNode {
        id,
        output,
        global: Some(global),
        owner: None,
        view_size: (width, height),
        view_scale: 0.0,
        pos: (x, y),
        damage_tracker,
        content_tracker: None,
        frame_buffer: vec![0u8; (width.max(0) as usize) * (height.max(0) as usize) * 4],
        offscreen_buffer: offscreen,
        overlay_state: OverlayState::default(),
        capture: None,
        frame_seq: 0,
        target_seeded: false,
        content_hold_until: None,
    });
    crate::recorder::output_created(id, false);
    // A nested session opens one host toplevel per screen and the extras wait
    // parked until a display exists for them: hand the newest waiting window to
    // the new output. Windows stacked on an output rather than parked — anything
    // placed before this compositor started parking them — remain candidates.
    let mut counts: Vec<(u32, usize)> = Vec::new();
    for w in state.space.elements() {
        let oid = wayland::frontend::window_output_id(w);
        match counts.iter_mut().find(|(o, _)| *o == oid) {
            Some((_, c)) => *c += 1,
            None => counts.push((oid, 1)),
        }
    }
    let newest = |pred: &dyn Fn(&smithay::desktop::Window) -> bool| {
        state
            .space
            .elements()
            .filter(|w| pred(w))
            .max_by_key(|w| wayland::frontend::window_meta(w).map(|m| m.id).unwrap_or(0))
            .cloned()
    };
    let parked = |w: &smithay::desktop::Window| {
        wayland::frontend::window_meta(w)
            .map(|m| m.parked.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false)
    };
    // A recreated output takes back the window it held before -- parked windows
    // carry the id of the output they came from, and the tag outlives it -- so
    // windows never swap displays however a bulk relayout orders its creates.
    let adopt = newest(&|w| parked(w) && wayland::frontend::window_output_id(w) == id)
        .or_else(|| newest(&parked))
        .or_else(|| {
            newest(&|w| {
                let oid = wayland::frontend::window_output_id(w);
                counts.iter().any(|(o, c)| *o == oid && *c >= 2)
            })
        });
    if let Some(window) = adopt
        && !wayland::wm::active(state)
    {
        state.place_window_on_output(&window, id);
        crate::log::debug!(
            "[Wayland] Output {id}: adopted waiting window {}.",
            wayland::frontend::window_meta(&window)
                .map(|m| m.id)
                .unwrap_or(0)
        );
    }
    wayland::workspace::outputs_changed(state);
    wayland::wm::outputs_changed(state);
    wayland::xwm::publish_workarea(state);
    true
}

/// Move an existing output (the primary included) to layout offset `(x, y)`. The output's
/// advertised position, its Space mapping, and the windows placed on it (mapped at the
/// output's origin — window positions are output-relative under forced fullscreen) all
/// follow, so absolute input injection and cursor compositing — both keyed off `node.pos` —
/// resolve against the new layout immediately. A destination overlapping another live
/// output is refused (false). As with `CreateOutput`, only the placement itself is
/// validated: a capture reconfigure (StartCapture on an existing output) resizes
/// UNVALIDATED, so keeping a multi-step relayout overlap-free at every step is the
/// caller's ordering responsibility. Under host capture the host's layout moves with the
/// screen: a view captures under its own display id, so its entry is re-sent at its new position.
fn reposition_output_on(state: &mut AppState, id: u32, x: i32, y: i32) -> bool {
    let Some(idx) = state.node_idx_for_id(id) else {
        return false;
    };
    let output = state.output_nodes[idx].output.clone();
    if state.output_nodes[idx].pos == (x, y) {
        return true;
    }
    // A view moves within the screen it is cut from: no output to remap and no
    // windows to carry, since the screen and everything on it stay where they are.
    if let Some(owner) = state.output_nodes[idx].owner {
        let base = state
            .node_idx_for_id(owner)
            .map(|o| state.output_nodes[o].pos)
            .unwrap_or((0, 0));
        let mode = output
            .current_mode()
            .map(|m| (m.size.w, m.size.h))
            .unwrap_or((0, 0));
        let size = state.output_nodes[idx]
            .capture
            .as_ref()
            .map(|c| (c.settings.width, c.settings.height))
            .unwrap_or(state.output_nodes[idx].view_size);
        if x < base.0 || y < base.1 || x - base.0 + size.0 > mode.0 || y - base.1 + size.1 > mode.1
        {
            eprintln!(
                "[Wayland] RepositionOutput {id}: rejected, {}x{}+{x}+{y} leaves output \
                 {owner}'s {}x{}.",
                size.0, size.1, mode.0, mode.1
            );
            return false;
        }
        state.output_nodes[idx].pos = (x, y);
        if let Some(cap) = state.output_nodes[idx].capture.as_mut() {
            cap.needs_full_render = true;
        }
        println!("[Wayland] View {id} moved to ({x}, {y}).");
        return true;
    }
    let logical_size = state.output_nodes[idx]
        .logical_geometry()
        .map(|g| (g.size.w, g.size.h))
        .unwrap_or((0, 0));
    let physical_size = output
        .current_mode()
        .map(|m| (m.size.w, m.size.h))
        .unwrap_or((0, 0));
    if let Some((oid, flavor, other)) = find_output_overlap(
        &state.output_nodes,
        Some(id),
        (x, y, logical_size.0, logical_size.1),
        (x, y, physical_size.0, physical_size.1),
    ) {
        eprintln!(
            "[Wayland] RepositionOutput {id}: rejected, {flavor} rect {}x{}+{x}+{y} overlaps output {oid} at {}x{}+{}+{}.",
            if flavor == "logical" {
                logical_size.0
            } else {
                physical_size.0
            },
            if flavor == "logical" {
                logical_size.1
            } else {
                physical_size.1
            },
            other.2,
            other.3,
            other.0,
            other.1,
        );
        return false;
    }
    let (old_x, old_y) = state.output_nodes[idx].pos;
    state.output_nodes[idx].pos = (x, y);
    // A view is placed in layout coordinates over the screen it is cut from,
    // so the screen's move carries every view along: one left behind would
    // fall outside its screen and capture nothing.
    for view in state
        .output_nodes
        .iter_mut()
        .filter(|n| n.owner == Some(id))
    {
        view.pos = (view.pos.0 + x - old_x, view.pos.1 + y - old_y);
        if let Some(cap) = view.capture.as_mut() {
            cap.needs_full_render = true;
        }
    }
    if let Some(host) = state.host.as_ref() {
        host.set_layout(id, x, y);
        for view in state.output_nodes.iter().filter(|n| n.owner == Some(id)) {
            host.set_layout(view.id, view.pos.0, view.pos.1);
        }
    }
    output.change_current_state(None, None, None, Some((x, y).into()));
    state.space.map_output(&output, (x, y));
    let windows: Vec<smithay::desktop::Window> = state
        .space
        .elements()
        .filter(|w| wayland::frontend::window_output_id(w) == id)
        .cloned()
        .collect();
    if !wayland::wm::active(state) {
        for window in &windows {
            state.space.map_element(window.clone(), (x, y), false);
        }
    }
    state.refocus_pointer();
    if let Some(cap) = state.output_nodes[idx].capture.as_mut() {
        cap.needs_full_render = true;
    }
    println!("[Wayland] Output {id} repositioned to ({x}, {y}).");
    wayland::wm::outputs_changed(state);
    wayland::xwm::publish_workarea(state);
    true
}

/// Destroy a secondary output: end its capture, relocate its windows onto the primary
/// output, unmap it from the space, and retract its global. The primary (id 0) is refused.
fn destroy_output_on(state: &mut AppState, id: u32) -> bool {
    if id == 0 {
        return false;
    }
    let Some(_) = state.node_idx_for_id(id) else {
        return false;
    };
    state
        .pending_screenshots
        .fail_display(id, "Screenshot output was removed");
    stop_capture_on_display(state, id);
    crate::recorder::output_destroyed(id);
    if let Some(host) = state.host.as_ref() {
        host.idle_output(id);
    }
    wayland_owners().lock().unwrap().remove(&id);
    // Relocate while the node is still registered so output leave/enter both resolve.
    let windows: Vec<smithay::desktop::Window> = state
        .space
        .elements()
        .filter(|w| wayland::frontend::window_output_id(w) == id)
        .cloned()
        .collect();
    for window in &windows {
        if wayland::wm::active(state) {
            if let Some(meta) = wayland::frontend::window_meta(window) {
                meta.output.store(0, Ordering::Relaxed);
            }
            continue;
        }
        // The primary keeps whichever screen it already shows: a nested session's
        // second screen parks again rather than covering the first, tagged with
        // the output it came from so recreating that output takes it back.
        if state.would_cover_screen(window, 0) {
            state.park_window(window, id);
        } else {
            state.place_window_on_output(window, 0);
        }
    }
    for w in &state.pending_windows {
        if let Some(meta) = wayland::frontend::window_meta(w)
            && meta.output.load(Ordering::Relaxed) == id
        {
            meta.output.store(0, Ordering::Relaxed);
        }
    }
    // A view holds no screen of its own, so only the node that published the
    // output unmaps it; destroying that node takes its views with it, captures
    // and encoders included.
    for view in state.view_ids_of(id) {
        state
            .pending_screenshots
            .fail_display(view, "Screenshot output was removed");
        stop_capture_on_display(state, view);
        wayland_owners().lock().unwrap().remove(&view);
        if let Some(vidx) = state.node_idx_for_id(view) {
            state.output_nodes.remove(vidx);
        }
    }
    let idx = state.node_idx_for_id(id).unwrap();
    let node = state.output_nodes.remove(idx);
    if let Some(global) = node.global {
        state.space.unmap_output(&node.output);
        state.dh.remove_global::<AppState>(global);
    }
    println!(
        "[Wayland] Output {id} destroyed; {} window(s) relocated to primary.",
        windows.len()
    );
    wayland::workspace::outputs_changed(state);
    wayland::wm::outputs_changed(state);
    wayland::xwm::publish_workarea(state);
    true
}
/// Resize a screen's output, keeping its position, so the displays cut out of it can be
/// laid out over a different desk.
///
/// Refused for a view (it has no output of its own) and for a size that would leave one of
/// the screen's views outside it -- the caller grows the screen before moving views onto
/// the new area and shrinks it after taking them off, so no view is ever orphaned.
/// Send every non-parked window on `display_id`'s output a fullscreen configure
/// for the new mode, with the scale each surface should render at. Without this
/// a live session keeps drawing at the old size under the resized screen.
/// The windows a mode change on an output reaches: under the window policy the ones the
/// policy placed on it, else the ones tagged for the display. A parked screen's windows are
/// left out either way: they are tagged for a display but composited on none, holding
/// PARKED_LOGICAL_SIZE until `create_output` gives them a screen, and resizing them would
/// double the session's coordinate space onto a screen nobody watches, which is where a window
/// that centers itself then lands.
fn windows_on_display(
    state: &AppState,
    display_id: u32,
    output: &Output,
) -> Vec<smithay::desktop::Window> {
    let on_output: Vec<smithay::desktop::Window> = if wayland::wm::active(state) {
        state.space.elements_for_output(output).cloned().collect()
    } else {
        state
            .space
            .elements()
            .filter(|window| wayland::frontend::window_output_id(window) == display_id)
            .cloned()
            .collect()
    };
    on_output
        .into_iter()
        .filter(|window| {
            !wayland::frontend::window_meta(window)
                .is_some_and(|meta| meta.parked.load(Ordering::Relaxed))
        })
        .collect()
}

/// Tell every window on an output the output's scale: the surface's preferred buffer scale
/// and fractional scale, so a client draws at the new density rather than being stretched to
/// it. The size a client keeps is the policy's business where one runs, and the fullscreen
/// configure's otherwise.
fn announce_scale_to_windows(state: &AppState, display_id: u32, output: &Output) {
    for window in windows_on_display(state, display_id, output) {
        if let Some(surface) = window.wl_surface() {
            wayland::frontend::show_on_output(&surface, output);
        }
    }
    for layer in smithay::desktop::layer_map_for_output(output).layers() {
        wayland::frontend::show_on_output(layer.wl_surface(), output);
    }
}

fn configure_windows_for_mode(
    state: &AppState,
    display_id: u32,
    output: &Output,
    width: i32,
    height: i32,
    scale: f64,
) {
    let scale = scale.max(0.1);
    let logical_width = (f64::from(width) / scale).round() as i32;
    let logical_height = (f64::from(height) / scale).round() as i32;
    announce_scale_to_windows(state, display_id, output);
    for window in windows_on_display(state, display_id, output) {
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
                state.states.set(State::Fullscreen);
                state.states.set(State::Activated);
                state.size = Some((logical_width, logical_height).into());
            });
            toplevel.send_configure();
        }
    }
}

/// Has the output `display_id` shows advertise the fastest refresh of the displays shown from it
/// ([`CaptureSettings::display_rate`]): its own capture's and those of the views over it, which
/// is how a session's screen is captured. An application, or a virtual machine for its guest's
/// monitor, reads the rate worth drawing at from there.
fn advertise_refresh(state: &mut AppState, display_id: u32) {
    let Some(idx) = state.node_idx_for_id(display_id) else {
        return;
    };
    let owner = state.output_nodes[idx].owner.unwrap_or(display_id);
    let rate = state
        .output_nodes
        .iter()
        .filter(|n| n.id == owner || n.owner == Some(owner))
        .filter_map(|n| n.capture.as_ref())
        .map(|c| c.settings.display_rate())
        .fold(0.0, f64::max);
    let refresh = (rate * 1000.0).round() as i32;
    let output = &state.output_nodes[idx].output;
    if let Some(current) = output.current_mode()
        && refresh > 0
        && refresh != current.refresh
    {
        let mode = OutputMode { refresh, ..current };
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);
    }
}

fn resize_output_on(state: &mut AppState, id: u32, width: i32, height: i32, scale: f64) -> bool {
    if width <= 0 || height <= 0 || scale <= 0.0 {
        return false;
    }
    let Some(idx) = state.node_idx_for_id(id) else {
        return false;
    };
    if state.output_nodes[idx].owner.is_some() {
        eprintln!("[Wayland] ResizeOutput {id}: rejected, {id} is a view of another output.");
        return false;
    }
    let base = state.output_nodes[idx].pos;
    // Only a view that is showing something can be orphaned by the resize; one
    // without a capture is placed by whoever starts it, against the new size.
    for view in state
        .output_nodes
        .iter()
        .filter(|n| n.owner == Some(id) && n.capture.is_some())
    {
        let (vw, vh) = view
            .capture
            .as_ref()
            .map(|c| (c.settings.width, c.settings.height))
            .unwrap_or(view.view_size);
        if view.pos.0 - base.0 + vw > width || view.pos.1 - base.1 + vh > height {
            eprintln!(
                "[Wayland] ResizeOutput {id}: rejected, view {} would fall outside {width}x{height}.",
                view.id
            );
            return false;
        }
    }
    let output = state.output_nodes[idx].output.clone();
    let refresh = output.current_mode().map(|m| m.refresh).unwrap_or(60_000);
    if output.current_mode().map(|m| (m.size.w, m.size.h)) == Some((width, height))
        && (output.current_scale().fractional_scale() - scale).abs() <= 0.001
    {
        return true;
    }
    // The GPU target is allocated before anything is committed: a driver that refuses the
    // new dimensions leaves the previous mode and buffers live rather than a half-resized
    // output.
    let mut new_offscreen = None;
    if state.use_gpu {
        let Some(gbm) = state.gbm_device.as_mut() else {
            return false;
        };
        match alloc_render_target(gbm, width as u32, height as u32, GbmFormat::Argb8888) {
            Ok(bo) => {
                let dmabuf = create_dmabuf_from_bo(&bo);
                new_offscreen = Some((bo, dmabuf));
            }
            Err(e) => {
                eprintln!(
                    "[Wayland] ResizeOutput {id}: GBM allocation {width}x{height} failed ({e:?})."
                );
                return false;
            }
        }
    }
    let mode = OutputMode {
        size: (width, height).into(),
        refresh,
    };
    output.change_current_state(
        Some(mode),
        Some(Transform::Normal),
        Some(OutputScale::Fractional(scale)),
        Some(Point::from(base)),
    );
    output.set_preferred(mode);
    state.space.map_output(&output, base);
    // Capture clients allocate to the announced size; a stale one fails validation on
    // every frame they submit from here on.
    for cs in state
        .copy_sessions
        .iter()
        .filter(|cs| cs.output.upgrade().as_ref() == Some(&output))
    {
        if let Some(c) = wayland::frontend::output_capture_constraints(
            &output,
            state.gles_renderer.as_ref(),
            &state.render_node_path,
        ) {
            cs.session.update_constraints(c);
        }
    }
    let node = &mut state.output_nodes[idx];
    node.frame_buffer = vec![0u8; (width.max(0) as usize) * (height.max(0) as usize) * 4];
    node.view_size = (width, height);
    node.target_seeded = false;
    if let Some(off) = new_offscreen.take() {
        node.offscreen_buffer = Some(off);
    }
    for n in state
        .output_nodes
        .iter_mut()
        .filter(|n| n.id == id || n.owner == Some(id))
    {
        if let Some(cap) = n.capture.as_mut() {
            cap.needs_full_render = true;
        }
    }
    if wayland::wm::active(state) {
        announce_scale_to_windows(state, id, &output);
    } else {
        configure_windows_for_mode(state, id, &output, width, height, scale);
    }
    // The layer surfaces (a desktop's wallpaper and panel) are laid out for the mode they were
    // mapped on; the arrangement sends each its new size, and the frame that follows is
    // rendered without waiting for a client to commit something.
    layer_map_for_output(&output).arrange();
    wayland::wm::mark_dirty(state);
    println!("[Wayland] Output {id} resized to {width}x{height} scale {scale:.2}.");
    crate::recorder::output_resized(id, width, height, scale);
    wayland::wm::outputs_changed(state);
    wayland::xwm::publish_workarea(state);
    true
}

/// The view every screen carries from the start, covering it: the display a
/// consumer gets without asking for a layout at all.
const DEFAULT_VIEW_ID: u32 = 1;

/// Add a view: a display over a rectangle of `owner`'s output.
///
/// A view renders and encodes on its own -- its own damage tracker, frame buffer, and
/// capture -- but publishes no `wl_output`, so the session sees one screen however many
/// displays the client is shown. That is what a window drag needs: the pointer grab it
/// runs under stays inside one surface across the whole desk, where separate screens
/// stop it at the edge of the one it began on.
fn create_view_on(
    state: &mut AppState,
    id: u32,
    owner: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> bool {
    if state.node_idx_for_id(id).is_some() || width <= 0 || height <= 0 || x < 0 || y < 0 {
        return false;
    }
    let Some(oidx) = state.node_idx_for_id(owner) else {
        return false;
    };
    if state.output_nodes[oidx].owner.is_some() {
        eprintln!("[Wayland] CreateView {id}: rejected, output {owner} is itself a view.");
        return false;
    }
    let output = state.output_nodes[oidx].output.clone();
    let scale = output.current_scale().fractional_scale();
    let Some(mode) = output.current_mode() else {
        return false;
    };
    if x + width > mode.size.w || y + height > mode.size.h {
        eprintln!(
            "[Wayland] CreateView {id}: rejected, {width}x{height}+{x}+{y} leaves output \
             {owner}'s {}x{}.",
            mode.size.w, mode.size.h
        );
        return false;
    }
    let mut offscreen = None;
    if state.use_gpu {
        let Some(gbm) = state.gbm_device.as_mut() else {
            return false;
        };
        match alloc_render_target(gbm, width as u32, height as u32, GbmFormat::Argb8888) {
            Ok(bo) => {
                let dmabuf = create_dmabuf_from_bo(&bo);
                offscreen = Some((bo, dmabuf));
            }
            Err(e) => {
                eprintln!(
                    "[Wayland] CreateView {id}: GBM allocation {width}x{height} failed ({e:?})."
                );
                return false;
            }
        }
    }
    let pos = state.output_nodes[oidx].pos;
    let origin = (pos.0 + x, pos.1 + y);
    // Static rather than tied to the output: the tracker follows the view's rectangle,
    // not the whole screen the view is cut from.
    let damage_tracker = OutputDamageTracker::new((width, height), scale, Transform::Normal);
    println!("[Wayland] View {id} created over output {owner}: {width}x{height} @ ({x}, {y}).");
    state.output_nodes.push(wayland::frontend::OutputNode {
        id,
        output,
        global: None,
        owner: Some(owner),
        view_size: (width, height),
        view_scale: 0.0,
        pos: origin,
        damage_tracker,
        content_tracker: None,
        frame_buffer: vec![0u8; (width.max(0) as usize) * (height.max(0) as usize) * 4],
        offscreen_buffer: offscreen,
        overlay_state: OverlayState::default(),
        capture: None,
        frame_seq: 0,
        target_seeded: false,
        content_hold_until: None,
    });
    crate::recorder::output_created(id, true);
    true
}

/// Startup inputs for the compositor thread: its two calloop channels, the sender it hands
/// to computer-use, the initial geometry, and the GPU / cursor policy.
pub(crate) struct WaylandThreadConfig {
    pub(crate) command_rx: smithay::reexports::calloop::channel::Channel<ThreadCommand>,
    pub(crate) wake_rx: smithay::reexports::calloop::channel::Channel<()>,
    pub(crate) wake_tx: smithay::reexports::calloop::channel::Sender<()>,
    pub(crate) command_tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    pub(crate) initial_width: i32,
    pub(crate) initial_height: i32,
    pub(crate) explicit_dri_node: String,
    pub(crate) auto_gpu_selected: bool,
    pub(crate) cursor_size: i32,
    pub(crate) pointer_share: Arc<crate::wayland::frontend::PointerShare>,
    pub(crate) host_clipboard: Arc<crate::wayland::mutterclip::HostSlot>,
    /// The socket to listen on, the first free from `wayland-1` where `None` or taken.
    pub(crate) socket_name: Option<String>,
}

/// The library smithay opens for its EGL calls, by the name it opens it by.
const EGL_LIBRARY: &str = "libEGL.so.1";

/// Whether [`EGL_LIBRARY`] opens. It is opened once and kept open, so smithay's own open of it
/// finds it loaded.
fn egl_library() -> Result<(), String> {
    static LIBRARY: OnceLock<Result<libloading::Library, String>> = OnceLock::new();
    LIBRARY
        // SAFETY: libEGL's initializers are the ones smithay runs when it opens the library.
        .get_or_init(|| {
            unsafe { libloading::Library::new(EGL_LIBRARY) }.map_err(|e| {
                match std::error::Error::source(&e) {
                    Some(why) => format!("{e}: {why}"),
                    None => e.to_string(),
                }
            })
        })
        .as_ref()
        .map(|_| ())
        .map_err(|e| format!("{EGL_LIBRARY} is not available: {e}"))
}

/// An EGL display on `native`, or an error where libEGL is not installed.
///
/// smithay opens libEGL the first time any of its EGL calls runs and panics where the library
/// is missing. Every EGL display is made here, after [`egl_library`] has opened it, so a host
/// without libEGL gets an error its GPU path declines on, as for any other EGL failure.
/// `clippy.toml` holds the crate to this function and keeps smithay's EGL entry points out.
pub(crate) fn egl_display<N>(native: N) -> Result<EGLDisplay, String>
where
    N: smithay::backend::egl::native::EGLNativeDisplay + 'static,
{
    egl_library()?;
    // SAFETY: the EGL displays made outside smithay (the GPU probe's, on EGL devices and X11)
    // are on other native displays than the GBM devices smithay's are, so terminating one of
    // them never ends a display smithay tracks.
    #[allow(clippy::disallowed_methods)]
    unsafe { EGLDisplay::new(native) }.map_err(|e| format!("{e}"))
}

/// Bring the hardware renderer up on a DRM render node: the GBM device, the EGL display and
/// context it backs, the GLES renderer, and the allocator the render targets come from.
///
/// The compositor and [`probe_wayland_gpu`] share this so the probe's answer is the
/// compositor's own. Errors name the step that failed, which is all a caller can act on.
pub(crate) fn gpu_render_init(
    device_path: &std::path::Path,
) -> Result<(RawGbmDevice<File>, GlesRenderer), String> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(device_path)
        .map_err(|e| format!("Failed to open render device: {}", e))?;
    let file_for_alloc = file
        .try_clone()
        .map_err(|e| format!("Failed to clone file for GBM Allocator: {}", e))?;
    let gbm_allocator =
        RawGbmDevice::new(file_for_alloc).map_err(|_| "Failed to create Raw GBM Device")?;
    let gbm = GbmDevice::new(file).map_err(|_| "Failed to create GBM device")?;
    let egl = egl_display(gbm).map_err(|e| format!("Failed to create EGL display: {e}"))?;
    let context = EGLContext::new(&egl).map_err(|_| "Failed to create EGL context")?;
    let renderer =
        unsafe { GlesRenderer::new(context) }.map_err(|_| "Failed to init GlesRenderer")?;
    Ok((gbm_allocator, renderer))
}

/// What the compositor renders with on a GPU, all of it brought up before any client hears of
/// the GPU (`gpu_bring_up`).
pub(crate) struct GpuBringUp {
    gbm: RawGbmDevice<File>,
    renderer: GlesRenderer,
    formats: Vec<smithay::backend::allocator::Format>,
    node: DrmNode,
    target: (BufferObject<()>, Dmabuf),
}

/// The GL renderer on `device_path`, the dmabuf formats it imports, and its offscreen render
/// target at `width` by `height`. It touches no Wayland global: the caller advertises the GPU
/// only once this succeeded, since a dmabuf global left behind by a failed start (a render node
/// whose EGL comes up but whose allocator refuses the target, as on a virtual GPU) offered the
/// GL renderer's formats to a compositor rendering in Pixman, which refused every buffer, and a
/// nested kwin_wayland died of the protocol error.
fn gpu_bring_up(
    device_path: &std::path::Path,
    width: u32,
    height: u32,
) -> Result<GpuBringUp, String> {
    let (gbm, renderer) = gpu_render_init(device_path)?;
    let formats = Bind::<Dmabuf>::supported_formats(&renderer)
        .ok_or("Failed to query formats")?
        .into_iter()
        .collect::<Vec<_>>();
    let node = DrmNode::from_path(device_path).map_err(|_| "Failed to create DrmNode")?;
    let bo = alloc_render_target(&gbm, width, height, GbmFormat::Argb8888)
        .map_err(|_| "Failed to allocate GBM buffer")?;
    let dmabuf = create_dmabuf_from_bo(&bo);
    Ok(GpuBringUp {
        gbm,
        renderer,
        formats,
        node,
        target: (bo, dmabuf),
    })
}

/// `GL_RENDERER` of a live renderer — the driver that actually answered, which is the only
/// thing that separates a GPU from Mesa's software fallback on the same node. Empty when the
/// context cannot be made current or the string is unavailable.
pub(crate) fn gl_renderer_name(renderer: &mut GlesRenderer) -> String {
    renderer
        .with_context(|gl| unsafe {
            let ptr = gl.GetString(smithay::backend::renderer::gles::ffi::RENDERER);
            if ptr.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(ptr as *const std::ffi::c_char)
                    .to_string_lossy()
                    .into_owned()
            }
        })
        .unwrap_or_default()
}

/// The name the GL driver gives the GPU behind render node `node_index`, asked once per node
/// and remembered: what a VA-API session, which names no device, is reported to run on.
/// Empty where no GL context comes up on the node.
pub(crate) fn node_gpu_name(node_index: i32) -> String {
    static NAMES: OnceLock<Mutex<std::collections::HashMap<i32, String>>> = OnceLock::new();
    let mut names = NAMES.get_or_init(Default::default).lock().unwrap();
    names
        .entry(node_index)
        .or_insert_with(|| {
            let path = render_node_path(node_index);
            gpu_render_init(std::path::Path::new(&path))
                .map(|(_gbm, mut renderer)| gl_renderer_name(&mut renderer))
                .unwrap_or_default()
        })
        .clone()
}

/// A GPU is exposed to this container or machine.
///
/// Only device nodes count. `/sys/class/drm` is the host's and lists cards a container may
/// have no access to, while `/dev` is the container's own; the NVIDIA character devices
/// answer for a driver stack that was given no DRM node at all.
pub(crate) fn gpu_exposed() -> bool {
    std::path::Path::new("/dev/nvidiactl").exists()
        || std::fs::read_dir("/dev/dri")
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("renderD") || name.starts_with("card")
            })
}

/// The main execution loop of the Wayland backend.
///
/// This function is the central nervous system of the backend. It runs on its own thread and owns
/// the entire lifecycle of the headless Wayland compositor:
///
/// 1. **Initialization**: builds the `calloop` event loop and the Wayland display, raises
///    libwayland's per-client buffer limit when the newer setter is available (resolved at runtime
///    so the module still loads against older libwayland), and brings up the rendering pipeline —
///    GBM/EGL hardware acceleration on the resolved DRM render node, falling back to software
///    rendering (Pixman) when no node is usable.
/// 2. **State management**: constructs and holds the `AppState` — the Wayland globals (compositor,
///    seat, SHM, shell, dmabuf, selections, and the rest) plus the output registry: the primary
///    virtual `HEADLESS-1` output at layout (0, 0), extended at runtime by CreateOutput with
///    additional outputs at their layout offsets, each `OutputNode` owning its damage tracker,
///    render targets, and (at most one) capture pipeline.
/// 3. **Event dispatch**:
///    - **Command channel**: control messages from the Python thread — per-display start/stop,
///      output lifecycle (create/destroy/list/move-window), input injection routed across the
///      output layout, keymap and clipboard operations, live rate / tunable changes, and the
///      computer-use queries.
///    - **Wayland socket**: accepts client connections and drives the compositor protocol.
/// 4. **StartCapture reconfigure** (per display): reprograms that output's mode / scale / refresh,
///    resizes its framebuffer and offscreen GBM buffer, and fullscreens the toplevels placed on
///    it. The encode device is resolved here: an operator's explicit `encode_node_index`
///    (-1 software, >= 0 a device) always wins, and only the unset `-2` sentinel is filled: from
///    the auto-picked render node, else the first one present. H.264 output masks the dimensions
///    even, because 4:2:0 needs even width and height.
/// 5. **Encode-path choice + render loop**: only a same-GPU GLES session encodes zero-copy on this
///    calloop thread, because the dmabuf and its EGL context are calloop-affine; every readback
///    flavor (the CPU path's H.264 and JPEG, Pixman, or a cross-GPU hardware encoder) builds its
///    encoders on that display's dedicated encode thread instead. A shared timer (paced at the
///    fastest active capture) renders each capturing output — its windows, popups, and layers made
///    output-local, the cursor only on the pointer's output — applies the shared paint-over /
///    recovery-IDR policy per display, and delivers each display's encoded stripes through its own
///    frame callback. The zero-copy encode waits the GL render fence first, so a hardware encoder
///    reading the dmabuf through CUDA/VA never maps a half-rasterized (torn) frame.
/// 6. **Thread lifecycle**: the Python frame callback runs on a dedicated delivery thread so its
///    GIL never stalls calloop input / control dispatch, and in readback mode the encoders run on
///    the `wl-encode` thread. On a restart or stop the encode thread is torn down before the
///    delivery thread — it feeds the delivery sender and must be gone first — and the retained
///    callbacks are dropped and gated by a process-shutdown flag so nothing fires into a finalizing
///    interpreter.
pub(crate) fn run_wayland_thread(cfg: WaylandThreadConfig) {
    let WaylandThreadConfig {
        command_rx,
        wake_rx,
        wake_tx,
        command_tx,
        initial_width,
        initial_height,
        explicit_dri_node,
        auto_gpu_selected,
        cursor_size,
        pointer_share,
        host_clipboard,
        socket_name,
    } = cfg;
    let width: i32 = if initial_width > 0 {
        initial_width
    } else {
        1024
    };
    let height: i32 = if initial_height > 0 {
        initial_height
    } else {
        768
    };

    let mut event_loop = match EventLoop::<AppState>::try_new() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[Wayland] compositor thread aborting: event loop init failed: {e}");
            return;
        }
    };
    let display: Display<AppState> = match Display::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[Wayland] compositor thread aborting: display init failed: {e}");
            return;
        }
    };
    let dh: DisplayHandle = display.handle();
    unsafe {
        if let Ok(lib) = libloading::Library::new("libwayland-server.so.0") {
            if let Ok(set_max) = lib.get::<unsafe extern "C" fn(*mut std::ffi::c_void, usize)>(
                b"wl_display_set_default_max_buffer_size\0",
            ) {
                set_max(
                    dh.backend_handle().display_ptr() as *mut std::ffi::c_void,
                    10 * 1024 * 1024,
                );
            }
            std::mem::forget(lib);
        }
    }

    let dri_node = explicit_dri_node;

    let mut use_gpu = !dri_node.is_empty();
    let render_node_path = dri_node.clone();

    let mut gles_renderer = None;
    let mut pixman_renderer = None;
    let mut offscreen_buffer: Option<(BufferObject<()>, Dmabuf)> = None;
    let mut dmabuf_global = None;
    let mut gbm_device_raw = None;
    let mut dmabuf_state = DmabufState::new();

    let mut gpu_success = false;
    if use_gpu {
        println!("[Wayland] Renderer: GL on {dri_node}.");
        let init_res = gpu_bring_up(std::path::Path::new(&dri_node), width as u32, height as u32)
            .map(|mut up| {
                if let Err(e) = up.renderer.bind_wl_display(&dh) {
                    crate::log::debug!(
                        "[Wayland] EGL did not bind to the Wayland display (optional): {:?}",
                        e
                    );
                }
                let feedback =
                    DmabufFeedbackBuilder::new(up.node.dev_id(), up.formats.clone()).build();
                dmabuf_global = Some(if let Ok(default_feedback) = feedback {
                    dmabuf_state
                        .create_global_with_default_feedback::<AppState>(&dh, &default_feedback)
                } else {
                    dmabuf_state.create_global::<AppState>(&dh, up.formats)
                });
                offscreen_buffer = Some(up.target);
                gbm_device_raw = Some(up.gbm);
                gles_renderer = Some(up.renderer);
            });

        match init_res {
            Ok(()) => {
                gpu_success = true;
                report::set_renderer(report::Renderer {
                    kind: "gl",
                    node: dri_node.clone(),
                    gpu: gles_renderer
                        .as_mut()
                        .map(gl_renderer_name)
                        .unwrap_or_default(),
                    reason: String::new(),
                });
            }
            Err(e) => {
                eprintln!(
                    "[Wayland] GPU renderer failed to initialize ({e}); rendering in software (Pixman)."
                );
                report::set_renderer(report::Renderer {
                    kind: "pixman",
                    node: String::new(),
                    gpu: String::new(),
                    reason: format!("the GPU renderer did not initialize on {dri_node}: {e}"),
                });
                use_gpu = false;
            }
        }
    }

    if !gpu_success {
        if dri_node.is_empty() {
            println!("[Wayland] Renderer: software (Pixman), no render node.");
            report::set_renderer(report::Renderer {
                kind: "pixman",
                node: String::new(),
                gpu: String::new(),
                reason: "no render node".to_string(),
            });
        }
        pixman_renderer = Some(PixmanRenderer::new().expect("Failed to init PixmanRenderer"));
        use_gpu = false;
    }

    let compositor_state = CompositorState::new_v6::<AppState>(&dh);
    let image_capture_source_state = ImageCaptureSourceState::new();
    let output_capture_source_state = OutputCaptureSourceState::new::<AppState>(&dh);
    let image_copy_capture_state = ImageCopyCaptureState::new::<AppState>(&dh);
    let fractional_scale_state = FractionalScaleManagerState::new::<AppState>(&dh);
    let shm_state = ShmState::new::<AppState>(&dh, vec![]);
    let output_state = OutputManagerState::new_with_xdg_output::<AppState>(&dh);
    let mut seat_state = SeatState::new();
    let shell_state = XdgShellState::new::<AppState>(&dh);
    let space = Space::default();
    let layer_shell_state = WlrLayerShellState::new::<AppState>(&dh);
    let keyboard_shortcuts_inhibit_state =
        smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState::new::<AppState>(
            &dh,
        );
    let data_device_state = DataDeviceState::new::<AppState>(&dh);
    let data_control_state = DataControlState::new::<AppState, _>(&dh, None, |_| true);
    let ext_data_control_state = ExtDataControlState::new::<AppState, _>(&dh, None, |_| true);
    let cursor_shape_state = CursorShapeManagerState::new::<AppState>(&dh);
    let tablet_manager_state =
        smithay::wayland::tablet_manager::TabletManagerState::new::<AppState>(&dh);
    let _vk_global = dh.create_global::<AppState, ZwpVirtualKeyboardManagerV1, _>(1, ());
    let pointer_warp_state = PointerWarpManager::new::<AppState>(&dh);
    let relative_pointer_state = RelativePointerManagerState::new::<AppState>(&dh);
    let pointer_constraints_state = PointerConstraintsState::new::<AppState>(&dh);

    let foreign_toplevel_list = ForeignToplevelListState::new::<AppState>(&dh);
    let xdg_decoration_state = XdgDecorationState::new::<AppState>(&dh);
    let single_pixel_buffer = SinglePixelBufferState::new::<AppState>(&dh);
    let viewporter_state = ViewporterState::new::<AppState>(&dh);
    let presentation_state = PresentationState::new::<AppState>(&dh, 1);
    let xdg_activation_state = XdgActivationState::new::<AppState>(&dh);
    let primary_selection_state = PrimarySelectionState::new::<AppState>(&dh);
    let popups = PopupManager::default();

    let mut seat = seat_state.new_wl_seat(&dh, "seat0");
    // Clients repeat a held key after 600 ms, the delay desktops default to: a remote key's
    // release can land a few hundred milliseconds late, and a shorter delay types it again.
    seat.add_keyboard(XkbConfig::default(), 600, 25)
        .expect("Failed to init keyboard");
    seat.add_pointer();

    let (host_frame_tx, host_frame_rx) = smithay::reexports::calloop::channel::channel::<usize>();

    let mut state = AppState {
        compositor_state,
        fractional_scale_state,
        viewporter_state,
        presentation_state,
        shm_state,
        single_pixel_buffer,
        dmabuf_state,
        dmabuf_global,
        ext_data_control_state,
        cursor_shape_state,
        tablet_manager_state,
        tablet: None,
        pens: Default::default(),
        image_capture_source_state,
        output_capture_source_state,
        image_copy_capture_state,
        copy_sessions: Vec::new(),
        output_state,
        seat_state,
        shell_state,
        layer_shell_state,
        space,
        data_device_state,
        data_control_state,
        dh: dh.clone(),
        seat,
        pointer_warp_state,
        relative_pointer_state,
        pointer_constraints_state,
        output_nodes: Vec::new(),
        pending_windows: Vec::new(),
        foreign_toplevel_list,
        keyboard_shortcuts_inhibit_state,
        xdg_decoration_state,
        xdg_activation_state,
        primary_selection_state,
        popups,
        gles_renderer,
        pixman_renderer,
        gbm_device: gbm_device_raw,
        settings: CaptureSettings {
            width,
            height,
            ..CaptureSettings::default()
        },
        cursor_callback_set: false,
        cursor_tx: wayland::cursor::spawn_cursor_worker(
            cursor_size,
            CaptureSettings::default().cursor_size_cap,
        ),
        clipboard_callback: None,
        pending_clipboard_read: None,
        clipboard_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        current_selection_mimes: Vec::new(),
        last_log_time: Instant::now(),
        start_time: Instant::now(),
        clock: Clock::new(),
        use_gpu,
        zero_copy_targets_refused: false,
        cursor_helper: Cursor::load(cursor_size),
        keymap_policy: wayland::keymap::KeymapPolicy::seat(),
        host: None,
        host_layout_pending: std::collections::HashMap::new(),
        host_size_late: std::collections::HashMap::new(),
        host_frame_tx,
        host_mode_refusals: std::collections::HashMap::new(),
        current_cursor_icon: None,
        cursor_surface_pending: false,
        cursor_buffer: None,
        dnd_icon: None,
        render_cursor_on_framebuffer: false,
        render_node_path,
        auto_gpu_selected,
        pending_screenshots: wayland::frontend::ScreenshotQueue::default(),
        screenshot_readbacks: ScreenshotReadbacks::default(),
        still_readbacks: ScreenshotReadbacks::of_stills(),
        command_rx: None,
        last_input_at: None,
        pointer_motion_at: None,
        pointer_share,
        host_clipboard,
        motion_applied: 0,
        input_interval: None,
        frame_idle_long: false,
        last_idle_service_at: None,
        capture_started: false,
        deliver_reaper: Vec::new(),
        encode_reaper: Vec::new(),
        zero_copy_reaper: Vec::new(),
        wm: None,
        foreign_toplevel: wayland::foreign_toplevel::ForeignToplevelState::new(&dh),
        workspace: wayland::workspace::WorkspaceState::new(&dh),
        text_input: wayland::text_input::TextInputState::new(&dh),
        xwm: wayland::xwm::XwmState::new(
            smithay::wayland::xwayland_shell::XWaylandShellState::new::<AppState>(&dh),
        ),
        loop_handle: event_loop.handle(),
        keyboard_focus: None,
    };
    // Seed the keymap policy with the seat's initial keymap so overlay binds splice onto
    // the exact text clients received.
    {
        let initial_keymap = if let Some(kb) = state.seat.get_keyboard() {
            kb.with_xkb_state(&mut state, |context| match context.xkb().lock() {
                Ok(guard) => {
                    let keymap = unsafe { guard.keymap() };
                    keymap.get_as_string(smithay::input::keyboard::xkb::KEYMAP_FORMAT_TEXT_V1)
                }
                Err(_) => String::new(),
            })
        } else {
            String::new()
        };
        state.keymap_policy.rebuild_base(initial_keymap);
    }

    let output = Output::new(
        "HEADLESS-1".into(),
        PhysicalProperties {
            size: (width, height).into(),
            subpixel: Subpixel::Unknown,
            make: "Pixelflux".into(),
            model: "Virtual".into(),
            serial_number: "001".into(),
        },
    );
    output.change_current_state(
        Some(OutputMode {
            size: (width, height).into(),
            refresh: 60_000,
        }),
        Some(Transform::Normal),
        Some(OutputScale::Fractional(1.0)),
        Some((0, 0).into()),
    );
    output.set_preferred(OutputMode {
        size: (width, height).into(),
        refresh: 60_000,
    });
    state.space.map_output(&output, (0, 0));
    let global = output.create_global::<AppState>(&dh);
    let damage_tracker = OutputDamageTracker::from_output(&output);
    state.output_nodes.push(wayland::frontend::OutputNode {
        id: 0,
        output,
        global: Some(global),
        owner: None,
        view_size: (width, height),
        view_scale: 0.0,
        pos: (0, 0),
        damage_tracker,
        content_tracker: None,
        frame_buffer: vec![0u8; (width.max(0) as usize) * (height.max(0) as usize) * 4],
        offscreen_buffer,
        overlay_state: OverlayState::default(),
        capture: None,
        frame_seq: 0,
        target_seeded: false,
        content_hold_until: None,
    });
    // The screen always carries one view covering it, so a consumer that asks for
    // nothing but a single display finds one there: the screen itself is never
    // captured, only the views cut from it are.
    create_view_on(&mut state, DEFAULT_VIEW_ID, 0, 0, 0, width, height);

    /// Apply every queued control command in FIFO order, and say whether any was input. Sends
    /// wake the loop through the
    /// separate wake channel, and the render tick ALSO drains before starting its work, so
    /// queued input is applied ahead of a long render/encode instead of waiting it out.
    /// Fold one pointer move into the smoothed spacing between moves, the cadence the client
    /// sends its motion at; a gap of more than a few frame periods is a pause and is clamped so
    /// the next moves read as paced again within a couple of them.
    fn note_pointer_motion(state: &mut AppState) {
        let now = Instant::now();
        if let Some(prev) = state.pointer_motion_at {
            let cap = frame_period(state.settings.display_rate()) * 4;
            let dt = now.saturating_duration_since(prev).min(cap);
            state.input_interval = Some(match state.input_interval {
                None => dt,
                Some(avg) => avg.mul_f64(0.875) + dt.mul_f64(0.125),
            });
        }
        state.pointer_motion_at = Some(now);
    }

    fn drain_thread_commands(state: &mut AppState) -> bool {
        let Some(rx) = state.command_rx.take() else {
            return false;
        };
        let mut had_input = false;
        while let Ok(cmd) = rx.try_recv() {
            had_input |= matches!(
                cmd,
                ThreadCommand::KeyboardKey { .. }
                    | ThreadCommand::KeyboardKeys { .. }
                    | ThreadCommand::TypeHostText { .. }
                    | ThreadCommand::PointerMotion { .. }
                    | ThreadCommand::PointerRelativeMotion { .. }
                    | ThreadCommand::PointerButton { .. }
                    | ThreadCommand::PointerAxis { .. }
                    | ThreadCommand::PointerScroll { .. }
                    | ThreadCommand::PointerScrollEnd
                    | ThreadCommand::Pen(_)
            );
            if matches!(
                cmd,
                ThreadCommand::PointerMotion { .. } | ThreadCommand::PointerRelativeMotion { .. }
            ) {
                note_pointer_motion(state);
            }
            handle_thread_command(state, cmd);
        }
        if had_input {
            state.last_input_at = Some(Instant::now());
        }
        state.command_rx = Some(rx);
        had_input
    }

    /// One idle-tick service pass for committed clients while nothing captures:
    /// frame callbacks unblock vsynced clients, requested presentation feedback
    /// is discarded (nothing presents), and the renderer's import cache is
    /// pruned since no render will do it. Shared by the frame timer's idle
    /// branch and the input wake handler, which must not let a fresh keypress
    /// wait out an already-armed long idle deadline.
    fn send_idle_frame_callbacks(state: &mut AppState) {
        let time = state.clock.now();
        for node in state.output_nodes.iter().filter(|n| n.owner.is_none()) {
            let mut feedback = OutputPresentationFeedback::new(&node.output);
            for window in state.space.elements_for_output(&node.output) {
                window.send_frame(&node.output, time, Some(Duration::ZERO), |_, _| {
                    Some(node.output.clone())
                });
                window.take_presentation_feedback(
                    &mut feedback,
                    |_, _| Some(node.output.clone()),
                    |_, _| wp_presentation_feedback::Kind::empty(),
                );
            }
            for layer in layer_map_for_output(&node.output).layers() {
                layer.send_frame(&node.output, time, Some(Duration::ZERO), |_, _| {
                    Some(node.output.clone())
                });
                layer.take_presentation_feedback(
                    &mut feedback,
                    |_, _| Some(node.output.clone()),
                    |_, _| wp_presentation_feedback::Kind::empty(),
                );
            }
            feedback.discarded();
        }
        if let Some(output) = state.primary_output() {
            send_cursor_frame(state, output, time);
        }
        if let Some(renderer) = state.gles_renderer.as_mut() {
            let _ = renderer.cleanup_texture_cache();
        }
    }

    /// A pen's sample: the seat's tablet takes it on that pen's own pen or eraser tool, made on
    /// its first sample, which come into and leave proximity as a physical tool would, so a
    /// toolkit sees a tablet device with its pressure, tilt and twist (Xwayland turns it into
    /// XInput tablet devices); a host session takes it on its uinput tablet. A client that bound
    /// no tablet gets the pen as the pointer instead, with the contact as the left button, and
    /// so does a host session without that tablet; the choice holds for a whole stroke. A gone
    /// pen's tools are removed.
    fn handle_pen(state: &mut AppState, s: PenSample) {
        use smithay::backend::input::{
            TabletToolCapabilities, TabletToolDescriptor, TabletToolType,
        };
        use smithay::input::tablet::{TabletDescriptor, TabletSeatTrait};
        if let Some(host) = state.host.as_ref().filter(|host| host.has_tablet()) {
            host.pen(&s);
            return;
        }
        let tablet_seat = state.seat.tablet_seat();
        let dh = state.dh.clone();
        let descriptor = |tool_type, end: u64| TabletToolDescriptor {
            tool_type,
            hardware_serial: (s.pen << 1) | end,
            hardware_id_wacom: 0,
            capabilities: TabletToolCapabilities::PRESSURE
                | TabletToolCapabilities::TILT
                | TabletToolCapabilities::ROTATION,
        };
        let mut pen = match state.pens.remove(&s.pen) {
            Some(pen) => pen,
            None if s.out => return,
            None => {
                let tablet = state
                    .tablet
                    .get_or_insert_with(|| {
                        tablet_seat.add_wp_tablet(
                            &dh,
                            &TabletDescriptor {
                                name: "Selkies pen".into(),
                                usb_id: None,
                                syspath: None,
                            },
                        )
                    })
                    .clone();
                let tip = tablet_seat.add_wp_tool(state, &dh, &descriptor(TabletToolType::Pen, 0));
                let eraser =
                    tablet_seat.add_wp_tool(state, &dh, &descriptor(TabletToolType::Eraser, 1));
                wayland::frontend::PenState::new(tablet, tip, eraser)
            }
        };
        pen_sample(state, &mut pen, s);
        if s.gone {
            tablet_seat.remove_tool(&descriptor(TabletToolType::Pen, 0));
            tablet_seat.remove_tool(&descriptor(TabletToolType::Eraser, 1));
        } else {
            state.pens.insert(s.pen, pen);
        }
    }

    fn pen_sample(state: &mut AppState, pen: &mut wayland::frontend::PenState, s: PenSample) {
        use smithay::backend::input::ButtonState;
        use smithay::input::tablet::tool::{
            AxisFrame as PenAxes, ButtonEvent as PenButton, DownEvent, MotionEvent as PenMotion,
            ProximityInEvent, ProximityOutEvent, UpEvent,
        };
        use smithay::wayland::seat::WaylandFocus;
        const BTN_LEFT: u32 = 0x110;
        const BARREL: [(u8, u32); 2] = [(1, 0x14b), (2, 0x14c)];
        let time = wayland_time();

        // The pen leaves: out of range, or turned over to its other end.
        if let Some(was_eraser) = pen.near.filter(|&e| s.out || e != s.eraser) {
            let serial = next_serial();
            if pen.as_pointer {
                if pen.contact {
                    handle_thread_command(
                        state,
                        ThreadCommand::PointerButton {
                            btn: BTN_LEFT,
                            state: 0,
                        },
                    );
                }
            } else {
                let tool = pen.tool(was_eraser);
                if pen.contact {
                    tool.up(state, &UpEvent { serial, time });
                }
                for (bit, button) in BARREL {
                    if pen.barrel & bit != 0 {
                        tool.button(
                            state,
                            &PenButton {
                                serial,
                                button,
                                state: ButtonState::Released,
                                time,
                            },
                        );
                    }
                }
                tool.proximity_out(state, &ProximityOutEvent { serial, time });
                tool.frame(state, time);
            }
            pen.rest();
        }
        if s.out {
            return;
        }

        let tool = pen.tool(s.eraser);
        let p = state.layout_physical_to_logical(s.x, s.y);
        let under = state.pointer_target_under(p);
        let focus = under.as_ref().and_then(|(target, loc)| {
            target
                .wl_surface()
                .map(|surface| (surface.into_owned(), *loc))
        });
        if !pen.contact {
            pen.as_pointer = state.host.is_some()
                || focus.as_ref().is_some_and(|(surface, _)| {
                    smithay::reexports::wayland_server::Resource::client(surface)
                        .is_none_or(|client| tool.client_tools(&client).next().is_none())
                });
        }
        if pen.as_pointer {
            pen.near = Some(s.eraser);
            handle_thread_command(
                state,
                ThreadCommand::PointerMotion {
                    x: s.x,
                    y: s.y,
                    motion: 0,
                },
            );
            if s.contact != pen.contact {
                handle_thread_command(
                    state,
                    ThreadCommand::PointerButton {
                        btn: BTN_LEFT,
                        state: u32::from(s.contact),
                    },
                );
                pen.contact = s.contact;
            }
            return;
        }

        // The window policy takes the tip as it takes the left button.
        let pressed = s.contact && !pen.contact;
        if pressed || (pen.contact && !s.contact) {
            let kind = crate::wm::PointerKind::Button {
                button: BTN_LEFT,
                pressed,
            };
            if wayland::wm::pointer(state, kind, p, wayland::wm::under_of(state, &under))
                == crate::wm::Verdict::Consumed
            {
                pen.contact = s.contact;
                return;
            }
        }
        let serial = next_serial();
        if pen.near.is_none() {
            tool.proximity_in(
                state,
                focus,
                pen.tablet.clone(),
                &ProximityInEvent {
                    location: p,
                    axis: None,
                    serial,
                    time,
                },
            );
            pen.near = Some(s.eraser);
        } else {
            tool.motion(
                state,
                focus,
                &PenMotion {
                    location: p,
                    serial,
                    time,
                },
            );
        }
        tool.axis(
            state,
            PenAxes::new()
                .pressure(s.pressure)
                .tilt(s.tilt.0, s.tilt.1)
                .rotation(s.twist),
        );
        if pressed {
            raise_and_focus(state, p, serial);
        }
        if s.contact != pen.contact {
            if s.contact {
                tool.down(state, &DownEvent { serial, time });
            } else {
                tool.up(state, &UpEvent { serial, time });
            }
            pen.contact = s.contact;
        }
        for (bit, button) in BARREL {
            if (s.barrel ^ pen.barrel) & bit != 0 {
                let pressed = if s.barrel & bit != 0 {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                tool.button(
                    state,
                    &PenButton {
                        serial,
                        button,
                        state: pressed,
                        time,
                    },
                );
            }
        }
        pen.barrel = s.barrel;
        tool.frame(state, time);
    }

    /// A press raises the window under `p` and gives it the keyboard, unless the window policy
    /// runs the session's windows.
    fn raise_and_focus(
        state: &mut AppState,
        p: Point<f64, Logical>,
        serial: smithay::utils::Serial,
    ) {
        if !wayland::wm::active(state)
            && let Some(window) = state.space.element_under(p).map(|(w, _)| w.clone())
        {
            state.space.raise_element(&window, true);
            if let Some(keyboard) = state.seat.get_keyboard() {
                keyboard.set_focus(state, Some(FocusTarget::Window(window)), serial);
            }
        }
    }

    fn handle_thread_command(state: &mut AppState, cmd: ThreadCommand) {
        match cmd {
            ThreadCommand::StartCapture {
                display_id,
                callback,
                settings,
            } => {
                start_capture_on_display(state, display_id, callback, *settings);
            }
            ThreadCommand::StopCapture { display_id } => {
                // Cursor and clipboard sinks deliberately SURVIVE StopCapture:
                // captures cycle on client disconnects and setting restarts, and a
                // copy or cursor change during that gap must still reach the consumer.
                // SHUTDOWN gates every use against a consumer that is gone.
                stop_capture_on_display(state, display_id);
            }
            ThreadCommand::CreateOutput {
                id,
                width,
                height,
                x,
                y,
                scale,
                reply,
            } => {
                let _ = reply.send(create_output_on(state, id, width, height, x, y, scale));
            }
            ThreadCommand::CreateView {
                id,
                owner,
                x,
                y,
                width,
                height,
                reply,
            } => {
                let _ = reply.send(create_view_on(state, id, owner, x, y, width, height));
            }
            ThreadCommand::ResizeOutput {
                id,
                width,
                height,
                scale,
                reply,
            } => {
                let _ = reply.send(resize_output_on(state, id, width, height, scale));
            }
            ThreadCommand::DestroyOutput { id, reply } => {
                let _ = reply.send(destroy_output_on(state, id));
            }
            ThreadCommand::OutputCapacity { reply } => {
                let _ = reply.send(state.host.as_ref().map_or(-1, |h| h.output_count() as i64));
            }
            ThreadCommand::RepositionOutput { id, x, y, reply } => {
                let _ = reply.send(reposition_output_on(state, id, x, y));
            }
            ThreadCommand::ListOutputs { reply } => {
                let list = state
                    .output_nodes
                    .iter()
                    .map(|n| {
                        // A view's size is its own rectangle, not the screen it is
                        // cut from, which is the size a caller lays displays out by.
                        let (w, h) = if n.owner.is_some() {
                            n.capture
                                .as_ref()
                                .map(|c| (c.settings.width, c.settings.height))
                                .unwrap_or(n.view_size)
                        } else {
                            n.output
                                .current_mode()
                                .map(|m| (m.size.w, m.size.h))
                                .unwrap_or((0, 0))
                        };
                        (
                            n.id,
                            n.pos.0,
                            n.pos.1,
                            w,
                            h,
                            n.output.current_scale().fractional_scale(),
                            n.capture.is_some(),
                        )
                    })
                    .collect();
                let _ = reply.send(list);
            }
            ThreadCommand::MoveWindowToOutput {
                window_id,
                output_id,
                reply,
            } => {
                let window = state
                    .space
                    .elements()
                    .find(|w| {
                        wayland::frontend::window_meta(w)
                            .map(|m| m.id == window_id)
                            .unwrap_or(false)
                    })
                    .cloned();
                let ok = match window {
                    Some(w) => state.place_window_on_output(&w, output_id),
                    None => false,
                };
                let _ = reply.send(ok);
            }
            ThreadCommand::DesktopView { reply } => {
                let _ = reply.send(wayland::wm::view(state));
            }
            ThreadCommand::WindowRequest { id, request, reply } => {
                let known = wayland::wm::rect_of(state, id).is_some();
                let _ = reply.send(known && wayland::wm::request(state, id, request));
            }
            ThreadCommand::DesktopMode { on, reply } => {
                let _ = reply.send(wayland::wm::desktop_mode(state, on));
            }
            ThreadCommand::ShownApart { on, reply } => {
                let _ = reply.send(wayland::wm::shown_apart(state, on));
            }
            ThreadCommand::ListWindows { reply } => {
                use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
                let mut list = Vec::new();
                for window in state.space.elements() {
                    let Some(meta) = wayland::frontend::window_meta(window) else {
                        continue;
                    };
                    let (title, app_id) = window
                        .toplevel()
                        .map(|tl| {
                            with_states(tl.wl_surface(), |states| {
                                states
                                    .data_map
                                    .get::<XdgToplevelSurfaceData>()
                                    .map(|d| {
                                        let a = d.lock().unwrap();
                                        (
                                            a.title.clone().unwrap_or_default(),
                                            a.app_id.clone().unwrap_or_default(),
                                        )
                                    })
                                    .unwrap_or_default()
                            })
                        })
                        .unwrap_or_default();
                    list.push((
                        meta.id,
                        title,
                        app_id,
                        meta.output.load(Ordering::Relaxed),
                        meta.parked.load(Ordering::Relaxed),
                    ));
                }
                let _ = reply.send(list);
            }
            ThreadCommand::InstallWindowPolicy(policy) => {
                wayland::wm::install(state, policy);
            }
            ThreadCommand::StartXwayland { notify } => {
                let handle = state.loop_handle.clone();
                wayland::xwm::start(state, handle, notify);
            }
            ThreadCommand::SetClipboardCallback(cb) => {
                state.clipboard_callback = Some(cb);
                // Re-stage a read of the CURRENT selection so a copy made before this
                // callback was (re)armed is delivered rather than lost; the post-dispatch
                // drain performs the read. An empty or compositor-owned selection stages
                // nothing, since there is no copy to deliver.
                state.pending_clipboard_read = (!state.current_selection_mimes.is_empty())
                    .then(|| state.current_selection_mimes.clone());
            }
            ThreadCommand::SetClipboard { entries } => {
                // Every text alias is offered once, for the first text entry.
                let mut mimes: Vec<String> = Vec::new();
                for (mime, _) in &entries {
                    if !mime.starts_with("text/plain") {
                        mimes.push(mime.clone());
                    } else if !mimes.iter().any(|m| m == "TEXT") {
                        mimes.extend(
                            [
                                "text/plain;charset=utf-8",
                                "UTF8_STRING",
                                "text/plain",
                                "STRING",
                                "TEXT",
                            ]
                            .iter()
                            .map(|s| s.to_string()),
                        );
                    }
                }
                let payload = std::sync::Arc::new(entries);
                smithay::wayland::selection::data_device::set_data_device_selection(
                    &state.dh,
                    &state.seat,
                    mimes.clone(),
                    payload.clone(),
                );
                // Middle-click parity with the X11 clipboard bridge: the same
                // offer backs the primary selection too.
                smithay::wayland::selection::primary_selection::set_primary_selection(
                    &state.dh,
                    &state.seat,
                    mimes.clone(),
                    payload,
                );
                let clipboard = smithay::wayland::selection::SelectionTarget::Clipboard;
                let primary = smithay::wayland::selection::SelectionTarget::Primary;
                crate::wayland::xwm::announce_selection(state, clipboard, Some(mimes.clone()));
                crate::wayland::xwm::announce_selection(state, primary, Some(mimes));
                // The selection is compositor-owned now; a later SetClipboardCallback
                // must not try to re-read a client source that no longer holds it.
                state.current_selection_mimes.clear();
            }
            ThreadCommand::SetCursorCallback(cb) => {
                state.cursor_callback_set = cb.is_some();
                let _ = state.cursor_tx.send(CursorJob::SetCallback(cb));
                if state.cursor_callback_set {
                    // With no client cursor yet the default theme sprite stands in, the
                    // same one the render path draws for None, so a consumer registering
                    // before the first client cursor event still sees a pointer.
                    let icon = state
                        .current_cursor_icon
                        .clone()
                        .unwrap_or(CursorImageStatus::Named(Default::default()));
                    state.send_cursor_image(&icon);
                }
            }
            ThreadCommand::KeyboardKeys { events } => {
                for (scancode, key_state_val) in events {
                    if let Some(host) = state.host.as_ref() {
                        host.key(scancode, key_state_val > 0);
                        continue;
                    }
                    let key_state = if key_state_val > 0 {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    let serial = next_serial();
                    let time = wayland_time();
                    if let Some(keyboard) = state.seat.get_keyboard() {
                        let pressed = key_state == KeyState::Pressed;
                        keyboard.input(
                            state,
                            Keycode::new(scancode),
                            key_state,
                            serial,
                            time,
                            |state, _, handle| wayland::wm::key_filter(state, handle, pressed),
                        );
                    }
                }
            }
            ThreadCommand::KeyboardKey {
                scancode,
                state: key_state_val,
            } => {
                if let Some(host) = state.host.as_ref() {
                    host.key(scancode, key_state_val > 0);
                    return;
                }
                let key_state = if key_state_val > 0 {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                let serial = next_serial();
                let time = wayland_time();
                if let Some(keyboard) = state.seat.get_keyboard() {
                    let pressed = key_state == KeyState::Pressed;
                    keyboard.input(
                        state,
                        Keycode::new(scancode),
                        key_state,
                        serial,
                        time,
                        |state, _, handle| wayland::wm::key_filter(state, handle, pressed),
                    );
                }
            }
            ThreadCommand::SetKeymapString(text) => {
                // rebuild_base rejects a string that will not compile without touching
                // the policy, so the seat keymap survives a bad one either way.
                if state.keymap_policy.rebuild_base(text) {
                    state.apply_keymap_policy();
                } else {
                    eprintln!(
                        "[Wayland] set_keymap_string: keymap failed to compile; keeping current keymap."
                    );
                }
            }
            ThreadCommand::SetXkbLayout {
                rules,
                model,
                layout,
                variant,
                options,
                reply,
            } => {
                match crate::wayland::keymap::compile_rmlvo(
                    &rules, &model, &layout, &variant, &options,
                ) {
                    Some(text) => {
                        state.keymap_policy.rebuild_base(text);
                        state.apply_keymap_policy();
                        let _ = reply.send(true);
                    }
                    None => {
                        eprintln!(
                            "[Wayland] set_xkb_layout: RMLVO ({rules:?}, {model:?}, {layout:?}, {variant:?}, {options:?}) failed to compile."
                        );
                        let _ = reply.send(false);
                    }
                }
            }
            ThreadCommand::BindKeysyms { keysyms, reply } => {
                // A host reads the keys through its own keymap, where nothing is bound.
                let on_host = state.host.as_ref().and_then(|h| h.place_keysyms(&keysyms));
                let _ = reply.send(on_host.unwrap_or_else(|| state.bind_keysyms(&keysyms)));
            }
            ThreadCommand::SetKeymapOverlay { binds } => {
                if state.keymap_policy.has_base() {
                    state.keymap_policy.set_manual_overlay(&binds);
                    state.apply_keymap_policy();
                } else {
                    eprintln!("[Wayland] set_keymap_overlay: no base keymap to splice onto.");
                }
            }
            ThreadCommand::GetKeyboardState { reply } => {
                let (pressed, mods) = state
                    .seat
                    .get_keyboard()
                    .map(|kb| {
                        let pressed: Vec<u32> = kb.pressed_keys().iter().map(|c| c.raw()).collect();
                        let m = kb.modifier_state();
                        let mask = u32::from(m.ctrl)
                            | u32::from(m.shift) << 1
                            | u32::from(m.alt) << 2
                            | u32::from(m.logo) << 3
                            | u32::from(m.caps_lock) << 4
                            | u32::from(m.num_lock) << 5
                            | u32::from(m.iso_level3_shift) << 6
                            | u32::from(m.iso_level5_shift) << 7;
                        (pressed, mask)
                    })
                    .unwrap_or_default();
                let _ = reply.send((pressed, mods));
            }
            ThreadCommand::SyncSeat { reply } => {
                let _ = state.dh.flush_clients();
                let _ = reply.send(());
            }
            ThreadCommand::GetSeatKeymap { reply } => {
                let keymap = match state.host.as_ref().and_then(|h| h.key_keymap()) {
                    Some(host) => host,
                    None => crate::wayland::keymap::SeatKeymap {
                        text: seat_keymap_text(state),
                        layout: 0,
                        host: false,
                    },
                };
                let _ = reply.send(keymap);
            }
            ThreadCommand::TypeHostText { text, reply } => {
                let typed = state.host.as_ref().is_some_and(|h| h.type_text(&text));
                let _ = reply.send(typed);
            }
            ThreadCommand::Barrier { reply } => {
                // The shutdown path fences on this after its StopCaptures:
                // joining the reaped threads before acknowledging means
                // nothing that can attach to Python survives past the
                // fence, so the interpreter never finalizes under a live
                // callback. Bounded — discard flags are up and senders
                // dropped, so each chain exits after at most its
                // in-flight callback.
                for join in state.encode_reaper.drain(..) {
                    let _ = join.join();
                }
                for join in state.deliver_reaper.drain(..) {
                    let _ = join.join();
                }
                reap_zero_copy(&mut state.zero_copy_reaper);
                let _ = reply.send(());
            }
            ThreadCommand::GetXkbKeymap { reply } => {
                let _ = reply.send(seat_keymap_text(state));
            }
            ThreadCommand::PointerMotion { x, y, motion } => {
                state.motion_applied = state.motion_applied.max(motion);
                if let Some(host) = state.host.as_ref() {
                    crate::wayland::pwcapture::note_host_motion(motion);
                    host.pointer_motion_abs(x, y);
                    return;
                }
                let serial = next_serial();
                let time = wayland_time();
                // (x, y) are physical union-layout coordinates: each output occupies
                // the physical rectangle at its layout offset, and the point maps
                // through the CONTAINING output's scale (clamped into the nearest
                // output when outside all of them).
                let p = state.layout_physical_to_logical(x, y);

                if let Some(pointer) = state.seat.get_pointer() {
                    let p = if wayland::wm::active(state) {
                        state.confined(&pointer, p)
                    } else {
                        p
                    };
                    let under = state.pointer_target_under(p);
                    if wayland::wm::pointer(
                        state,
                        crate::wm::PointerKind::Motion,
                        p,
                        wayland::wm::under_of(state, &under),
                    ) == crate::wm::Verdict::Consumed
                    {
                        return;
                    }

                    // A client reads a repeated position between a press and its release as a
                    // drag, so under the policy, whose seat Xwayland meets directly, a motion
                    // that moves nothing is dropped, as a nested wlroots session drops it. Under
                    // a grab an X11 window holds that is so whatever lies under the pointer: a
                    // menu mapped under a press would otherwise be handed a motion before the
                    // release, which a GTK 2 menu takes as the pointer moving onto it, so the
                    // release chooses the item under the pointer. A Wayland popup's or a drag's
                    // grab still takes it, its focus following what lies under the pointer.
                    if wayland::wm::active(state)
                        && pointer.current_location() == p
                        && (pointer.current_focus() == under.as_ref().map(|(t, _)| t.clone())
                            || (pointer.is_grabbed() && state.x11_holds_pointer(&pointer)))
                    {
                        return;
                    }
                    state.release_grab_across_screens(&pointer, &under, serial, time);
                    let focus_before = pointer.current_focus();
                    pointer.motion(
                        state,
                        under.clone(),
                        &MotionEvent {
                            location: p,
                            serial,
                            time,
                        },
                    );
                    // A nested wlroots session takes its cursor position from motion
                    // events alone, so the position the enter carried must be repeated
                    // or its cursor stays behind until the next move -- and a button
                    // landing first presses at that stale spot. Only repeat when focus
                    // actually changed: while a grab holds its target, a different
                    // surface passing under the pointer emits no enter.
                    if pointer.current_focus() != focus_before && pointer.current_focus().is_some()
                    {
                        pointer.motion(
                            state,
                            under.clone(),
                            &MotionEvent {
                                location: p,
                                serial: next_serial(),
                                time,
                            },
                        );
                    }
                    pointer.frame(state);
                    state.activate_constraint_under(&pointer, &under, p);
                }
            }
            ThreadCommand::PointerRelativeMotion { dx, dy, motion } => {
                state.motion_applied = state.motion_applied.max(motion);
                if let Some(host) = state.host.as_ref() {
                    crate::wayland::pwcapture::note_host_motion(motion);
                    host.pointer_motion_rel(dx, dy);
                    return;
                }
                // A nested KWin drops the delta the seat's relative_motion carries;
                // its fake-input device takes it instead, ahead of the seat's
                // absolute move below. KWin sets its pointer from that move rather
                // than adding to it, so the two agree when aligned, and a KWin that
                // moved its pointer on its own (a screen change) is realigned by the
                // next delta. The seat's relative_motion is then withheld, since a
                // KWin that did bind the seat's relative pointer would count it twice.
                let via_fake_input = crate::wayland::ficlient::pointer_motion_rel(dx, dy);
                let time = wayland_time();
                let serial = next_serial();

                if let Some(pointer) = state.seat.get_pointer() {
                    // A delta adds to where the policy last took the pointer while it takes
                    // it: under a client's grab (the press that starts a frame drag) the seat
                    // is not moved, and adding to the seat would start every delta of the
                    // drag from where it began.
                    let current_pos =
                        wayland::wm::judged_location(state, pointer.current_location());
                    let event = RelativeMotionEvent {
                        time,
                        delta: (dx, dy).into(),
                        delta_unaccel: (dx, dy).into(),
                    };
                    let resting = state
                        .space
                        .element_under(current_pos)
                        .map(|(window, loc)| (FocusTarget::Window(window.clone()), loc.to_f64()));
                    // A lock's holder is given the delta and nothing else: moved as well, it
                    // reads the move a second time off the position it is handed, and a game
                    // turns twice as far as the hand did.
                    if state.pointer_locked(&pointer, &resting, current_pos) {
                        if !via_fake_input {
                            pointer.relative_motion(state, resting, &event);
                        }
                        pointer.frame(state);
                        return;
                    }
                    let new_pos =
                        state.clamp_logical((current_pos.x + dx, current_pos.y + dy).into());

                    let under = state.pointer_target_under(new_pos);
                    if wayland::wm::pointer(
                        state,
                        crate::wm::PointerKind::Motion,
                        new_pos,
                        wayland::wm::under_of(state, &under),
                    ) == crate::wm::Verdict::Consumed
                    {
                        return;
                    }

                    state.release_grab_across_screens(&pointer, &under, serial, time);
                    let focus_before = pointer.current_focus();
                    pointer.motion(
                        state,
                        under.clone(),
                        &MotionEvent {
                            location: new_pos,
                            serial,
                            time,
                        },
                    );
                    // Same repeat as the absolute arm: an entered nested session
                    // learns the position only from a motion event.
                    if pointer.current_focus() != focus_before && pointer.current_focus().is_some()
                    {
                        pointer.motion(
                            state,
                            under.clone(),
                            &MotionEvent {
                                location: new_pos,
                                serial: next_serial(),
                                time,
                            },
                        );
                    }

                    if !via_fake_input {
                        pointer.relative_motion(state, under.clone(), &event);
                    }

                    pointer.frame(state);
                    state.activate_constraint_under(&pointer, &under, new_pos);
                }
            }
            ThreadCommand::PointerButton {
                btn,
                state: btn_state_val,
            } => {
                if let Some(host) = state.host.as_ref() {
                    host.pointer_button(btn, btn_state_val > 0);
                    return;
                }
                let serial = next_serial();
                let time = wayland_time();
                let button_state = if btn_state_val > 0 {
                    smithay::backend::input::ButtonState::Pressed
                } else {
                    smithay::backend::input::ButtonState::Released
                };

                state.refocus_pointer();
                if let Some(pointer) = state.seat.get_pointer() {
                    let pos = wayland::wm::judged_location(state, pointer.current_location());
                    let under = state.pointer_target_under(pos);
                    let kind = crate::wm::PointerKind::Button {
                        button: btn,
                        pressed: btn_state_val > 0,
                    };
                    if wayland::wm::pointer(state, kind, pos, wayland::wm::under_of(state, &under))
                        == crate::wm::Verdict::Consumed
                    {
                        return;
                    }
                    if button_state == smithay::backend::input::ButtonState::Pressed {
                        raise_and_focus(state, pos, serial);
                    }
                    let button = btn;
                    pointer.button(
                        state,
                        &ButtonEvent {
                            button,
                            state: button_state,
                            serial,
                            time,
                        },
                    );
                    pointer.frame(state);
                }
            }
            ThreadCommand::PointerAxis { x, y } => {
                if let Some(host) = state.host.as_ref() {
                    host.pointer_axis(x, y);
                    return;
                }
                let time = wayland_time();
                state.refocus_pointer();
                if let Some(pointer) = state.seat.get_pointer() {
                    let pos = wayland::wm::judged_location(state, pointer.current_location());
                    let under = state.pointer_target_under(pos);
                    let kind = crate::wm::PointerKind::Axis {
                        horizontal: x,
                        vertical: y,
                    };
                    if wayland::wm::pointer(state, kind, pos, wayland::wm::under_of(state, &under))
                        == crate::wm::Verdict::Consumed
                    {
                        return;
                    }
                    let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);

                    if x != 0.0 {
                        frame = frame
                            .value(Axis::Horizontal, x)
                            .v120(Axis::Horizontal, (x * SCROLL_V120_PER_UNIT) as i32);
                    }

                    if y != 0.0 {
                        frame = frame
                            .value(Axis::Vertical, y)
                            .v120(Axis::Vertical, (y * SCROLL_V120_PER_UNIT) as i32);
                    }

                    if x != 0.0 || y != 0.0 {
                        pointer.axis(state, frame);
                        pointer.frame(state);
                    }
                }
            }
            ThreadCommand::PointerScroll { dx, dy } => {
                if let Some(host) = state.host.as_ref() {
                    host.pointer_scroll(dx, dy);
                    return;
                }
                let time = wayland_time();
                state.refocus_pointer();
                if let Some(pointer) = state.seat.get_pointer()
                    && (dx != 0.0 || dy != 0.0)
                {
                    let pos = wayland::wm::judged_location(state, pointer.current_location());
                    let under = state.pointer_target_under(pos);
                    let kind = crate::wm::PointerKind::Axis {
                        horizontal: dx,
                        vertical: dy,
                    };
                    if wayland::wm::pointer(state, kind, pos, wayland::wm::under_of(state, &under))
                        == crate::wm::Verdict::Consumed
                    {
                        return;
                    }
                    let (_, _, scale) = state.layout_logical_to_physical_scaled(pos);
                    let scale = scale * wayland::FINGER_PX_PER_AXIS;
                    let mut frame = AxisFrame::new(time).source(AxisSource::Finger);
                    if dx != 0.0 {
                        frame = frame.value(Axis::Horizontal, dx / scale);
                    }
                    if dy != 0.0 {
                        frame = frame.value(Axis::Vertical, dy / scale);
                    }
                    pointer.axis(state, frame);
                    pointer.frame(state);
                }
            }
            ThreadCommand::PointerScrollEnd => {
                if let Some(host) = state.host.as_ref() {
                    host.pointer_scroll_end();
                    return;
                }
                let time = wayland_time();
                if let Some(pointer) = state.seat.get_pointer() {
                    let frame = AxisFrame::new(time)
                        .source(AxisSource::Finger)
                        .stop(Axis::Horizontal)
                        .stop(Axis::Vertical);
                    pointer.axis(state, frame);
                    pointer.frame(state);
                }
            }
            ThreadCommand::Pen(sample) => handle_pen(state, sample),
            ThreadCommand::UpdateCursorConfig {
                render_on_framebuffer,
            } => {
                state.render_cursor_on_framebuffer = render_on_framebuffer;
                if let Some(host) = state.host.as_ref() {
                    host.set_cursor_painting(render_on_framebuffer);
                }
            }
            ThreadCommand::SetCursorSize { size, reply } => {
                if size <= 0 {
                    let _ = reply.send(false);
                } else {
                    state.cursor_helper = Cursor::load(size);
                    let _ = state.cursor_tx.send(CursorJob::SetSize(size));
                    // The burned-in cursor changed size; force a repaint everywhere so
                    // a static screen doesn't keep showing the old sprite.
                    for node in state.output_nodes.iter_mut() {
                        if let Some(cap) = node.capture.as_mut() {
                            cap.needs_full_render = true;
                        }
                    }
                    let _ = reply.send(true);
                }
            }
            ThreadCommand::RequestIdr { display_id } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    cap.request_client_idr();
                }
            }
            ThreadCommand::RequestStill { display_id } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_ref()
                {
                    cap.encode_controls
                        .still_wanted
                        .store(true, Ordering::Relaxed);
                }
            }
            ThreadCommand::InvalidateReference {
                display_id,
                frame_id,
                withheld,
            } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    cap.invalidate_reference(frame_id, withheld);
                }
            }
            ThreadCommand::AcknowledgeReference {
                display_id,
                frame_id,
                held,
            } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    cap.acknowledge_reference(frame_id, held);
                }
            }
            ThreadCommand::UpdateLinkRate {
                display_id,
                link_kbps,
            } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    cap.settings.video_link_kbps = link_kbps;
                    cap.encode_controls
                        .link_kbps
                        .store(link_kbps, Ordering::Relaxed);
                    if display_id == 0 {
                        state.settings.video_link_kbps = link_kbps;
                    }
                }
            }
            ThreadCommand::UpdateDisplayRate { display_id, fps } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    cap.settings.display_fps = fps;
                    if display_id == 0 {
                        state.settings.display_fps = fps;
                    }
                }
                advertise_refresh(state, display_id);
            }
            ThreadCommand::UpdateRate {
                display_id,
                bitrate_kbps,
                vbv_multiplier,
                fps,
            } => {
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    if let Some(b) = bitrate_kbps {
                        if cap.settings.video_bitrate_kbps != b {
                            // A cleanup that ended at a lower rate runs again.
                            cap.host_refine_until =
                                Some(Instant::now() + Duration::from_secs_f64(HOST_REFINE_S));
                        }
                        cap.settings.video_bitrate_kbps = b;
                    }
                    if let Some(v) = vbv_multiplier {
                        cap.settings.video_vbv_multiplier = v;
                    }
                    if let Some(f) = fps
                        && f > 0.0
                    {
                        cap.settings.target_fps = f;
                        if let Some(host) = state.host.as_ref() {
                            host.set_fps(display_id, f);
                        }
                    }
                    let c = &cap.encode_controls;
                    c.bitrate_kbps
                        .store(cap.settings.video_bitrate_kbps, Ordering::Relaxed);
                    c.vbv_mult_milli.store(
                        (cap.settings.video_vbv_multiplier * 1000.0).round() as i32,
                        Ordering::Relaxed,
                    );
                    c.fps_bits.store(
                        cap.settings.target_fps.max(1.0).to_bits(),
                        Ordering::Relaxed,
                    );
                    c.rate_dirty.store(true, Ordering::Release);
                    if display_id == 0 {
                        state.settings.video_bitrate_kbps = cap.settings.video_bitrate_kbps;
                        state.settings.video_vbv_multiplier = cap.settings.video_vbv_multiplier;
                        state.settings.target_fps = cap.settings.target_fps;
                    }
                }
                advertise_refresh(state, display_id);
            }
            ThreadCommand::UpdateTunables {
                display_id,
                tunables: t,
            } => {
                state.render_cursor_on_framebuffer = t.capture_cursor;
                if let Some(host) = state.host.as_ref() {
                    host.set_cursor_painting(t.capture_cursor);
                }
                let _ = state
                    .cursor_tx
                    .send(CursorJob::SetSizeCap(t.cursor_size_cap));
                if display_id == 0 {
                    t.apply_to(&mut state.settings);
                }
                if let Some(idx) = state.node_idx_for_id(display_id)
                    && let Some(cap) = state.output_nodes[idx].capture.as_mut()
                {
                    t.apply_to(&mut cap.settings);
                    *cap.encode_controls.tunables.lock().unwrap() = Some(t);
                    cap.encode_controls
                        .tunables_dirty
                        .store(true, Ordering::Release);
                }
            }
            ThreadCommand::CuScreenshot {
                display_id,
                resp,
                canceled,
                deadline,
            } => {
                if state.node_idx_for_id(display_id).is_some() {
                    state.pending_screenshots.enqueue(
                        wayland::frontend::ScreenshotRequest {
                            display_id,
                            resp,
                            canceled,
                            deadline,
                        },
                        Instant::now(),
                    );
                } else {
                    let _ = resp.send(Err(format!("Unknown display: {display_id}")));
                }
            }
            ThreadCommand::CuCursorPosition { resp } => {
                let pos = state
                    .pointer_shown_at()
                    .unwrap_or_else(|| (0.0f64, 0.0f64).into());
                let _ = resp.send(state.layout_logical_to_physical(pos));
            }
            ThreadCommand::CuGetInfo { display_id, resp } => {
                // A host-capture start whose mode the host has not answered yet:
                // the read parks until it has (the reply then carries the size
                // actually captured), which is what makes it a barrier.
                match state.host_layout_pending.get_mut(&display_id) {
                    Some(p) => p.geometry_waiters.push(resp),
                    None => {
                        let _ = resp.send(realized_geometry(state, display_id));
                    }
                }
            }
        }
    }

    state.command_rx = Some(command_rx);
    event_loop
        .handle()
        .insert_source(wake_rx, |_, _, state| {
            let had_input = drain_thread_commands(state);
            if wayland::wm::tick_due(state, Instant::now()) {
                wayland::wm::tick(state, Instant::now());
            }
            // Input landing while the frame timer sits on its long idle
            // deadline must not wait it out: service the frame callbacks now
            // (at most at frame pace) so the app's echo repaint starts with
            // the keypress; the timer's own next fire re-arms the short pace.
            if state.frame_idle_long
                && state
                    .last_input_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(50))
                && state
                    .last_idle_service_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(16))
            {
                state.last_idle_service_at = Some(Instant::now());
                send_idle_frame_callbacks(state);
            }
            // Input may pull a capture's due frame forward to its own phase (see
            // FramePace). Not under host capture: a pull there would re-encode the frame
            // the host already delivered, so the host's own frames wake the render instead.
            if had_input
                && state.host.is_none()
                && state.output_nodes.iter().any(|n| n.capture.is_some())
            {
                // A capture whose period a frame already took shows the input when the next opens.
                for node in &mut state.output_nodes {
                    if let Some(cap) = node.capture.as_mut() {
                        cap.note_change();
                    }
                }
                state.space.refresh();
                render_pass(state, TickTrigger::Input);
            } else if !state.pending_screenshots.is_empty()
                && state.output_nodes.iter().all(|n| n.capture.is_none())
            {
                // With no active capture, serve the screenshot without the idle wait.
                // Active captures retain their frame cadence; input was drained above.
                state.space.refresh();
                render_pass(state, TickTrigger::Timer);
            }
        })
        .unwrap();

    event_loop
        .handle()
        .insert_source(host_frame_rx, |event, _, state| {
            // A host frame landed for one output, or the cursor its display paints changed:
            // its display renders now, at most at frame pace (FramePace), rather than on a
            // timer tick up to a period away. A wake the timer already served finds nothing
            // queued and does nothing.
            let smithay::reexports::calloop::channel::Event::Msg(index) = event else {
                return;
            };
            let Some(id) = state
                .host
                .as_ref()
                .filter(|h| h.has_queued_frame(index) || h.cursor_pending(index))
                .and_then(|h| h.display_for_output(index))
            else {
                return;
            };
            // A host frame landing in a period a frame already took waits for the next to open.
            crate::screen_change::global().note_change(id, None);
            if let Some(cap) = state
                .output_nodes
                .iter_mut()
                .find(|n| n.id == id)
                .and_then(|n| n.capture.as_mut())
            {
                cap.note_change();
            }
            state.space.refresh();
            render_display(state, id, TickTrigger::HostFrame);
            // One its window could not take and that the pacing holds for the next is taken as
            // content as it lands, so the host copies its next frame in time for the next window.
            let now = Instant::now();
            let host = state.host.as_ref();
            if let Some(cap) = state
                .output_nodes
                .iter_mut()
                .find(|n| n.id == id)
                .and_then(|n| n.capture.as_mut())
                && cap.change_pending
            {
                merge_held_host_frame(host, id, cap, now);
            }
        })
        .unwrap();

    let named = socket_name.as_deref().and_then(|name| {
        ListeningSocketSource::with_name(name)
            .inspect_err(|e| {
                eprintln!("[Wayland] Socket {name} could not be bound ({e}); listening on the first free one instead.")
            })
            .ok()
    });
    let source = match named.map_or_else(ListeningSocketSource::new_auto, Ok) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "[Wayland] compositor thread aborting: could not bind a wayland-N socket (XDG_RUNTIME_DIR unset/full?): {e}"
            );
            return;
        }
    };
    let socket_name = source.socket_name().to_string_lossy().into_owned();
    println!("[Wayland] Socket listening on: {:?}", socket_name);
    // Writing the process environment races any concurrent getenv, which is why
    // it is unsafe: nothing here can stop a thread already running from reading
    // it. This one write happens during compositor bring-up, before any capture
    // or encoder thread exists, and the value is what children of this process
    // and the backend probe below need to find the compositor.
    unsafe { std::env::set_var("WAYLAND_DISPLAY", &socket_name) };
    publish_socket_name(&socket_name);

    event_loop
        .handle()
        .insert_source(source, |client_stream, _, state| {
            if let Err(err) = state
                .dh
                .insert_client(client_stream, Arc::new(ClientState::default()))
            {
                eprintln!("Error adding wayland client: {:?}", err);
            }
        })
        .expect("Failed to init wayland socket source");

    let frame_timer: Dispatcher<'_, Timer, AppState> = Dispatcher::new(
        Timer::immediate(),
        move |_, _, state| {
            // Apply queued commands (input above all) BEFORE the render/encode work: a
            // command that raced the timer wakeup would otherwise wait out the whole tick.
            reap_dead_host(state);
            drain_thread_commands(state);
            reconcile_host_layouts(state);
            {
                let now = Instant::now();
                let handle = state.loop_handle.clone();
                wayland::xwm::maintain(state, &handle, now);
                if wayland::wm::tick_due(state, now) {
                    wayland::wm::tick(state, now);
                }
            }
            // Deliver and deferred encode threads of stopped captures are
            // joined only once they report finished (a plain atomic load), so
            // the tick never waits on one; whatever remains at shutdown, the
            // Barrier drain joins.
            let mut i = 0;
            while i < state.deliver_reaper.len() {
                if state.deliver_reaper[i].is_finished() {
                    let _ = state.deliver_reaper.swap_remove(i).join();
                } else {
                    i += 1;
                }
            }
            let mut i = 0;
            while i < state.encode_reaper.len() {
                if state.encode_reaper[i].is_finished() {
                    let _ = state.encode_reaper.swap_remove(i).join();
                } else {
                    i += 1;
                }
            }
            reap_zero_copy(&mut state.zero_copy_reaper);
            for readbacks in [&mut state.screenshot_readbacks, &mut state.still_readbacks] {
                if readbacks.has_idle(Instant::now())
                    && let Some(renderer) = state.gles_renderer.as_mut()
                {
                    let _ = renderer.with_context(|gl| readbacks.reap_idle(gl, Instant::now()));
                }
            }
            let loop_start_time = Instant::now();
            state.space.refresh();

            let now = Instant::now();
            let elapsed = now.duration_since(state.last_log_time).as_secs_f64();
            if elapsed >= 1.0 {
                // Memory is read here rather than per tick: it is reported, not acted on,
                // and /proc plus a /dev/shm walk have no place in the render path.
                let mut mem: Option<(usize, u64)> = None;
                for node in &state.output_nodes {
                    let Some(cap) = node.capture.as_ref() else {
                        continue;
                    };
                    let frames = cap.encode_stats.frames.swap(0, Ordering::Relaxed);
                    let stripes = cap.encode_stats.stripes.swap(0, Ordering::Relaxed);
                    if crate::log::debug_enabled() {
                        let actual_fps = f64::from(frames) / elapsed;
                        let stripes_per_sec = f64::from(stripes) / elapsed;
                        let mode_str = cap.encode_stats.desc.lock().unwrap().clone();
                        let n_stripes = cap.encode_stats.n_stripes.load(Ordering::Relaxed);
                        let (current_rss, shm_usage) = *mem.get_or_insert_with(|| {
                            (get_process_rss_bytes(), get_shm_usage_bytes())
                        });

                        println!(
                            "Display: {} Res: {}x{} Mode: {} Stripes: {} EncFPS: {:.2} EncStripes/s: {:.2} Mem: {}MB SHM: {}MB",
                            node.id,
                            cap.settings.width,
                            cap.settings.height,
                            mode_str,
                            n_stripes,
                            actual_fps,
                            stripes_per_sec,
                            current_rss / 1024 / 1024,
                            shm_usage / 1024 / 1024
                        );
                    }
                }
                state.last_log_time = now;
            }

            let any_capturing = state.output_nodes.iter().any(|n| n.capture.is_some());
            let any_copy_frame = state.copy_sessions.iter().any(|cs| cs.pending.is_some());
            state.pending_screenshots.prune(Instant::now());
            if !any_capturing && state.pending_screenshots.is_empty() && !any_copy_frame {
                // No render/encode work, but committed clients still need their
                // frame callbacks: a vsynced client (FIFO Vulkan present, games, a
                // nested compositor's own clients) otherwise blocks in its swap
                // until a viewer attaches — apps appear frozen whenever nobody is
                // watching.
                //
                // Slowly, though: at a viewing rate the clients draw at a viewing rate
                // too, and every frame they hand over is one that nothing renders,
                // encodes, or looks at. Unblocking them is the whole purpose here, and
                // that costs a callback every so often rather than sixty a second.
                state.last_idle_service_at = Some(Instant::now());
                send_idle_frame_callbacks(state);
                // A parked capture session is an attached consumer that may request a
                // frame at any moment: tick at frame pace so that request waits at most
                // one frame, not a quarter second. Input gets the same window: apps
                // pacing on frame callbacks see their echo promptly after a keypress,
                // or the idle rate alone turns typing into a 250ms stutter. The wake
                // handler covers the first keypress landing while the long deadline
                // is already armed.
                let post_input = state
                    .last_input_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
                let waiting = crate::screen_change::global().has_active_waiters();
                let idle = if !state.copy_sessions.is_empty() || post_input || waiting {
                    Duration::from_millis(16)
                } else {
                    IDLE_FRAME_INTERVAL
                };
                let idle = match wayland::wm::next_wake(state) {
                    Some(at) => idle.min(
                        at.saturating_duration_since(Instant::now())
                            .max(Duration::from_millis(1)),
                    ),
                    None => idle,
                };
                state.frame_idle_long = idle == IDLE_FRAME_INTERVAL;
                return TimeoutAction::ToDuration(idle);
            }
            state.frame_idle_long = false;

            answer_frame_callbacks(state);
            serve_changes(state);
            let pool_busy = render_pass(state, TickTrigger::Timer);
            answer_frame_callbacks(state);
            if pool_busy {
                return TimeoutAction::ToDuration(Duration::from_millis(1));
            }
            // The next fire is the earliest capture's due time, so a frame input pulled
            // forward carries the cadence with it; with no capture (a screenshot or a
            // capture client alone) the primary's rate paces from this tick's start.
            let now = Instant::now();
            let next_due = state
                .output_nodes
                .iter()
                .filter_map(|n| n.capture.as_ref())
                .map(|cap| cap.next_wake(capture_period(cap), now))
                .min()
                .unwrap_or(loop_start_time + frame_period(state.settings.display_rate()));
            let next_due = match wayland::wm::next_wake(state) {
                Some(at) => next_due.min(at),
                None => next_due,
            };
            let wait = next_due.saturating_duration_since(now);
            // A zero wait is a change no render could take yet (a busy encoder): retry shortly
            // rather than spin. Shorter waits stand, a boundary being a fraction of a millisecond
            // away at high frame rates.
            TimeoutAction::ToDuration(if wait.is_zero() {
                Duration::from_millis(1)
            } else {
                wait
            })
        },
    );
    let frame_timer_token = event_loop
        .handle()
        .register_dispatcher(frame_timer.clone())
        .expect("Failed to init capture timer");

    event_loop
        .handle()
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, _state| {
                // A single misbehaving client must not take the compositor (and every other
                // session) down with it.
                if let Err(e) = unsafe { display.get_mut().dispatch_clients(_state) } {
                    eprintln!("[Wayland] client dispatch error: {e:?}");
                }
                Ok(PostAction::Continue)
            },
        )
        .unwrap();

    crate::computer_use::register_wayland_backend(command_tx, wake_tx);
    #[cfg(feature = "computer-use-server")]
    crate::computer_use::server::spawn_cu_from_env();
    crate::wayland::ficlient::arm(crate::computer_use::app_wayland_socket_path());

    let ran = event_loop.run(None, &mut state, |state| {
        if std::mem::take(&mut state.capture_started) {
            frame_timer.as_source_mut().set_deadline(Instant::now());
            if let Err(e) = state.loop_handle.update(&frame_timer_token) {
                eprintln!("[Wayland] frame timer not brought forward for a starting capture: {e}");
            }
        }
        serve_changes(state);
        state.process_pending_clipboard_read();
        state.flush_pending_cursor();
        wayland::text_input::publish(state);
        if state.host.is_none()
            && let Some(at) = state.pointer_shown_at()
        {
            let (x, y, scale) = state.layout_logical_to_physical_scaled(at);
            state
                .pointer_share
                .publish(crate::wayland::frontend::PointerAt {
                    x,
                    y,
                    scale,
                    motion: state.motion_applied,
                });
        }
        let _ = state.dh.flush_clients();
    });
    if let Err(e) = ran {
        eprintln!("[Wayland] compositor event loop ended: {e}");
    }
}

#[cfg(test)]
mod gpu_bring_up_tests {
    use super::*;

    /// A render target the allocator refuses fails the bring-up, which holds no Wayland display
    /// and so cannot have advertised the GPU, and a size it takes comes up whole. Ignored by
    /// default: needs a render node (the first one).
    #[test]
    #[ignore]
    fn gpu_bring_up_fails_whole_on_a_target_the_allocator_refuses() {
        let index = first_render_node_index().expect("needs a render node");
        let node = render_node_path(index);
        let path = std::path::Path::new(&node);
        let err = gpu_bring_up(path, 0, 0)
            .err()
            .expect("an empty target is refused");
        assert_eq!(err, "Failed to allocate GBM buffer");
        let up = gpu_bring_up(path, 64, 64).expect("a 64x64 target is taken");
        assert!(!up.formats.is_empty());
        assert_eq!((up.target.0.width(), up.target.0.height()), (64, 64));
    }
}

#[cfg(test)]
mod layer_region_tests {
    use super::*;

    #[test]
    fn a_region_reads_no_more_than_its_surface() {
        let whole = Size::from((100, 50));
        let at = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
        assert!(region_reads_it_all(&[at(-5, -5, 200, 200)], whole));
        assert!(!region_reads_it_all(&[at(0, 0, 100, 49)], whole));
        assert!(!region_reads_it_all(
            &[at(90, 0, 100, 50), at(0, 40, 90, 50)],
            whole
        ));
        // Each leaves a row out, and is read for itself
        assert!(region_reads_it_all(
            &[at(0, 0, 100, 49), at(0, 1, 100, 49)],
            whole
        ));
        assert!(!region_reads_it_all(&[at(200, 0, 100, 50)], whole));
        let far = [at(i32::MAX, i32::MIN, i32::MAX, i32::MAX); 64];
        assert!(!region_reads_it_all(&far, whole));
    }
}

#[cfg(test)]
mod host_layout_tests {
    //! How the mode a host announced resolves for a capture configured at the requested
    //! size: that size, or no mode at all -> nothing to do; any other mode -> follow it,
    //! whatever the host answered about the request.
    use super::host_layout_resolution;

    #[test]
    fn the_capture_follows_the_mode_the_host_runs() {
        let want = (1920, 1080);
        // Running the requested size: converged.
        assert_eq!(host_layout_resolution(want, Some(want)), None);
        // No mode announced: nothing to follow, the request stands.
        assert_eq!(host_layout_resolution(want, None), None);
        // Running another mode: the capture follows the host. This covers a host that
        // refused the request and one that acknowledged it without applying it, which
        // reads identically here and is what keeps a fixed-mode host from renegotiating
        // with a resizing client forever.
        assert_eq!(
            host_layout_resolution(want, Some((2560, 1440))),
            Some((2560, 1440))
        );
        assert_eq!(
            host_layout_resolution(want, Some((1280, 720))),
            Some((1280, 720))
        );
    }
}

#[cfg(test)]
mod output_overlap_tests {
    //! Invariants of the output-placement intersection predicate: strict interior
    //! intersection (touching edges never overlap), containment and identity overlap,
    //! empty/negative rectangles never overlap, and extreme coordinates do not wrap.
    use super::rects_overlap;

    #[test]
    fn disjoint_rects_do_not_overlap() {
        assert!(!rects_overlap((0, 0, 100, 100), (200, 0, 100, 100)));
        assert!(!rects_overlap((0, 0, 100, 100), (0, 200, 100, 100)));
    }

    #[test]
    fn touching_edges_do_not_overlap() {
        // Right edge of a meets left edge of b, and bottom meets top.
        assert!(!rects_overlap((0, 0, 100, 100), (100, 0, 100, 100)));
        assert!(!rects_overlap((0, 0, 100, 100), (0, 100, 100, 100)));
        // Corner touch only.
        assert!(!rects_overlap((0, 0, 100, 100), (100, 100, 50, 50)));
    }

    #[test]
    fn one_pixel_intrusion_overlaps() {
        assert!(rects_overlap((0, 0, 100, 100), (99, 0, 100, 100)));
        assert!(rects_overlap((0, 0, 100, 100), (0, 99, 100, 100)));
    }

    #[test]
    fn containment_and_identity_overlap() {
        assert!(rects_overlap((0, 0, 100, 100), (25, 25, 10, 10)));
        assert!(rects_overlap((25, 25, 10, 10), (0, 0, 100, 100)));
        assert!(rects_overlap((5, 5, 50, 50), (5, 5, 50, 50)));
    }

    #[test]
    fn empty_or_negative_rects_never_overlap() {
        assert!(!rects_overlap((10, 10, 0, 50), (0, 0, 100, 100)));
        assert!(!rects_overlap((10, 10, 50, 0), (0, 0, 100, 100)));
        assert!(!rects_overlap((10, 10, -5, 5), (0, 0, 100, 100)));
        assert!(!rects_overlap((0, 0, 100, 100), (10, 10, 0, 0)));
    }

    #[test]
    fn negative_origins_overlap_correctly() {
        assert!(rects_overlap((-50, -50, 100, 100), (0, 0, 100, 100)));
        assert!(!rects_overlap((-100, -100, 100, 100), (0, 0, 100, 100)));
    }

    #[test]
    fn extreme_coordinates_do_not_wrap() {
        assert!(!rects_overlap(
            (i32::MAX - 10, 0, 10, 10),
            (i32::MIN, 0, 10, 10)
        ));
        assert!(rects_overlap(
            (i32::MAX - 10, 0, 10, 10),
            (i32::MAX - 5, 0, 10, 10)
        ));
    }
}

#[cfg(test)]
mod wl_frame_pool_tests {
    //! Invariants under test: try_begin is non-blocking and hands out a buffer ONLY while the
    //! publish slot is empty (so publish can never block the calloop); take blocks until a
    //! frame or shutdown; recycle/cancel return buffers for reuse; every published frame is
    //! observed exactly once and in order (the H.264 reference chain depends on it).
    use super::*;

    fn frame(id: usize, buf: Vec<u8>, n: u16) -> WlFrame {
        WlFrame {
            id,
            buf,
            source: None,
            scanout: false,
            shm: None,
            frame_id: n,
            damage: Vec::new(),
            stands: false,
            is_animated: false,
            captured_ns: 0,
            chop: None,
        }
    }

    #[test]
    fn begin_gated_on_slot_and_free_list() {
        let p = WlFramePool::new(2, 16);
        let (a, abuf) = p.try_begin().expect("first buffer");
        let (b, bbuf) = p.try_begin().expect("second buffer");
        assert_ne!(a, b);
        assert!(p.try_begin().is_none(), "free list exhausted");
        p.publish(frame(a, abuf, 0));
        p.cancel(b, bbuf);
        assert!(p.try_begin().is_none(), "slot occupied blocks begin");
        let f = p.take().expect("published frame");
        assert_eq!(f.frame_id, 0);
        p.recycle(f.id, f.buf);
        assert!(p.try_begin().is_some(), "drained slot re-enables begin");
    }

    #[test]
    fn frames_flow_in_order_and_buffers_recycle() {
        let p = Arc::new(WlFramePool::new(2, 4));
        let p2 = p.clone();
        let consumer = thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(f) = p2.take() {
                seen.push(f.frame_id);
                p2.recycle(f.id, f.buf);
            }
            seen
        });
        let mut published = 0u16;
        while published < 50 {
            if let Some((id, buf)) = p.try_begin() {
                p.publish(frame(id, buf, published));
                published += 1;
            } else {
                thread::sleep(Duration::from_micros(50));
            }
        }
        thread::sleep(Duration::from_millis(50));
        p.shutdown();
        let seen = consumer.join().unwrap();
        assert_eq!(seen, (0..50).collect::<Vec<u16>>(), "every frame, in order");
    }

    #[test]
    fn shutdown_unblocks_take() {
        let p = Arc::new(WlFramePool::new(1, 4));
        let p2 = p.clone();
        let t = thread::spawn(move || p2.take());
        thread::sleep(Duration::from_millis(30));
        p.shutdown();
        assert!(t.join().unwrap().is_none(), "take returns None on shutdown");
    }

    #[test]
    fn cancel_returns_buffer_for_reuse() {
        let p = WlFramePool::new(1, 8);
        let (id, buf) = p.try_begin().expect("buffer");
        assert!(p.try_begin().is_none());
        p.cancel(id, buf);
        assert!(p.try_begin().is_some(), "canceled reservation reusable");
    }
}

#[cfg(test)]
mod target_bind_fallback_tests {
    //! A zero-copy capture whose render targets the renderer refuses to bind publishes no
    //! frame, so its encode thread never fails and never gives the session up: the render
    //! tick counts the refusals and moves the capture to the readback path, whose frames
    //! still reach the consumer.
    use super::*;
    use crate::encoders::Codec;
    use smithay::backend::allocator::{Fourcc, Modifier, dmabuf::DmabufFlags};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    const W: i32 = 64;
    const H: i32 = 64;

    /// A render target over a memfd, as the ring's GBM targets are laid out.
    fn target() -> Dmabuf {
        let fd = crate::memfd_create(c"target", libc::MFD_CLOEXEC);
        assert!(fd >= 0, "memfd_create");
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        assert_eq!(
            unsafe { libc::ftruncate(fd.as_raw_fd(), libc::off_t::from(W * H * 4)) },
            0
        );
        let mut builder = Dmabuf::builder(
            (W, H),
            Fourcc::Argb8888,
            Modifier::Linear,
            DmabufFlags::empty(),
        );
        builder.add_plane(fd, 0, (W * 4) as u32);
        builder.build().unwrap()
    }

    /// A capture running a zero-copy session on two targets, the session's encode thread
    /// standing in for the hardware one: it drains the targets until the pool shuts down.
    fn zero_copy_capture(
        settings: CaptureSettings,
    ) -> (
        wayland::frontend::WlCapture,
        std::sync::mpsc::Receiver<Delivery>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Delivery>(4);
        let pool = Arc::new(WlFramePool::of(vec![target(), target()]));
        let drain = pool.clone();
        let encode_join = thread::spawn(move || {
            while let Some(f) = drain.take() {
                drain.recycle(f.id, f.buf);
            }
            None
        });
        let cap = wayland::frontend::WlCapture {
            settings,
            callback: None,
            zero_copy: Some(Arc::new(Mutex::new(None))),
            gpu_pool: Some(pool),
            gpu_ring: Vec::new(),
            host_still: None,
            host_inflight: Vec::new(),
            scanout_inflight: Vec::new(),
            direct: None,
            target_bind_refusals: 0,
            published: 0,
            host_retained_use: 0,
            recording_sink: None,
            deliver_tx: Some(tx),
            deliver_join: None,
            deliver_discard: None,
            encode_pool: None,
            encode_join: Some(encode_join),
            encode_controls: Arc::new(WlEncodeControls::new(None)),
            encode_stats: Arc::new(WlEncodeStats::new()),
            report: report::StreamReport::new("wayland"),
            pool_last_render: vec![0; WL_POOL_SURFACES],
            render_seq: 0,
            pool_content_gen: Vec::new(),
            content_gen: 0,
            frame_counter: 0,
            pending_force_idr: false,
            needs_full_render: true,
            client_redraw: false,
            pace: FramePace::windowed(),
            change_pending: false,
            pending_commits: Vec::new(),
            last_change: None,
            merge_hold: None,
            room_hold: None,
            host_merged: None,
            host_refine_until: None,
            callbacks_at: None,
            owed_callbacks: Vec::new(),
            commit_rhythm: Vec::new(),
            source: None,
        };
        (cap, rx)
    }

    /// The event loop goes on while the encode thread is busy with a stopped session, and
    /// drops the encoder itself once the thread is done with it.
    #[test]
    fn a_stopped_session_is_not_waited_for() {
        let (mut cap, _rx) = zero_copy_capture(CaptureSettings::default());
        let session = cap.zero_copy.clone().expect("a zero-copy session");
        let (held_tx, held) = std::sync::mpsc::channel();
        let (done, done_rx) = std::sync::mpsc::channel::<()>();
        let encode = thread::spawn(move || {
            let _encoding = session.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        held.recv().unwrap();

        let mut reaper = Vec::new();
        assert!(end_zero_copy(&mut cap, &mut reaper));
        assert!(cap.zero_copy.is_none() && cap.gpu_pool.is_none());
        assert_eq!(reaper.len(), 1, "waited for the frame in flight");
        reap_zero_copy(&mut reaper);
        assert_eq!(reaper.len(), 1, "it is still encoding");

        done.send(()).unwrap();
        encode.join().unwrap();
        reap_zero_copy(&mut reaper);
        assert!(reaper.is_empty(), "nobody holds it any more");
        teardown_capture(&mut cap);
    }

    /// A bound target clears the count, so only refusals in a row give the session up.
    #[test]
    fn only_refusals_in_a_row_give_the_targets_up() {
        let (mut cap, _rx) = zero_copy_capture(CaptureSettings::default());
        for _ in 1..HW_ERROR_RECOVERY_THRESHOLD {
            assert!(!note_target_bind(&mut cap, true));
        }
        assert!(!note_target_bind(&mut cap, false), "a bound target");
        for _ in 1..HW_ERROR_RECOVERY_THRESHOLD {
            assert!(!note_target_bind(&mut cap, true));
        }
        assert!(note_target_bind(&mut cap, true), "the threshold in a row");
        teardown_capture(&mut cap);
    }

    /// The next frame of a software session waits for the word of its consumers' paths, which is
    /// asked of the last frame coded, for `FRAME_ROOM_WAIT` at the most, and not at all for a key
    /// frame asked for or where nothing was coded in software.
    #[test]
    fn a_software_session_waits_for_room_for_its_next_frame() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let (mut cap, rx) = zero_copy_capture(CaptureSettings {
            width: W,
            height: H,
            codec: Codec::H264,
            use_cpu: true,
            frame_room: crate::FrameRoom::new(move |last| {
                log.lock().unwrap().push(last);
                false
            }),
            ..CaptureSettings::default()
        });
        let now = Instant::now();
        assert!(
            !cap.waits_for_room(cap.encode_controls.coded.get(0), false, now)
                && asked.lock().unwrap().is_empty()
        );
        assert!(demote_zero_copy_to_readback(
            &mut cap,
            &mut Vec::new(),
            987_654,
            "for the test"
        ));
        let pool = cap.encode_pool.clone().expect("a readback pool");
        assert_eq!(pool.ahead(|n| n), 0);
        let (id, buf) = pool.try_begin().expect("a free readback buffer");
        assert_eq!(pool.ahead(|n| n), 1);
        pool.publish(WlFrame {
            id,
            buf,
            source: None,
            scanout: false,
            shm: None,
            frame_id: 7,
            damage: vec![Rectangle::from_size((W, H).into())],
            stands: false,
            is_animated: false,
            captured_ns: 0,
            chop: None,
        });
        let Ok(Delivery::Frame(stripes)) = rx.recv_timeout(Duration::from_secs(20)) else {
            panic!("the readback encoder delivers the frame");
        };
        let coded = cap.encode_controls.coded.get(1);
        assert!(cap.waits_for_room(coded, false, now));
        let last = asked.lock().unwrap()[0];
        let bytes: usize = stripes.iter().map(|s| s.data.len()).sum();
        assert_eq!((last.frame_id, last.bytes, last.ahead), (7, bytes, 1));
        assert!(!cap.waits_for_room(coded, true, now), "a key frame");
        assert!(cap.waits_for_room(coded, false, now));
        assert!(!cap.waits_for_room(coded, false, now + crate::FRAME_ROOM_WAIT));
        let (_, encode) = teardown_capture(&mut cap);
        encode.expect("the readback encode thread").join().unwrap();
    }

    /// Refused targets move a video capture to the readback path, and a frame composited
    /// into the display's own target then comes out of the encoder.
    #[test]
    fn a_capture_whose_targets_are_refused_streams_read_back_frames() {
        let display_id = 987_653;
        let settings = CaptureSettings {
            width: W,
            height: H,
            codec: Codec::H264,
            use_cpu: true,
            target_fps: 30.0,
            ..CaptureSettings::default()
        };
        let (mut cap, rx) = zero_copy_capture(settings);
        let mut refusals = 0;
        while !note_target_bind(&mut cap, true) {
            refusals += 1;
        }
        assert_eq!(refusals + 1, HW_ERROR_RECOVERY_THRESHOLD);
        let mut reaper = Vec::new();
        assert!(demote_zero_copy_to_readback(
            &mut cap,
            &mut reaper,
            display_id,
            "the renderer cannot bind the zero-copy render targets"
        ));
        assert!(cap.gpu_pool.is_none() && cap.zero_copy.is_none());
        assert_eq!(cap.target_bind_refusals, 0);
        let info = cap.report.info();
        assert_eq!(info.capture, "readback");
        assert!(!info.zero_copy);
        assert_eq!(
            info.capture_reason,
            "the renderer cannot bind the zero-copy render targets"
        );
        assert!(
            !demote_zero_copy_to_readback(&mut cap, &mut reaper, display_id, "again"),
            "a readback capture has no session to give up"
        );

        let pool = cap.encode_pool.clone().expect("a readback pool");
        let (id, mut buf) = pool.try_begin().expect("a free readback buffer");
        for (i, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = [(i % 251) as u8, (i / 64) as u8, 0x80, 0xff];
        }
        pool.publish(WlFrame {
            id,
            buf,
            source: None,
            scanout: false,
            shm: None,
            frame_id: 0,
            damage: vec![Rectangle::from_size((W, H).into())],
            stands: false,
            is_animated: false,
            captured_ns: 0,
            chop: None,
        });
        let Ok(Delivery::Frame(stripes)) = rx.recv_timeout(Duration::from_secs(20)) else {
            panic!("the readback encoder delivers the frame");
        };
        assert!(!stripes.is_empty());
        assert!(stripes.iter().all(|s| s.codec == Codec::H264));
        assert!(stripes.iter().any(|s| !s.as_bytes().is_empty()));
        let (deliver, encode) = teardown_capture(&mut cap);
        assert!(deliver.is_none());
        encode.expect("the readback encode thread").join().unwrap();
    }
}

#[cfg(test)]
mod copied_target_tests {
    //! A target a capture client's copy was read from stays readable: for the screenshots and
    //! the stream's own readback, and for the next client's blit.
    use super::*;
    use smithay::backend::renderer::{Blit as _, Offscreen as _, TextureFilter, gles::GlesTexture};

    const W: i32 = 64;
    const H: i32 = 32;

    fn texture(renderer: &mut GlesRenderer, color: [f32; 4]) -> GlesTexture {
        let mut texture: GlesTexture = renderer
            .create_buffer(Fourcc::Abgr8888, (W, H).into())
            .expect("a texture");
        let mut target = renderer.bind(&mut texture).expect("a target");
        let mut frame = renderer
            .render(&mut target, (W, H).into(), Transform::Normal)
            .expect("a frame");
        let full = Rectangle::from_size((W, H).into());
        frame.clear(color.into(), &[full]).expect("a clear");
        let _ = frame.finish().expect("a finished frame");
        drop(target);
        texture
    }

    #[test]
    #[ignore = "needs a GPU's render node"]
    fn a_copied_target_is_read_and_blitted_again() {
        let node = std::env::var_os("PIXELFLUX_TEST_RENDER_NODE")
            .map_or_else(|| "/dev/dri/renderD128".into(), std::path::PathBuf::from);
        let (_gbm, mut renderer) = gpu_render_init(&node).expect("a renderer");
        let renderer = &mut renderer;
        let mut red = texture(renderer, [1.0, 0.0, 0.0, 1.0]);
        let mut blue = texture(renderer, [0.0, 0.0, 1.0, 1.0]);
        let mut red = renderer.bind(&mut red).expect("the source");
        let mut blue = renderer.bind(&mut blue).expect("the client's buffer");
        let mut pixels = vec![0; (W * H * 4) as usize];
        let is_red = |pixels: &[u8]| pixels.chunks(4).all(|p| p == [255, 0, 0, 255]);

        // As a client's copy through smithay alone leaves it
        let region = Rectangle::from_size((W, H).into());
        renderer
            .copy_framebuffer(&red, region, Fourcc::Abgr8888)
            .expect("a copy");
        assert_eq!(
            read_back_rgba_result(renderer, &mut red, W, H, &mut pixels, true),
            Ok(())
        );
        assert!(is_red(&pixels), "the readback after a copy");

        copy_target(renderer, &red, region, Fourcc::Abgr8888).expect("a copy");
        let full = Rectangle::from_size((W, H).into());
        let _ = renderer
            .blit(&red, &mut blue, full, full, TextureFilter::Linear)
            .expect("a blit");
        pixels.fill(0);
        assert_eq!(
            read_back_rgba_result(renderer, &mut blue, W, H, &mut pixels, true),
            Ok(())
        );
        assert!(is_red(&pixels), "the blit after a copy");
    }
}
