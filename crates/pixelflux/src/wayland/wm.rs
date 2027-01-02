/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The window policy's seat in the compositor: what the frontend tells an installed
//! [`WindowPolicy`] and how its commands become Smithay state.
//!
//! With no policy installed every call here is a no-op and the frontend keeps its own behavior.
//! Once one is (`Compositor::install_window_policy`), the frontend asks it at each decision
//! point through the functions below instead of forcing a window fullscreen, and this module
//! carries the answers out: a configure becomes an xdg configure and a Space mapping, a
//! stacking order a sequence of raises, a frame a set of memory render buffers drawn with the
//! window, an overlay one drawn over every output (cut once into the pieces its slice names,
//! so moving or resizing it uploads nothing), an effect a transform the render tick
//! applies, a hidden window a Space unmapping that keeps the window for its return.
//!
//! The policy runs inside the compositor's handlers, so a panic in it would end the stream;
//! [`dispatch`] catches it, drops the policy, and puts every window back the way the frontend
//! shows them without one, logging the panic once, so a window-manager bug degrades the
//! desktop rather than ending the stream.
//!
//! Window ids are the frontend's `WindowMeta` ids, the ones the window list reports, so the
//! policy and the consumer name the same window the same way.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::backend::renderer::{ImportMem, Renderer, Texture};
use smithay::desktop::{PopupManager, Window, layer_map_for_output};
use smithay::input::keyboard::ModifiersState;
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State as XdgState;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{
    Logical, Physical, Point, Rectangle, Scale, Serial, Transform as OutputTransform,
};
use smithay::wayland::compositor::with_states;
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::wlr_layer::{Anchor, Layer};
use smithay::wayland::shell::xdg::SurfaceCachedState;
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;

use crate::wayland::frontend::{
    AppState, FocusTarget, next_serial, wayland_time, window_meta, window_output_id,
};
use crate::wm::{
    Command, Decoration, DesktopView, Event, Extents, Frame, Image, KeyEvent, Modifiers,
    OutputInfo, POPUP_IDS, PointerEvent, PointerKind, PopupView, Rect, Request, Size, States,
    Transform, Under, Verdict, WindowId, WindowInfo, WindowKind, WindowPolicy, WindowType,
};

/// A frame's parts as render buffers, placed relative to the client area, front to back.
#[derive(Clone)]
pub struct FrameBuffers {
    pub extents: Extents,
    pub parts: Vec<PartBuffer>,
}

/// Minimum alpha byte (0..255) for a server-side frame or WM overlay pixel to be kept in the
/// seamless chop mask, trimming outer drop shadows and dark-blended anti-aliased corner fringes.
const FRAME_ALPHA_CUTOFF: u8 = 160;

/// Extracts a Y-X banded alpha mask over `src` (logical pixels, or the full image when `None`)
/// from premultiplied RGBA pixel data of `width x height` at `scale`.
fn alpha_mask_of(
    rgba: &[u8],
    width: u32,
    height: u32,
    scale: i32,
    src: Option<Rectangle<f64, Logical>>,
) -> crate::chop::ChopMask {
    let img_w = width as usize;
    let img_h = height as usize;
    if img_w == 0 || img_h == 0 || rgba.len() < img_w.saturating_mul(img_h).saturating_mul(4) {
        return crate::chop::ChopMask::empty(0, 0);
    }
    let scale = f64::from(scale.max(1));
    let (x0, y0, x1, y1) = match src {
        Some(r) => {
            let x0 = (r.loc.x * scale).floor().max(0.0) as usize;
            let y0 = (r.loc.y * scale).floor().max(0.0) as usize;
            let x1 = ((r.loc.x + r.size.w) * scale).ceil().max(0.0) as usize;
            let y1 = ((r.loc.y + r.size.h) * scale).ceil().max(0.0) as usize;
            (x0.min(img_w), y0.min(img_h), x1.min(img_w), y1.min(img_h))
        }
        None => (0, 0, img_w, img_h),
    };
    let (Ok(cw), Ok(ch)) = (
        u16::try_from(x1.saturating_sub(x0)),
        u16::try_from(y1.saturating_sub(y0)),
    ) else {
        return crate::chop::ChopMask::empty(0, 0);
    };
    if cw == 0 || ch == 0 {
        return crate::chop::ChopMask::empty(0, 0);
    }
    crate::chop::ChopMask::from_alpha_rows(cw, ch, |x, y| {
        let px = x0 + usize::from(x);
        let py = y0 + usize::from(y);
        rgba[(py * img_w + px) * 4 + 3] >= FRAME_ALPHA_CUTOFF
    })
    .unwrap_or_else(|| crate::chop::ChopMask::full(cw, ch))
}

/// One frame part as a render buffer.
#[derive(Clone)]
pub struct PartBuffer {
    /// Where the part sits, relative to the client area.
    pub rect: Rect,
    /// The part of the buffer stretched over `rect`, the whole buffer where `None`.
    pub source: Option<Rectangle<f64, Logical>>,
    pub buffer: MemoryRenderBuffer,
    /// The pixels the buffer was made from: a frame handing the same ones keeps the buffer.
    pixels: Arc<[u8]>,
    /// Precomputed alpha-trimmed mask for seamless chopping (in cropped buffer pixels).
    pub(crate) alpha_mask: crate::chop::ChopMask,
}

/// An overlay as render buffers at a layout rectangle: the whole picture, or the pieces its
/// slice cuts it into.
pub struct Overlay {
    pub rect: Rect,
    pub slice: Extents,
    pub pieces: Vec<OverlayPiece>,
}

/// Where a piece of a sliced overlay lies along one axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// The leading border, kept at its size.
    Start,
    /// Between the borders, stretched.
    Middle,
    /// The trailing border, kept at its size.
    End,
}

/// One piece of an overlay, its own buffer so each piece is its own element to the damage
/// tracker.
pub struct OverlayPiece {
    pub buffer: MemoryRenderBuffer,
    pub column: Band,
    pub row: Band,
    /// The part of the buffer presented, in its logical pixels.
    pub src: Rectangle<f64, Logical>,
    /// Precomputed alpha-trimmed mask for seamless chopping (in cropped piece pixels).
    pub(crate) alpha_mask: crate::chop::ChopMask,
}

/// The extent and source span of each band of one axis: a border at its size, and the
/// middle read from a logical pixel inside each border it lies against, so a bilinear
/// stretch never reaches past the middle's own pixels.
fn bands(length: i32, start: i32, end: i32) -> Vec<(Band, i32, i32, f64, f64)> {
    if start <= 0 && end <= 0 {
        return vec![(Band::Middle, 0, length, 0.0, f64::from(length))];
    }
    let (start, end) = (
        start.clamp(0, length),
        end.clamp(0, length - start.clamp(0, length)),
    );
    let middle = length - start - end;
    let mut out = Vec::new();
    if start > 0 {
        out.push((Band::Start, 0, start, 0.0, f64::from(start)));
    }
    if middle > 0 {
        let lead = if start > 0 && middle > 2 { 1.0 } else { 0.0 };
        let trail = if end > 0 && middle > 2 { 1.0 } else { 0.0 };
        out.push((
            Band::Middle,
            start,
            middle,
            lead,
            f64::from(middle) - lead - trail,
        ));
    }
    if end > 0 {
        out.push((Band::End, start + middle, end, 0.0, f64::from(end)));
    }
    out
}

/// Cut a policy's picture into the pieces its slice names, each copied into a buffer of its
/// own once, so presenting it at any rectangle uploads nothing.
fn overlay_pieces(image: &Image, slice: Extents) -> Vec<OverlayPiece> {
    let scale = image.scale.max(1);
    let (logical_w, logical_h) = (image.width as i32 / scale, image.height as i32 / scale);
    if slice == Extents::default() || logical_w <= 0 || logical_h <= 0 {
        let src = Rectangle::new(
            (0.0, 0.0).into(),
            (f64::from(logical_w.max(1)), f64::from(logical_h.max(1))).into(),
        );
        return vec![OverlayPiece {
            buffer: buffer_of(image),
            column: Band::Middle,
            row: Band::Middle,
            src,
            alpha_mask: alpha_mask_of(&image.rgba, image.width, image.height, scale, None),
        }];
    }
    let stride = image.width as usize * 4;
    let mut pieces = Vec::new();
    for (row, y, h, src_y, src_h) in bands(logical_h, slice.top, slice.bottom) {
        for (column, x, w, src_x, src_w) in bands(logical_w, slice.left, slice.right) {
            let (px, py) = ((x * scale) as usize, (y * scale) as usize);
            let (pw, ph) = ((w * scale) as usize, (h * scale) as usize);
            let mut rgba = Vec::with_capacity(pw * ph * 4);
            for line in image.rgba[py * stride..(py + ph) * stride].chunks_exact(stride) {
                rgba.extend_from_slice(&line[px * 4..(px + pw) * 4]);
            }
            let src = Rectangle::new((src_x, src_y).into(), (src_w, src_h).into());
            let alpha_mask = alpha_mask_of(&rgba, pw as u32, ph as u32, scale, Some(src));
            pieces.push(OverlayPiece {
                buffer: MemoryRenderBuffer::from_slice(
                    &rgba,
                    Fourcc::Abgr8888,
                    (pw as i32, ph as i32),
                    scale,
                    OutputTransform::Normal,
                    None,
                ),
                column,
                row,
                src,
                alpha_mask,
            });
        }
    }
    pieces
}

/// Where a band of one axis lands in a rectangle's span of `length` from `origin`, for an
/// overlay whose borders are `start` and `end` long.
fn band_span(band: Band, origin: i32, length: i32, start: i32, end: i32) -> (i32, i32) {
    let start = start.clamp(0, length);
    let end = end.clamp(0, length - start);
    match band {
        Band::Start => (origin, start),
        Band::Middle => (origin + start, length - start - end),
        Band::End => (origin + length - end, end),
    }
}

/// The last picture of a window that is going away, kept so the policy's close effect has
/// something to shrink and fade once the client's buffer is gone.
pub struct Ghost {
    pub texture: GhostTexture,
    /// What the copy the texture is takes, in bytes; 0 for the renderer's own.
    pub copied: usize,
    /// The element id the ghost is drawn under, one for its life so damage tracking follows it.
    pub id: Id,
    /// Where the window's main surface was drawn, in layout coordinates.
    pub surface: Rect,
    /// The client area the window stood at, in layout coordinates: what an effect's rectangle
    /// scales from.
    pub geometry: Rect,
    /// The frame the window wore, drawn around the ghost at the same scale.
    pub frame: Option<FrameBuffers>,
    pub taken: Instant,
}

/// What a ghost is drawn from: the renderer's own texture of the surface where the renderer
/// keeps one that outlives the client's buffer (a GL texture, uploaded or bound to the
/// dmabuf), else a copy of the shared-memory buffer taken while it was still attached, since a
/// pixman texture reads the client's memory and is unusable once the buffer is destroyed.
pub enum GhostTexture {
    Memory(MemoryRenderBuffer),
    /// The renderer's texture, downcast at render time to the renderer's texture type.
    Context(Box<dyn Any>),
}

/// How long a ghost is kept waiting for the policy's effect before it is dropped unseen.
const GHOST_UNCLAIMED: Duration = Duration::from_millis(250);
/// The most that the copies of windows going away take together, in bytes: a few windows of the
/// largest screens. One for which there is no room closes without its effect.
const GHOST_BYTES: usize = 128 << 20;
/// How long a ghost may live however the policy drives it.
const GHOST_LIFETIME: Duration = Duration::from_secs(2);

/// How long a resizing configure waits on the client's answer to the one before it.
const ANSWER_PATIENCE: Duration = Duration::from_millis(100);

/// A move held until the toplevel answers the configure that carried it, see
/// [`WmState::pending_moves`].
///
/// The answer is told by serial, since a client snapping to its cells never commits the size
/// asked for. Until it comes, a configure holding an edge places every commit against it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingMove {
    /// The rectangle configured.
    pub rect: Rect,
    pub holds_right: bool,
    pub holds_bottom: bool,
    /// The configure the move waits for the client to answer.
    pub serial: Serial,
}

impl PendingMove {
    /// Where the window's corner goes for a committed size.
    fn location(&self, size: Size) -> (i32, i32) {
        (
            if self.holds_right {
                self.rect.x + self.rect.w - size.w
            } else {
                self.rect.x
            },
            if self.holds_bottom {
                self.rect.y + self.rect.h - size.h
            } else {
                self.rect.y
            },
        )
    }

    /// Whether the commits that come before the answer are placed against a held edge.
    fn holds_edge(&self) -> bool {
        self.holds_right || self.holds_bottom
    }
}

/// Everything the compositor keeps for an installed policy.
pub struct WmState {
    policy: Option<Box<dyn WindowPolicy>>,
    pub frames: HashMap<WindowId, FrameBuffers>,
    pub overlays: BTreeMap<u32, Overlay>,
    pub effects: HashMap<WindowId, Transform>,
    /// The last pictures of windows that went away, by the id the policy's close effect names.
    pub ghosts: HashMap<WindowId, Ghost>,
    /// Windows the policy hid (minimized, or on another desktop): unmapped from the Space,
    /// kept here for their return.
    pub hidden: HashMap<WindowId, Window>,
    /// The client rectangle the policy last configured each window to.
    pub rects: HashMap<WindowId, Rect>,
    /// The states the policy last configured each window to.
    pub states: HashMap<WindowId, States>,
    /// What each client said about decorations.
    pub decorations: HashMap<WindowId, Decoration>,
    /// The windows the policy was told about, with the size it last saw them at.
    pub known: HashMap<WindowId, Size>,
    /// Where a toplevel goes once it commits the size it was configured with along with the
    /// move: a resize from a window's top or left edge, or a maximize, changes both, and moving
    /// the old buffer first would show its far edge jump and come back.
    pub pending_moves: HashMap<WindowId, PendingMove>,
    /// The configure each toplevel last acknowledged, as of its last commit.
    pub acked: HashMap<WindowId, Serial>,
    /// The newest configure sent each toplevel and when, until a commit answers it.
    pub outstanding: HashMap<WindowId, (Serial, Instant)>,
    /// A resizing configure held until the client answers the last one and a stream frame has
    /// passed ([`flush_deferred`]): one size a frame, not one a pointer motion. After
    /// [`ANSWER_PATIENCE`] it goes out unanswered.
    pub deferred: HashMap<WindowId, (Rect, States)>,
    /// When each toplevel was last configured.
    pub configured_at: HashMap<WindowId, Instant>,
    /// When the policy asked to be ticked.
    pub wake_at: Option<Instant>,
    /// The cursor the policy shows while it holds the pointer; `None` leaves the client's.
    pub cursor: Option<CursorIcon>,
    /// Whether the policy took the last pointer event, so the clients saw the pointer leave.
    pub pointer_taken: bool,
    /// Where the policy took the last pointer motion, while it keeps taking pointer events.
    pub taken_at: Option<Point<f64, Logical>>,
    /// The outputs the policy was last told about.
    pub outputs: Vec<OutputInfo>,
    /// The focus the policy last asked for.
    pub focus: Option<WindowId>,
    /// Something the policy presents changed since the last render.
    pub dirty: bool,
    /// Whether any connected client shows the session in seamless click-through mode.
    pub shown_apart: bool,
}

impl WmState {
    fn new(policy: Box<dyn WindowPolicy>) -> WmState {
        WmState {
            policy: Some(policy),
            frames: HashMap::new(),
            overlays: BTreeMap::new(),
            effects: HashMap::new(),
            ghosts: HashMap::new(),
            hidden: HashMap::new(),
            rects: HashMap::new(),
            states: HashMap::new(),
            decorations: HashMap::new(),
            known: HashMap::new(),
            pending_moves: HashMap::new(),
            acked: HashMap::new(),
            outstanding: HashMap::new(),
            deferred: HashMap::new(),
            configured_at: HashMap::new(),
            wake_at: None,
            cursor: None,
            pointer_taken: false,
            taken_at: None,
            outputs: Vec::new(),
            focus: None,
            dirty: false,
            shown_apart: false,
        }
    }
}

/// Whether a policy is installed and alive.
pub fn active(state: &AppState) -> bool {
    state.wm.as_ref().is_some_and(|wm| wm.policy.is_some())
}

/// Install a policy: it is told the outputs and every window already shown, so a window
/// configured fullscreen before it came is placed the way it would have been.
pub fn install(state: &mut AppState, policy: Box<dyn WindowPolicy>) {
    if let Some(old) = state.wm.take() {
        drop(old);
    }
    state.wm = Some(WmState::new(policy));
    println!("[Wayland] Window policy installed: the compositor manages its windows.");
    outputs_changed(state);
    let windows: Vec<Window> = state.space.elements().cloned().collect();
    for window in windows {
        let Some(meta) = window_meta(&window) else {
            continue;
        };
        if meta.parked.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        window_added(state, &window);
        let size = window.geometry().size;
        window_mapped(
            state,
            &window,
            Size {
                w: size.w,
                h: size.h,
            },
        );
    }
}

/// The policy's decision about an event; `Pass` with no policy.
pub fn dispatch(state: &mut AppState, event: Event) -> Verdict {
    let Some(wm) = state.wm.as_mut() else {
        return Verdict::Pass;
    };
    let Some(policy) = wm.policy.as_mut() else {
        return Verdict::Pass;
    };
    let mut out = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| policy.handle(event, &mut out)));
    match result {
        Ok(verdict) => {
            for command in out {
                apply(state, command);
            }
            verdict
        }
        Err(payload) => {
            let what = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "no message".to_string());
            eprintln!(
                "[Wayland] The window policy panicked ({what}); windows are shown without it from here on."
            );
            uninstall(state);
            Verdict::Pass
        }
    }
}

/// The desktop as the installed policy holds it, each window's origin moved to its surface's
/// corner; `None` with no policy, and after a panic in this call, which drops the policy as one
/// in [`dispatch`] does.
pub fn view(state: &mut AppState) -> Option<DesktopView> {
    let policy = state.wm.as_ref()?.policy.as_ref()?;
    let Ok(mut view) = catch_unwind(AssertUnwindSafe(|| policy.view())) else {
        eprintln!(
            "[Wayland] The window policy panicked describing the desktop; windows are shown without it from here on."
        );
        uninstall(state);
        return None;
    };
    for window in &mut view.windows {
        if let Some(found) = find_window(state, window.info.id) {
            let offset = found.geometry().loc;
            window.origin = (window.rect.x - offset.x, window.rect.y - offset.y);
        }
    }
    view.popups = popups(state, view.focus);
    Some(view)
}

/// The number a popup's surface is known by, given at its first sight and kept with the surface.
struct PopupId(u32);

/// The next surface's number, counted from [`POPUP_IDS`].
static NEXT_POPUP: AtomicU32 = AtomicU32::new(0);

fn popup_id(surface: &WlSurface) -> u32 {
    with_states(surface, |states| {
        states
            .data_map
            .get_or_insert_threadsafe(|| {
                PopupId(POPUP_IDS | (NEXT_POPUP.fetch_add(1, Ordering::Relaxed) & 0x0FFF_FFFF))
            })
            .0
    })
}

/// Every window that places itself, bottom first: the shown windows' xdg popups, the X11
/// override-redirect windows, which belong to the window they name or else to the focused one,
/// then the layer surfaces above the windows that hold no edge of their output, as a
/// notification does and a panel or a screen locker does not.
fn popups(state: &AppState, focus: Option<WindowId>) -> Vec<PopupView> {
    let mut xdg = Vec::new();
    let mut x11 = Vec::new();
    for window in state.space.elements() {
        let (Some(root), Some(origin)) =
            (window.wl_surface(), state.space.element_location(window))
        else {
            continue;
        };
        let owner = window_id(window);
        if let Some(surface) = window.x11_surface().filter(|s| s.is_override_redirect()) {
            let size = window.geometry().size;
            let info = crate::wayland::xwm::window_info(
                state,
                owner.unwrap_or_default(),
                surface,
                window_output_id(window),
                Decoration::Unspecified,
            );
            x11.push(PopupView {
                id: popup_id(&root),
                window_type: info.window_type,
                rect: Rect::new(origin.x, origin.y, size.w, size.h),
                parent: info.parent.or(focus),
            });
            continue;
        }
        let first = xdg.len();
        for (popup, at) in PopupManager::popups_for_surface(&root) {
            let size = popup.geometry().size;
            let at = origin + at;
            xdg.push(PopupView {
                id: popup_id(popup.wl_surface()),
                window_type: WindowType::PopupMenu,
                rect: Rect::new(at.x, at.y, size.w, size.h),
                parent: owner,
            });
        }
        // Smithay lists a window's popups top first.
        xdg[first..].reverse();
    }
    let mut out = xdg;
    out.append(&mut x11);
    for node in &state.output_nodes {
        let map = layer_map_for_output(&node.output);
        for layer in map.layers() {
            let anchor = layer.cached_state().anchor;
            if !matches!(layer.layer(), Layer::Top | Layer::Overlay)
                || anchor.contains(Anchor::LEFT | Anchor::RIGHT)
                || anchor.contains(Anchor::TOP | Anchor::BOTTOM)
            {
                continue;
            }
            if let Some(at) = map.layer_geometry(layer) {
                out.push(PopupView {
                    id: popup_id(layer.wl_surface()),
                    window_type: WindowType::Notification,
                    rect: Rect::new(
                        node.pos.0 + at.loc.x,
                        node.pos.1 + at.loc.y,
                        at.size.w,
                        at.size.h,
                    ),
                    parent: None,
                });
            }
        }
    }
    out.retain(|popup| !popup.rect.is_empty());
    out
}

/// Drop the policy and show every window the way the frontend does without one.
///
/// Beside the windows, everything the policy set outside its own state goes back to the
/// frontend's: the client's cursor in place of one the policy showed, a single virtual desktop
/// for the pagers, since every window is now shown, and the keyboard on the topmost window where
/// the policy left it on nothing or on a window no longer shown.
fn uninstall(state: &mut AppState) {
    let Some(mut wm) = state.wm.take() else {
        return;
    };
    wm.policy = None;
    let hidden: Vec<Window> = wm.hidden.drain().map(|(_, w)| w).collect();
    for window in hidden {
        let output = window_output_id(&window);
        state.place_window_on_output(&window, output);
    }
    let windows: Vec<Window> = state.space.elements().cloned().collect();
    for window in windows {
        let output = window_output_id(&window);
        state.place_window_on_output(&window, output);
    }
    for node in &mut state.output_nodes {
        crate::screen_change::global().note_change(node.id, None);
        if let Some(cap) = node.capture.as_mut() {
            cap.needs_full_render = true;
            cap.note_change();
        }
    }
    state.wm = None;
    if wm.cursor.is_some() {
        let image = state
            .current_cursor_icon
            .clone()
            .unwrap_or(CursorImageStatus::Named(CursorIcon::Default));
        state.send_cursor_image(&image);
    }
    crate::wayland::workspace::set_desktops(state, 1, 0);
    state.refocus_keyboard();
    state.refocus_pointer();
}

/// Every window the compositor has by id: shown, pending, or hidden.
pub fn find_window(state: &AppState, id: WindowId) -> Option<Window> {
    state
        .space
        .elements()
        .chain(state.pending_windows.iter())
        .find(|w| window_meta(w).is_some_and(|m| m.id == id))
        .cloned()
        .or_else(|| state.wm.as_ref().and_then(|wm| wm.hidden.get(&id).cloned()))
        .or_else(|| state.xwm.windows.get(&id).cloned())
}

/// The layer surface on the top or overlay layer that asks for the keyboard exclusively (a shell's
/// open menu or launcher), if one does.
fn exclusive_layer(state: &AppState) -> Option<smithay::desktop::LayerSurface> {
    use smithay::utils::IsAlive;
    use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
    state.output_nodes.iter().find_map(|node| {
        layer_map_for_output(&node.output)
            .layers()
            .find(|layer| {
                layer.alive()
                    && matches!(layer.layer(), Layer::Top | Layer::Overlay)
                    && layer.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
            })
            .cloned()
    })
}

/// Give the keyboard to a layer surface that asks for it exclusively, or, once none does and a
/// layer surface still holds it, back to the window the policy focused (the topmost window
/// without a policy). Run when a layer surface commits or goes away, since that is when its
/// keyboard interactivity changes; without it a shell's menu or launcher on Wayland would never
/// see a key.
pub fn sync_layer_keyboard(state: &mut AppState) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let current = keyboard.current_focus();
    match exclusive_layer(state) {
        Some(layer) => {
            let target = FocusTarget::LayerSurface(layer);
            if current.as_ref() != Some(&target) {
                keyboard.set_focus(state, Some(target), next_serial());
            }
        }
        None => {
            if matches!(current, Some(FocusTarget::LayerSurface(_))) {
                let window = match state.wm.as_ref() {
                    Some(wm) => wm.focus.and_then(|id| find_window(state, id)),
                    None => state.space.elements().last().cloned(),
                };
                keyboard.set_focus(state, window.map(FocusTarget::Window), next_serial());
            }
        }
    }
}

/// Give the keyboard to `popup`, an X11 override-redirect window whose client grabbed it, or
/// with `None` back to the window the policy focused; a layer surface holding the keyboard
/// exclusively keeps it either way.
pub fn hand_keyboard(state: &mut AppState, popup: Option<Window>) {
    if exclusive_layer(state).is_some() {
        return;
    }
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let window = popup.or_else(|| {
        state
            .wm
            .as_ref()
            .and_then(|wm| wm.focus)
            .and_then(|id| find_window(state, id))
    });
    keyboard.set_focus(state, window.map(FocusTarget::Window), next_serial());
}

fn window_id(window: &Window) -> Option<WindowId> {
    window_meta(window).map(|m| m.id)
}

fn window_id_of_surface(
    state: &AppState,
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Option<WindowId> {
    state
        .space
        .elements()
        .chain(state.pending_windows.iter())
        .chain(state.wm.iter().flat_map(|wm| wm.hidden.values()))
        .find(|w| w.wl_surface().as_deref() == Some(surface))
        .and_then(window_id)
}

/// What the policy is told about a window.
pub fn window_info(state: &AppState, window: &Window) -> WindowInfo {
    let id = window_id(window).unwrap_or(0);
    let output = window_output_id(window);
    // An X11 client without Motif hints leaves decorations to the manager; an xdg toplevel
    // that never created a decoration object (GTK 3) draws its own, as labwc treats it.
    let decoration = state
        .wm
        .as_ref()
        .and_then(|wm| wm.decorations.get(&id).copied())
        .unwrap_or(if window.x11_surface().is_some() {
            Decoration::Unspecified
        } else {
            Decoration::Client
        });
    if let Some(surface) = window.x11_surface() {
        return crate::wayland::xwm::window_info(state, id, surface, output, decoration);
    }
    let Some(toplevel) = window.toplevel() else {
        return WindowInfo {
            id,
            output,
            ..WindowInfo::default()
        };
    };
    let (title, app_id, min, max, parent) = with_states(toplevel.wl_surface(), |states| {
        let (min, max) = {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let current = cached.current();
            (current.min_size, current.max_size)
        };
        let attributes = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .map(|d| d.lock().unwrap());
        match attributes {
            Some(a) => (
                a.title.clone().unwrap_or_default(),
                a.app_id.clone().unwrap_or_default(),
                min,
                max,
                a.parent.clone(),
            ),
            None => (String::new(), String::new(), min, max, None),
        }
    });
    let parent = parent.and_then(|p| window_id_of_surface(state, &p));
    let (wants_fullscreen, wants_maximized) =
        toplevel.with_committed_state(|committed| match committed {
            Some(c) => (
                c.states.contains(XdgState::Fullscreen),
                c.states.contains(XdgState::Maximized),
            ),
            None => (false, false),
        });
    WindowInfo {
        id,
        kind: Some(WindowKind::Xdg),
        window_type: if parent.is_some() {
            WindowType::Dialog
        } else {
            WindowType::Normal
        },
        title,
        app_id,
        instance: String::new(),
        parent,
        modal: false,
        hints: crate::wm::SizeHints {
            min: (min.w > 0 || min.h > 0).then_some(Size { w: min.w, h: min.h }),
            max: (max.w > 0 || max.h > 0).then_some(Size { w: max.w, h: max.h }),
            increment: None,
            base: None,
        },
        requested: None,
        positioned: false,
        decoration,
        output,
        pid: toplevel
            .wl_surface()
            .client()
            .and_then(|c| c.get_credentials(&state.dh).ok())
            .map(|c| c.pid as u32),
        wants_fullscreen,
        wants_maximized,
        wants_minimized: false,
        skip_taskbar: false,
        accepts_focus: true,
    }
}

/// Tell the policy about a window waiting for its first configure.
pub fn window_added(state: &mut AppState, window: &Window) {
    let Some(id) = window_id(window) else {
        return;
    };
    if !active(state) {
        return;
    }
    let info = window_info(state, window);
    if let Some(wm) = state.wm.as_mut() {
        wm.known.insert(id, Size::default());
    }
    dispatch(state, Event::Added(info));
}

/// Whether the policy has been told of the window and not yet of its end.
pub fn knows(state: &AppState, id: WindowId) -> bool {
    state
        .wm
        .as_ref()
        .is_some_and(|wm| wm.known.contains_key(&id))
}

/// Tell the policy a window's details changed.
pub fn window_changed(state: &mut AppState, window: &Window) {
    let Some(id) = window_id(window) else {
        return;
    };
    if !active(state)
        || !state
            .wm
            .as_ref()
            .is_some_and(|wm| wm.known.contains_key(&id))
    {
        return;
    }
    let info = window_info(state, window);
    dispatch(state, Event::Changed(info));
}

/// The window drew its first buffer: it is on screen at this size.
pub fn window_mapped(state: &mut AppState, window: &Window, size: Size) {
    let Some(id) = window_id(window) else {
        return;
    };
    if !active(state) {
        return;
    }
    if !knows(state, id) {
        window_added(state, window);
    }
    if let Some(wm) = state.wm.as_mut() {
        wm.known.insert(id, size);
    }
    dispatch(state, Event::Mapped { id, size });
    mark_dirty(state);
}

/// A mapped window committed a size. The policy is told when the size changed, when the commit
/// answers a configure with another size, and when it answers the newest configure; a held move
/// and a held resizing configure follow the answer.
pub fn window_resized(state: &mut AppState, window: &Window, size: Size) {
    let Some(id) = window_id(window) else {
        return;
    };
    let acked = window.toplevel().and_then(|toplevel| {
        toplevel.with_cached_state(|cached| cached.last_acked.as_ref().map(|c| c.serial))
    });
    let Some(wm) = state.wm.as_mut() else {
        return;
    };
    let Some(last) = wm.known.get_mut(&id) else {
        return;
    };
    let changed = *last != size;
    *last = size;
    let acked_now = acked.is_some_and(|serial| wm.acked.insert(id, serial) != Some(serial));
    let answers = |serial: Serial| acked.is_some_and(|a| a >= serial);
    let caught_up = acked_now
        && wm
            .outstanding
            .get(&id)
            .is_some_and(|(serial, _)| answers(*serial));
    if caught_up {
        wm.outstanding.remove(&id);
    }
    let answered = caught_up && !wm.deferred.contains_key(&id);
    let requested = wm.rects.get(&id).map(|r| Size { w: r.w, h: r.h });
    let other_size = acked_now && requested.is_some_and(|r| r != size);
    let pending = if changed || acked_now {
        match wm.pending_moves.get(&id).copied() {
            Some(held) if answers(held.serial) => wm.pending_moves.remove(&id),
            Some(held) if held.holds_edge() => Some(held),
            _ => None,
        }
    } else {
        None
    };
    if let Some(pending) = pending {
        let location = pending.location(size);
        relocate(state, window, location);
        let rect = Rect::new(location.0, location.1, size.w, size.h);
        move_to_output_under(state, window, rect);
        state.refocus_pointer();
        mark_dirty(state);
    }
    if (changed || other_size || answered) && active(state) {
        dispatch(state, Event::Resized { id, size, answered });
    }
    if caught_up {
        flush_deferred(state, Instant::now());
    }
}

/// When a resizing configure for `id` may go out: a stream frame after the last one, once that
/// one is answered or [`ANSWER_PATIENCE`] runs out.
fn resize_due(state: &AppState, id: WindowId, now: Instant) -> Instant {
    let Some(wm) = state.wm.as_ref() else {
        return now;
    };
    let period = crate::frame_period(state.settings.target_fps);
    let framed = wm.configured_at.get(&id).map_or(now, |at| *at + period);
    match wm.outstanding.get(&id) {
        Some((_, at)) => framed.max(*at + ANSWER_PATIENCE),
        None => framed,
    }
}

/// Sends the held resizing configures that are due and wakes for the next.
pub fn flush_deferred(state: &mut AppState, now: Instant) {
    let ids: Vec<WindowId> = state
        .wm
        .as_ref()
        .map(|wm| wm.deferred.keys().copied().collect())
        .unwrap_or_default();
    let mut wake: Option<Instant> = None;
    for id in ids {
        let due = resize_due(state, id, now);
        if due <= now {
            if let Some((rect, states)) = state.wm.as_mut().and_then(|wm| wm.deferred.remove(&id)) {
                configure(state, id, rect, states);
            }
        } else {
            wake = Some(wake.map_or(due, |w| w.min(due)));
        }
    }
    if let (Some(due), Some(wm)) = (wake, state.wm.as_mut()) {
        wm.wake_at = Some(wm.wake_at.map_or(due, |w| w.min(due)));
    }
}

/// The client withdrew its window.
pub fn window_unmapped(state: &mut AppState, window: &Window) {
    let Some(id) = window_id(window) else {
        return;
    };
    if let Some(wm) = state.wm.as_mut() {
        wm.frames.remove(&id);
        wm.effects.remove(&id);
        wm.hidden.remove(&id);
        wm.outstanding.remove(&id);
        wm.deferred.remove(&id);
    }
    if active(state)
        && state
            .wm
            .as_ref()
            .is_some_and(|wm| wm.known.contains_key(&id))
    {
        dispatch(state, Event::Unmapped { id });
        mark_dirty(state);
    }
}

/// The window is gone.
pub fn window_removed(state: &mut AppState, id: WindowId) {
    let known = state
        .wm
        .as_ref()
        .is_some_and(|wm| wm.known.contains_key(&id));
    if let Some(wm) = state.wm.as_mut() {
        wm.frames.remove(&id);
        // A ghost's effect outlives the window: the policy clears it when the fade ends.
        if !wm.ghosts.contains_key(&id) {
            wm.effects.remove(&id);
        }
        wm.hidden.remove(&id);
        wm.rects.remove(&id);
        wm.states.remove(&id);
        wm.decorations.remove(&id);
        wm.known.remove(&id);
        wm.pending_moves.remove(&id);
        wm.acked.remove(&id);
        wm.outstanding.remove(&id);
        wm.deferred.remove(&id);
        wm.configured_at.remove(&id);
        if wm.focus == Some(id) {
            wm.focus = None;
        }
    }
    if known && active(state) {
        dispatch(state, Event::Removed { id });
        mark_dirty(state);
    }
}

/// A protocol request about a window.
pub fn request(state: &mut AppState, id: WindowId, request: Request) -> bool {
    if !active(state) {
        return false;
    }
    dispatch(state, Event::Request { id, request });
    true
}

/// Record what a client said about who decorates it, telling the policy where it knows the
/// window.
pub fn set_decoration(state: &mut AppState, window: &Window, decoration: Decoration) {
    let Some(id) = window_id(window) else {
        return;
    };
    if let Some(wm) = state.wm.as_mut() {
        wm.decorations.insert(id, decoration);
    }
    window_changed(state, window);
}

/// The policy's decoration choice for a window: whether it draws a frame, so the client is
/// told the matching xdg-decoration mode.
pub fn decorates(state: &AppState, id: WindowId) -> Option<bool> {
    state
        .wm
        .as_ref()
        .filter(|wm| wm.policy.is_some())
        .map(|wm| wm.frames.contains_key(&id))
}

/// Tell the policy the layout: every output with its workarea, when it differs from the last.
pub fn outputs_changed(state: &mut AppState) {
    if !active(state) {
        return;
    }
    let mut outputs = Vec::new();
    for node in state.output_nodes.iter().filter(|n| n.owner.is_none()) {
        let Some(geo) = node.logical_geometry() else {
            continue;
        };
        let zone = layer_map_for_output(&node.output).non_exclusive_zone();
        outputs.push(OutputInfo {
            id: node.id,
            rect: Rect::new(geo.loc.x, geo.loc.y, geo.size.w, geo.size.h),
            workarea: Rect::new(
                geo.loc.x + zone.loc.x,
                geo.loc.y + zone.loc.y,
                zone.size.w,
                zone.size.h,
            ),
            scale: node.output.current_scale().fractional_scale(),
            primary: node.id == 0,
            agent: false,
        });
    }
    let same = state.wm.as_ref().is_some_and(|wm| wm.outputs == outputs);
    if same {
        return;
    }
    if let Some(wm) = state.wm.as_mut() {
        wm.outputs.clone_from(&outputs);
    }
    dispatch(state, Event::Outputs(outputs));
    mark_dirty(state);
}

/// A taskbar said where it shows a window.
pub fn taskbar_rect(state: &mut AppState, id: WindowId, rect: Option<Rect>) {
    if active(state) {
        dispatch(state, Event::TaskbarRect { id, rect });
    }
}

/// A shell asked to show or restore the desktop.
pub fn show_desktop(state: &mut AppState, on: bool) {
    if active(state) {
        dispatch(state, Event::ShowDesktop(on));
    }
}

/// A pager asked to switch to a virtual desktop, counted from zero.
pub fn activate_desktop(state: &mut AppState, index: u32) {
    if active(state) {
        dispatch(state, Event::ActivateDesktop(index));
    }
}

/// The server asked for the session's desktop or its application alone; false where no policy
/// is installed to hear it.
pub fn desktop_mode(state: &mut AppState, on: bool) -> bool {
    if !active(state) {
        return false;
    }
    dispatch(state, Event::DesktopMode(on));
    true
}

/// Tell the policy whether a client shows the windows apart; false where none is installed.
pub fn shown_apart(state: &mut AppState, on: bool) -> bool {
    if !active(state) {
        return false;
    }
    if let Some(wm) = state.wm.as_mut() {
        wm.shown_apart = on;
        wm.dirty = true;
    }
    for node in &mut state.output_nodes {
        if let Some(cap) = node.capture.as_mut() {
            cap.needs_full_render = true;
        }
    }
    dispatch(state, Event::ShownApart(on));
    true
}

/// The modifiers the seat's keyboard holds.
fn modifiers(state: &AppState) -> Modifiers {
    let mods: Option<ModifiersState> = state.seat.get_keyboard().map(|k| k.modifier_state());
    match mods {
        Some(m) => Modifiers {
            shift: m.shift,
            ctrl: m.ctrl,
            alt: m.alt,
            logo: m.logo,
            caps_lock: m.caps_lock,
            num_lock: m.num_lock,
        },
        None => Modifiers::default(),
    }
}

/// Where a button or a scroll is judged, and where a relative delta adds to: where the policy
/// took the last motion while it keeps taking pointer events, else the seat's pointer. The seat's
/// pointer follows a motion the policy takes only while no client holds a pointer grab, so with
/// a client's popup grab held a click on the policy's menu would otherwise land where the pointer
/// stood before the menu took it, and every delta of a frame drag, whose press grabs for the
/// client, would start from where the drag began.
pub fn judged_location(state: &AppState, seat: Point<f64, Logical>) -> Point<f64, Logical> {
    state
        .wm
        .as_ref()
        .filter(|wm| wm.pointer_taken)
        .and_then(|wm| wm.taken_at)
        .unwrap_or(seat)
}

/// Whether the topmost window on an output, override-redirect windows aside, is one the policy
/// shows fullscreen. Such a window lies over the top layer (a desktop's panel), so the frame
/// draws the top layer under it and the pointer's hit test reaches it only after the windows;
/// both read this one answer, so a click lands on what the frame shows there. A top layer
/// surface holding the keyboard exclusively (the shell's open menu or launcher) keeps the top
/// layer over the window, since it was opened to be used and holds the keys until it closes.
pub fn fullscreen_on_top(
    space: &smithay::desktop::Space<Window>,
    wm: Option<&WmState>,
    output: &smithay::output::Output,
) -> bool {
    use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
    let menu_open = layer_map_for_output(output).layers().any(|layer| {
        layer.layer() == Layer::Top
            && layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
    });
    !menu_open
        && space
            .elements_for_output(output)
            .rfind(|window| !crate::wayland::frontend::is_override_redirect(window))
            .and_then(|window| window_meta(window).map(|m| m.id))
            .and_then(|id| wm.and_then(|wm| wm.states.get(&id)))
            .is_some_and(|states| states.fullscreen)
}

/// What the compositor's hit test found, for the policy. A popup, a Wayland one or an X11
/// override-redirect window (a menu, a tooltip), is reported as the top layer: the policy never
/// hears of an X11 one, so its id would match no window and the press would read as the root's.
pub fn under_of(_state: &AppState, target: &Option<(FocusTarget, Point<f64, Logical>)>) -> Under {
    match target.as_ref().map(|(target, at)| (target.owner(), at)) {
        Some((FocusTarget::Window(window), _))
            if crate::wayland::frontend::is_override_redirect(window) =>
        {
            Under {
                window: None,
                top_layer: true,
                desktop: false,
            }
        }
        Some((FocusTarget::Window(window), _)) => Under {
            window: window_id(window),
            top_layer: false,
            desktop: false,
        },
        Some((FocusTarget::LayerSurface(layer), _)) => Under {
            window: None,
            top_layer: matches!(layer.layer(), Layer::Top | Layer::Overlay),
            desktop: matches!(layer.layer(), Layer::Background | Layer::Bottom),
        },
        Some((FocusTarget::Popup(_), _)) => Under {
            window: None,
            top_layer: true,
            desktop: false,
        },
        // `owner` is never a subsurface.
        None | Some((FocusTarget::Subsurface(..), _)) => Under::default(),
    }
}

/// The policy's verdict on a pointer event at a logical layout point. A taken event makes
/// the clients see the pointer leave, so a frame drag never scrolls or clicks what lies under
/// the frame, and still moves the seat's pointer, since a button is judged at the seat's
/// location: a menu whose motion the policy took would otherwise see every click at the spot
/// it opened on. Under a client's grab the seat's pointer is not moved, so the first event the
/// policy passes after taking some brings it to where the policy last took the pointer: the
/// release that ends a frame drag reaches the client there, and the next relative delta adds to
/// the drag's end rather than its start.
pub fn pointer(
    state: &mut AppState,
    kind: PointerKind,
    p: Point<f64, Logical>,
    under: Under,
) -> Verdict {
    if !active(state) {
        return Verdict::Pass;
    }
    let event = PointerEvent {
        x: p.x,
        y: p.y,
        kind,
        modifiers: modifiers(state),
        time: wayland_time().millis(),
    };
    let behind = state
        .wm
        .as_ref()
        .filter(|wm| wm.pointer_taken)
        .and_then(|wm| wm.taken_at);
    let verdict = dispatch(state, Event::Pointer(event, under));
    let taken = verdict == Verdict::Consumed;
    if !taken
        && let Some(at) = behind
        && let Some(pointer) = state.seat.get_pointer()
        && pointer.current_location() != at
    {
        let focus = state.pointer_target_under(at);
        pointer.motion(
            state,
            focus,
            &smithay::input::pointer::MotionEvent {
                location: at,
                serial: next_serial(),
                time: wayland_time(),
            },
        );
        pointer.frame(state);
    }
    if let Some(wm) = state.wm.as_mut() {
        wm.pointer_taken = taken;
        if !taken {
            wm.taken_at = None;
        } else if kind == PointerKind::Motion {
            wm.taken_at = Some(p);
        }
    }
    if taken
        && let Some(pointer) = state.seat.get_pointer()
        && !pointer.is_grabbed()
    {
        pointer.motion(
            state,
            None,
            &smithay::input::pointer::MotionEvent {
                location: p,
                serial: next_serial(),
                time: wayland_time(),
            },
        );
        pointer.frame(state);
    }
    verdict
}

/// The policy's verdict on a key, with the keysyms the seat's keymap resolved.
pub fn key(
    state: &mut AppState,
    keysym: u32,
    base_keysym: u32,
    keycode: u32,
    pressed: bool,
) -> Verdict {
    if !active(state) {
        return Verdict::Pass;
    }
    let event = KeyEvent {
        keysym,
        base_keysym,
        keycode,
        pressed,
        modifiers: modifiers(state),
    };
    dispatch(state, Event::Key(event))
}

/// The surface of the window the policy gave the keyboard to, if it is on the layout.
pub fn focused_surface(
    state: &AppState,
) -> Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface> {
    let focus = state.wm.as_ref()?.focus?;
    let window = state
        .space
        .elements()
        .find(|w| window_id(w) == Some(focus))?;
    match (window.toplevel(), window.x11_surface()) {
        (Some(toplevel), _) => Some(toplevel.wl_surface().clone()),
        (None, Some(x11)) => x11.wl_surface(),
        (None, None) => None,
    }
}

/// Whether the focused window holds an active shortcuts inhibitor, in which case every key is
/// the client's and the policy's binds stand aside.
fn shortcuts_inhibited(state: &AppState) -> bool {
    focused_surface(state).is_some_and(|surface| {
        state
            .seat
            .keyboard_shortcuts_inhibitor_for_surface(&surface)
            .is_some_and(|inhibitor| inhibitor.is_active())
    })
}

/// The keyboard filter the seat's `input` takes: the policy's verdict as an intercept, with the
/// keysyms the seat's keymap resolved for the key.
pub fn key_filter(
    state: &mut AppState,
    handle: smithay::input::keyboard::KeysymHandle<'_>,
    pressed: bool,
) -> smithay::input::keyboard::FilterResult<()> {
    if !active(state) || shortcuts_inhibited(state) {
        return smithay::input::keyboard::FilterResult::Forward;
    }
    let keysym = handle.modified_sym().raw();
    let base_keysym = handle.raw_syms().first().map(|k| k.raw()).unwrap_or(keysym);
    let keycode = handle.raw_code().raw();
    match key(state, keysym, base_keysym, keycode, pressed) {
        Verdict::Consumed => smithay::input::keyboard::FilterResult::Intercept(()),
        Verdict::Pass => smithay::input::keyboard::FilterResult::Forward,
    }
}

/// Whether the policy asked for a tick by `now`.
pub fn tick_due(state: &AppState, now: Instant) -> bool {
    state
        .wm
        .as_ref()
        .and_then(|wm| wm.wake_at)
        .is_some_and(|at| at <= now)
}

/// When the policy next wants a tick.
pub fn next_wake(state: &AppState) -> Option<Instant> {
    state.wm.as_ref().and_then(|wm| wm.wake_at)
}

/// Tick the policy; whether anything it presents changed.
pub fn tick(state: &mut AppState, now: Instant) -> bool {
    if !active(state) {
        return false;
    }
    if let Some(wm) = state.wm.as_mut() {
        wm.wake_at = None;
    }
    dispatch(state, Event::Tick(now));
    flush_deferred(state, now);
    sweep_ghosts(state, now);
    take_dirty(state)
}

/// Drop the ghosts the policy never animated and the ones past their lifetime.
fn sweep_ghosts(state: &mut AppState, now: Instant) {
    let Some(wm) = state.wm.as_mut() else {
        return;
    };
    let before = wm.ghosts.len();
    wm.ghosts.retain(|id, ghost| {
        let age = now.saturating_duration_since(ghost.taken);
        age < GHOST_LIFETIME && (wm.effects.contains_key(id) || age < GHOST_UNCLAIMED)
    });
    if wm.ghosts.len() != before {
        wm.dirty = true;
    }
}

/// Keep the last picture of a mapped window about to lose its buffer, with the frame it
/// wears, so the policy's close effect can shrink and fade it. Taken once per window: a client
/// that attaches a null buffer and then destroys its toplevel is snapshotted on the first.
pub fn snapshot(state: &mut AppState, window: &Window) {
    let Some(id) = window_id(window) else {
        crate::log::debug!("[Wayland] No ghost kept: the window has no id");
        return;
    };
    let known = state
        .wm
        .as_ref()
        .is_some_and(|wm| wm.known.contains_key(&id) && !wm.ghosts.contains_key(&id));
    if !known || !active(state) {
        crate::log::debug!(
            "[Wayland] Window {id}: no ghost kept, not known to the policy or one kept already"
        );
        return;
    }
    let surface = match (window.toplevel(), window.x11_surface()) {
        (Some(toplevel), _) => toplevel.wl_surface().clone(),
        (None, Some(x11)) => match x11.wl_surface() {
            Some(surface) => surface,
            None => {
                crate::log::debug!("[Wayland] Window {id}: no ghost kept, no surface");
                return;
            }
        },
        (None, None) => return,
    };
    let Some(location) = state.space.element_location(window) else {
        return;
    };
    let geometry = window.geometry();
    let held = |wm: &WmState| wm.ghosts.values().map(|ghost| ghost.copied).sum::<usize>();
    let room = GHOST_BYTES.saturating_sub(state.wm.as_ref().map_or(0, held));
    let Some((view, (texture, copied))) = with_renderer_surface_state(&surface, |s| {
        let view = s.view()?;
        let texture = if let Some(gles) = state.gles_renderer.as_ref() {
            s.texture(gles.context_id())
                .cloned()
                .map(|t| (GhostTexture::Context(Box::new(t)), 0))
        } else {
            s.buffer()
                .and_then(|buffer| copy_shm(buffer, room))
                .map(|(copy, bytes)| (GhostTexture::Memory(copy), bytes))
        }?;
        Some((view, texture))
    })
    .flatten() else {
        return;
    };
    let surface_loc = location - geometry.loc + view.offset;
    let ghost = Ghost {
        texture,
        copied,
        id: Id::new(),
        surface: Rect::new(surface_loc.x, surface_loc.y, view.dst.w, view.dst.h),
        geometry: Rect::new(location.x, location.y, geometry.size.w, geometry.size.h),
        frame: state.wm.as_ref().and_then(|wm| wm.frames.get(&id).cloned()),
        taken: Instant::now(),
    };
    if let Some(wm) = state.wm.as_mut() {
        wm.ghosts.insert(id, ghost);
    }
    crate::log::debug!("[Wayland] Window {id}: ghost kept for its close effect");
}

/// A copy of a shared-memory buffer's pixels as a render buffer and what it takes in bytes, `None`
/// for a buffer that is not shared memory, whose format the renderers do not take, or that takes
/// more than `room`.
fn copy_shm(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
    room: usize,
) -> Option<(MemoryRenderBuffer, usize)> {
    use smithay::wayland::shm::{shm_format_to_fourcc, with_buffer_contents};
    with_buffer_contents(buffer, |ptr, len, data| {
        let format = shm_format_to_fourcc(data.format)?;
        let bpp = match format {
            Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888 => 4,
            _ => return None,
        };
        let (width, height, stride, offset) = (
            data.width.max(0) as usize,
            data.height.max(0) as usize,
            data.stride.max(0) as usize,
            data.offset.max(0) as usize,
        );
        if width == 0 || height == 0 || offset + stride * height > len || width * bpp > stride {
            return None;
        }
        let bytes = width * bpp * height;
        if bytes > room {
            return None;
        }
        // SAFETY: the pool is mapped for `len` bytes, which with_buffer_contents holds for the
        // duration; the rows read lie within them, as checked above.
        let rows =
            &unsafe { std::slice::from_raw_parts(ptr, len) }[offset..offset + stride * height];
        let mut tight = Vec::with_capacity(bytes);
        for row in rows.chunks_exact(stride) {
            tight.extend_from_slice(&row[..width * bpp]);
        }
        let copy = MemoryRenderBuffer::from_slice(
            &tight,
            format,
            (width as i32, height as i32),
            1,
            OutputTransform::Normal,
            None,
        );
        Some((copy, bytes))
    })
    .ok()
    .flatten()
}

/// A ghost's render elements: its picture as the renderer's texture or as the copied buffer,
/// and its frame parts.
pub struct GhostElements<R: Renderer> {
    pub texture: Option<TextureRenderElement<R::TextureId>>,
    pub memory: Option<MemoryRenderBufferRenderElement<R>>,
    pub frame: Vec<MemoryRenderBufferRenderElement<R>>,
}

impl<R: Renderer> Default for GhostElements<R> {
    fn default() -> Self {
        GhostElements {
            texture: None,
            memory: None,
            frame: Vec::new(),
        }
    }
}

/// The render elements of a ghost through its effect: the picture scaled from the client area
/// it stood at into the effect's rectangle and blended at its alpha, with the frame parts
/// around it at the same scale. Nothing for a ghost without an effect.
pub fn ghost_elements<R>(
    wm: Option<&WmState>,
    renderer: &mut R,
    id: WindowId,
    origin: Point<i32, Logical>,
    scale: f64,
) -> GhostElements<R>
where
    R: Renderer + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut out = GhostElements::default();
    let Some(wm) = wm else {
        return out;
    };
    let (Some(ghost), Some(effect)) = (wm.ghosts.get(&id), wm.effects.get(&id)) else {
        return out;
    };
    if effect.alpha <= 0.0 || effect.rect.w <= 0 || effect.rect.h <= 0 {
        return out;
    }
    let sx = f64::from(effect.rect.w) / f64::from(ghost.geometry.w.max(1));
    let sy = f64::from(effect.rect.h) / f64::from(ghost.geometry.h.max(1));
    let place = |rect: Rect| -> (Point<f64, Physical>, smithay::utils::Size<i32, Logical>) {
        let x = f64::from(effect.rect.x) + f64::from(rect.x - ghost.geometry.x) * sx
            - f64::from(origin.x);
        let y = f64::from(effect.rect.y) + f64::from(rect.y - ghost.geometry.y) * sy
            - f64::from(origin.y);
        (
            Point::<f64, Logical>::from((x, y)).to_physical(Scale::from(scale)),
            (
                (f64::from(rect.w) * sx).round().max(1.0) as i32,
                (f64::from(rect.h) * sy).round().max(1.0) as i32,
            )
                .into(),
        )
    };
    let (location, size) = place(ghost.surface);
    match &ghost.texture {
        GhostTexture::Context(boxed) => {
            if let Some(t) = boxed.downcast_ref::<R::TextureId>() {
                out.texture = Some(TextureRenderElement::from_static_texture(
                    ghost.id.clone(),
                    renderer.context_id(),
                    location,
                    t.clone(),
                    1,
                    OutputTransform::Normal,
                    Some(effect.alpha),
                    None,
                    Some(size),
                    None,
                    Kind::Unspecified,
                ));
            }
        }
        GhostTexture::Memory(buffer) => {
            out.memory = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                location,
                buffer,
                Some(effect.alpha),
                None,
                Some(size),
                Kind::Unspecified,
            )
            .ok();
        }
    }
    if let Some(frame) = ghost.frame.as_ref() {
        for part in &frame.parts {
            let rect = part.rect;
            let (location, size) = place(Rect::new(
                ghost.geometry.x + rect.x,
                ghost.geometry.y + rect.y,
                rect.w,
                rect.h,
            ));
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                location,
                &part.buffer,
                Some(effect.alpha),
                part.source,
                Some(size),
                Kind::Unspecified,
            ) {
                out.frame.push(element);
            }
        }
    }
    out
}

/// The frame parts of a window through its effect: each placed and sized as the effect's
/// rectangle scales the client area, blended at its alpha.
pub fn frame_elements_through<R>(
    wm: Option<&WmState>,
    renderer: &mut R,
    id: WindowId,
    client: Rect,
    effect: &Transform,
    origin: Point<i32, Logical>,
    scale: f64,
) -> Vec<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(frame) = wm.and_then(|wm| wm.frames.get(&id)) else {
        return elements;
    };
    let sx = f64::from(effect.rect.w) / f64::from(client.w.max(1));
    let sy = f64::from(effect.rect.h) / f64::from(client.h.max(1));
    for part in &frame.parts {
        let rect = part.rect;
        let x = f64::from(effect.rect.x) + f64::from(rect.x) * sx - f64::from(origin.x);
        let y = f64::from(effect.rect.y) + f64::from(rect.y) * sy - f64::from(origin.y);
        let location = Point::<f64, Logical>::from((x, y)).to_physical(Scale::from(scale));
        let size: smithay::utils::Size<i32, Logical> = (
            (f64::from(rect.w) * sx).round().max(1.0) as i32,
            (f64::from(rect.h) * sy).round().max(1.0) as i32,
        )
            .into();
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            location,
            &part.buffer,
            Some(effect.alpha),
            part.source,
            Some(size),
            Kind::Unspecified,
        ) {
            elements.push(element);
        }
    }
    elements
}

/// Note that something the policy presents changed, so the captures render a frame.
pub fn mark_dirty(state: &mut AppState) {
    if let Some(wm) = state.wm.as_mut() {
        wm.dirty = true;
    }
    for node in &mut state.output_nodes {
        crate::screen_change::global().note_change(node.id, None);
        if let Some(cap) = node.capture.as_mut() {
            cap.note_change();
        }
    }
}

/// Whether the policy's presentation changed since the last call.
pub fn take_dirty(state: &mut AppState) -> bool {
    state
        .wm
        .as_mut()
        .map(|wm| std::mem::take(&mut wm.dirty))
        .unwrap_or(false)
}

/// Tell the policy an X server is up for its X11 clients.
pub fn x11_display(state: &mut AppState, display: u32) {
    if active(state) {
        dispatch(state, Event::X11Display(display));
    }
}

fn buffer_of(image: &Image) -> MemoryRenderBuffer {
    MemoryRenderBuffer::from_slice(
        &image.rgba,
        Fourcc::Abgr8888,
        (image.width as i32, image.height as i32),
        image.scale.max(1),
        OutputTransform::Normal,
        None,
    )
}

/// Moves a mapped window to a location and keeps its place in the stacking: Smithay's
/// `Space::map_element` raises what it maps, so the windows that stood above this one are
/// raised over it again in their order. A configure or a held move applied after the policy
/// restacked (a cascade laid out over tiles, the tiles' moves landing as their clients answer)
/// would otherwise lift each moved window over the ones the policy stacked above it. A window
/// mapped for the first time goes on top.
fn relocate(state: &mut AppState, window: &Window, location: (i32, i32)) {
    let above: Vec<Window> = state
        .space
        .elements()
        .skip_while(|w| *w != window)
        .skip(1)
        .cloned()
        .collect();
    state.space.map_element(window.clone(), location, false);
    for other in above {
        state.space.raise_element(&other, false);
    }
}

/// Carry one command out.
fn apply(state: &mut AppState, command: Command) {
    match command {
        Command::Configure { id, rect, states } => configure(state, id, rect, states),
        Command::Stack(order) => {
            for id in order {
                if let Some(window) = find_window(state, id)
                    && state.space.elements().any(|w| *w == window)
                {
                    state.space.raise_element(&window, false);
                }
            }
            // The override-redirect X11 windows (a menu, a browser's permission bubble, a
            // tooltip) stay above the managed ones, in their own order, so they keep taking
            // the clicks aimed at them.
            let popups: Vec<Window> = state
                .space
                .elements()
                .filter(|w| w.x11_surface().is_some_and(|s| s.is_override_redirect()))
                .cloned()
                .collect();
            for window in popups {
                state.space.raise_element(&window, false);
            }
            state.refocus_pointer();
            mark_dirty(state);
        }
        Command::Focus(id) => {
            let target = id.and_then(|id| find_window(state, id));
            if let Some(wm) = state.wm.as_mut() {
                wm.focus = id;
            }
            // A shell surface holding the keyboard exclusively keeps it; the window the policy
            // focused takes the keyboard back when that surface lets it go.
            if exclusive_layer(state).is_none()
                && let Some(keyboard) = state.seat.get_keyboard()
            {
                let serial = next_serial();
                keyboard.set_focus(state, target.map(FocusTarget::Window), serial);
            }
        }
        Command::Close(id) => {
            if let Some(window) = find_window(state, id) {
                if let Some(toplevel) = window.toplevel() {
                    toplevel.send_close();
                }
                if let Some(surface) = window.x11_surface() {
                    let _ = surface.close();
                }
            }
        }
        Command::Frame { id, frame } => {
            set_frame(state, id, frame);
            mark_dirty(state);
        }
        Command::Overlay {
            key,
            rect,
            image,
            slice,
        } => {
            let pieces = overlay_pieces(&image, slice);
            if let Some(wm) = state.wm.as_mut() {
                wm.overlays.insert(
                    key,
                    Overlay {
                        rect,
                        slice,
                        pieces,
                    },
                );
            }
            mark_dirty(state);
        }
        Command::PlaceOverlay { key, rect } => {
            if let Some(overlay) = state.wm.as_mut().and_then(|wm| wm.overlays.get_mut(&key))
                && overlay.rect != rect
            {
                overlay.rect = rect;
                mark_dirty(state);
            }
        }
        Command::ClearOverlay(key) => {
            if let Some(wm) = state.wm.as_mut()
                && wm.overlays.remove(&key).is_some()
            {
                mark_dirty(state);
            }
        }
        Command::Cursor(name) => {
            let icon = if name == "default" {
                None
            } else {
                name.parse::<CursorIcon>().ok()
            };
            if let Some(wm) = state.wm.as_mut() {
                wm.cursor = icon;
            }
            let image = match icon {
                Some(icon) => CursorImageStatus::Named(icon),
                None => state
                    .current_cursor_icon
                    .clone()
                    .unwrap_or(CursorImageStatus::Named(CursorIcon::Default)),
            };
            state.send_cursor_image(&image);
            mark_dirty(state);
        }
        Command::Effect { id, transform } => {
            if let Some(wm) = state.wm.as_mut() {
                match transform {
                    Some(t) => {
                        wm.effects.insert(id, t);
                    }
                    None => {
                        wm.effects.remove(&id);
                        wm.ghosts.remove(&id);
                    }
                }
            }
            mark_dirty(state);
        }
        Command::WakeAt(at) => {
            if let Some(wm) = state.wm.as_mut() {
                wm.wake_at = Some(match wm.wake_at {
                    Some(current) => current.min(at),
                    None => at,
                });
            }
        }
        Command::Desktops { count, current } => {
            crate::wayland::workspace::set_desktops(state, count, current);
        }
        Command::Redraw => {
            for node in &mut state.output_nodes {
                if let Some(cap) = node.capture.as_mut() {
                    cap.needs_full_render = true;
                }
            }
            mark_dirty(state);
        }
    }
}

/// Draw `frame` around the window `id`, or none, and tell an X11 client the extents where they
/// changed.
///
/// A toolkit reads its window's frame from `_NET_FRAME_EXTENTS` and may hold back its own size
/// until the property says the frame is gone: SDL entering fullscreen with a frame ignores
/// every resize until then, and keeps drawing at the size it had.
fn set_frame(state: &mut AppState, id: WindowId, frame: Option<Frame>) {
    let before = frame_extents(state, id);
    let Some(wm) = state.wm.as_mut() else {
        return;
    };
    match frame {
        Some(frame) => {
            let mut previous = wm.frames.remove(&id).map(|f| f.parts).unwrap_or_default();
            let parts = frame
                .parts
                .iter()
                .map(|part| {
                    let source = part.source.map(|r| {
                        Rectangle::new(
                            (f64::from(r.x), f64::from(r.y)).into(),
                            (f64::from(r.w), f64::from(r.h)).into(),
                        )
                    });
                    let kept = previous
                        .iter()
                        .position(|p| Arc::ptr_eq(&p.pixels, &part.image.rgba))
                        .map(|i| previous.swap_remove(i));
                    let (buffer, alpha_mask) = match kept {
                        Some(prev) if prev.source == source => (prev.buffer, prev.alpha_mask),
                        Some(prev) => (
                            prev.buffer,
                            alpha_mask_of(
                                &part.image.rgba,
                                part.image.width,
                                part.image.height,
                                part.image.scale,
                                source,
                            ),
                        ),
                        None => (
                            buffer_of(&part.image),
                            alpha_mask_of(
                                &part.image.rgba,
                                part.image.width,
                                part.image.height,
                                part.image.scale,
                                source,
                            ),
                        ),
                    };
                    PartBuffer {
                        rect: part.rect,
                        source,
                        buffer,
                        pixels: part.image.rgba.clone(),
                        alpha_mask,
                    }
                })
                .collect();
            wm.frames.insert(
                id,
                FrameBuffers {
                    extents: frame.extents,
                    parts,
                },
            );
        }
        None => {
            wm.frames.remove(&id);
        }
    }
    if frame_extents(state, id) != before {
        crate::wayland::xwm::publish_frame(state, id);
    }
    sync_decoration_mode(state, id);
}

/// Tell an xdg client the decoration mode the policy settled on: server-side where it draws
/// a frame, client-side where the client wanted its own and none is drawn.
fn sync_decoration_mode(state: &mut AppState, id: WindowId) {
    use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
    let Some(window) = find_window(state, id) else {
        return;
    };
    let Some(toplevel) = window.toplevel() else {
        return;
    };
    let framed = state
        .wm
        .as_ref()
        .is_some_and(|wm| wm.frames.contains_key(&id));
    let preference = state
        .wm
        .as_ref()
        .and_then(|wm| wm.decorations.get(&id).copied())
        .unwrap_or_default();
    let mode = if framed || preference != Decoration::Client {
        Mode::ServerSide
    } else {
        Mode::ClientSide
    };
    let current = toplevel.with_committed_state(|c| c.and_then(|c| c.decoration_mode));
    if current != Some(mode) {
        toplevel.with_pending_state(|s| {
            s.decoration_mode = Some(mode);
        });
        toplevel.send_pending_configure();
    }
}

/// Place and size a window as the policy asked: an xdg configure for the size and states, a
/// Space mapping for the position, a Space unmapping for a minimized one or one on another
/// desktop, and the output's enter and leave as the window moves between outputs. A resizing
/// configure may be held ([`WmState::deferred`]); a move waits only on a configure that went out.
fn configure(state: &mut AppState, id: WindowId, rect: Rect, states: States) {
    let Some(window) = find_window(state, id) else {
        if let Some(wm) = state.wm.as_mut() {
            wm.rects.insert(id, rect);
            wm.states.insert(id, states);
        }
        return;
    };
    let toplevel = window.toplevel().cloned();
    if states.resizing && toplevel.is_some() {
        let now = Instant::now();
        if resize_due(state, id, now) > now {
            if let Some(wm) = state.wm.as_mut() {
                wm.deferred.insert(id, (rect, states));
            }
            flush_deferred(state, now);
            return;
        }
    }
    let Some(wm) = state.wm.as_mut() else {
        return;
    };
    wm.deferred.remove(&id);
    wm.rects.insert(id, rect);
    wm.states.insert(id, states);
    let in_space = state.space.elements().any(|w| *w == window);
    let hidden = state
        .wm
        .as_ref()
        .is_some_and(|wm| wm.hidden.contains_key(&id));
    let mut sent = None;
    if let Some(toplevel) = toplevel {
        toplevel.with_pending_state(|s| {
            s.size = (rect.w > 0 && rect.h > 0).then(|| (rect.w, rect.h).into());
            set_state(&mut s.states, XdgState::Maximized, states.maximized);
            set_state(&mut s.states, XdgState::Fullscreen, states.fullscreen);
            set_state(&mut s.states, XdgState::Activated, states.activated);
            set_state(&mut s.states, XdgState::Resizing, states.resizing);
            if states.maximized || states.fullscreen {
                set_state(&mut s.states, XdgState::TiledTop, true);
                set_state(&mut s.states, XdgState::TiledBottom, true);
                set_state(&mut s.states, XdgState::TiledLeft, true);
                set_state(&mut s.states, XdgState::TiledRight, true);
            } else {
                set_state(&mut s.states, XdgState::TiledTop, false);
                set_state(&mut s.states, XdgState::TiledBottom, false);
                set_state(&mut s.states, XdgState::TiledLeft, false);
                set_state(&mut s.states, XdgState::TiledRight, false);
            }
        });
        sent = toplevel.send_pending_configure();
    }
    if let Some(surface) = window.x11_surface() {
        crate::wayland::xwm::configure(surface, rect, states);
    }
    let awaited = match (sent, state.wm.as_mut()) {
        (Some(serial), Some(wm)) => {
            let now = Instant::now();
            wm.outstanding.insert(id, (serial, now));
            wm.configured_at.insert(id, now);
            Some(serial)
        }
        (None, Some(wm)) => wm.outstanding.get(&id).map(|(serial, _)| *serial),
        (_, None) => None,
    };
    if states.minimized || states.hidden {
        if in_space {
            state.space.unmap_elem(&window);
            if let Some(wm) = state.wm.as_mut() {
                wm.hidden.insert(id, window.clone());
            }
            state.refocus_pointer();
        }
    } else if in_space || hidden {
        let location = (rect.x, rect.y);
        let holds_edge = states.holds_right || states.holds_bottom;
        let awaits_size = in_space
            && awaited.is_some()
            && (holds_edge || state.space.element_location(&window) != Some(location.into()))
            && state
                .wm
                .as_ref()
                .and_then(|wm| wm.known.get(&id))
                .is_some_and(|known| {
                    known.w > 0 && known.h > 0 && (known.w != rect.w || known.h != rect.h)
                });
        if let Some(wm) = state.wm.as_mut() {
            wm.hidden.remove(&id);
            if let Some(serial) = awaited.filter(|_| awaits_size) {
                wm.pending_moves.insert(
                    id,
                    PendingMove {
                        rect,
                        holds_right: states.holds_right,
                        holds_bottom: states.holds_bottom,
                        serial,
                    },
                );
            } else {
                wm.pending_moves.remove(&id);
            }
        }
        if !awaits_size {
            relocate(state, &window, location);
            move_to_output_under(state, &window, rect);
            state.refocus_pointer();
        }
    }
    crate::wayland::foreign_toplevel::update(state, id);
    mark_dirty(state);
}

fn set_state(
    states: &mut smithay::wayland::shell::xdg::ToplevelStateSet,
    state: XdgState,
    on: bool,
) {
    if on {
        states.set(state);
    } else {
        states.unset(state);
    }
}

/// Keep the window's output tag and its surface's output enter and leave with the output the
/// client rectangle mostly lies on.
fn move_to_output_under(state: &mut AppState, window: &Window, rect: Rect) {
    let center = Point::<f64, Logical>::from((
        f64::from(rect.x) + f64::from(rect.w) / 2.0,
        f64::from(rect.y) + f64::from(rect.h) / 2.0,
    ));
    let Some(idx) = state.node_idx_under(center) else {
        return;
    };
    let node_id = state.output_nodes[idx]
        .owner
        .unwrap_or(state.output_nodes[idx].id);
    let Some(idx) = state.node_idx_for_id(node_id) else {
        return;
    };
    let old_id = window_output_id(window);
    if old_id == node_id {
        return;
    }
    let new_output = state.output_nodes[idx].output.clone();
    let old_output = state
        .node_idx_for_id(old_id)
        .map(|i| state.output_nodes[i].output.clone());
    if let Some(meta) = window_meta(window) {
        meta.output
            .store(node_id, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(surface) = window.wl_surface() {
        if let Some(old) = old_output {
            old.leave(&surface);
        }
        crate::wayland::frontend::show_on_output(&surface, &new_output);
    }
}

/// The client rectangle the policy configured a window to.
pub fn rect_of(state: &AppState, id: WindowId) -> Option<Rect> {
    state.wm.as_ref().and_then(|wm| wm.rects.get(&id).copied())
}

/// The states the policy configured a window to.
pub fn states_of(state: &AppState, id: WindowId) -> Option<States> {
    state.wm.as_ref().and_then(|wm| wm.states.get(&id).copied())
}

/// The effect a window is presented through, if one runs.
pub fn effect_of(state: &AppState, id: WindowId) -> Option<Transform> {
    state
        .wm
        .as_ref()
        .and_then(|wm| wm.effects.get(&id).copied())
}

/// Whether a window is hidden from the compositor's hit test: shaded or faded out.
pub fn hit_hidden(state: &AppState, window: &Window) -> bool {
    window_id(window)
        .and_then(|id| effect_of(state, id))
        .is_some_and(|t| t.alpha <= 0.0 || t.rect.h <= 0)
}

/// The render elements of a window's frame around a client area at `client_loc` (layout
/// coordinates), for an output at `origin` and `scale`.
pub fn frame_elements<R>(
    wm: Option<&WmState>,
    renderer: &mut R,
    id: WindowId,
    client_loc: Point<i32, Logical>,
    origin: Point<i32, Logical>,
    scale: f64,
    alpha: f32,
) -> Vec<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(frame) = wm.and_then(|wm| wm.frames.get(&id)) else {
        return elements;
    };
    for part in &frame.parts {
        let rect = part.rect;
        let loc = Point::<i32, Logical>::from((
            client_loc.x + rect.x - origin.x,
            client_loc.y + rect.y - origin.y,
        ));
        let location: Point<f64, Physical> = loc.to_f64().to_physical(Scale::from(scale));
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            location,
            &part.buffer,
            Some(alpha),
            part.source,
            Some((rect.w, rect.h).into()),
            Kind::Unspecified,
        ) {
            elements.push(element);
        }
    }
    elements
}

/// The render elements of every overlay that touches an output at `origin` of `size`
/// (logical), topmost first.
pub fn overlay_elements<R>(
    wm: Option<&WmState>,
    renderer: &mut R,
    origin: Point<i32, Logical>,
    size: smithay::utils::Size<i32, Logical>,
    scale: f64,
) -> Vec<MemoryRenderBufferRenderElement<R>>
where
    R: Renderer + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut elements = Vec::new();
    let Some(wm) = wm else {
        return elements;
    };
    let output = Rectangle::<i32, Logical>::new(origin, size);
    for overlay in wm.overlays.values().rev() {
        let rect = Rectangle::<i32, Logical>::new(
            (overlay.rect.x, overlay.rect.y).into(),
            (overlay.rect.w, overlay.rect.h).into(),
        );
        if !rect.overlaps(output) {
            continue;
        }
        let slice = overlay.slice;
        for piece in overlay.pieces.iter().rev() {
            let (x, w) = band_span(
                piece.column,
                overlay.rect.x,
                overlay.rect.w,
                slice.left,
                slice.right,
            );
            let (y, h) = band_span(
                piece.row,
                overlay.rect.y,
                overlay.rect.h,
                slice.top,
                slice.bottom,
            );
            if w <= 0 || h <= 0 {
                continue;
            }
            let loc = Point::<i32, Logical>::from((x - origin.x, y - origin.y));
            let location: Point<f64, Physical> = loc.to_f64().to_physical(Scale::from(scale));
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                location,
                &piece.buffer,
                Some(1.0),
                Some(piece.src),
                Some((w, h).into()),
                Kind::Unspecified,
            ) {
                elements.push(element);
            }
        }
    }
    elements
}

/// Pushes the precomputed alpha-trimmed physical-pixel rectangles of `frame`'s parts onto
/// `rects`, scaled by `factor` `(sx, sy)` around `client` `(x, y)` on the output at `origin` and
/// `scale`.
pub(crate) fn push_frame_chop(
    frame: &FrameBuffers,
    client: (f64, f64),
    factor: (f64, f64),
    origin: Point<i32, Logical>,
    scale: f64,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) {
    let (client_x, client_y) = client;
    let (sx, sy) = factor;
    for part in &frame.parts {
        if part.alpha_mask.is_empty()
            || part.alpha_mask.width() == 0
            || part.alpha_mask.height() == 0
            || part.rect.w <= 0
            || part.rect.h <= 0
        {
            continue;
        }
        let dst_x = (client_x + f64::from(part.rect.x) * sx - f64::from(origin.x)) * scale;
        let dst_y = (client_y + f64::from(part.rect.y) * sy - f64::from(origin.y)) * scale;
        let dst_w = f64::from(part.rect.w) * sx * scale;
        let dst_h = f64::from(part.rect.h) * sy * scale;
        let mx = dst_w / f64::from(part.alpha_mask.width());
        let my = dst_h / f64::from(part.alpha_mask.height());
        for r in part.alpha_mask.iter_rects() {
            let px0 = (dst_x + f64::from(r.x) * mx).floor() as i32;
            let py0 = (dst_y + f64::from(r.y) * my).floor() as i32;
            let px1 = (dst_x + f64::from(r.x + r.w) * mx).ceil() as i32;
            let py1 = (dst_y + f64::from(r.y + r.h) * my).ceil() as i32;
            if px1 > px0 && py1 > py0 {
                rects.push((px0, py0, px1 - px0, py1 - py0));
            }
        }
    }
}

/// Pushes the precomputed alpha-trimmed physical-pixel rectangles of `overlay`'s 9-sliced pieces
/// onto `rects` for the output at `origin` and `scale`.
pub(crate) fn push_overlay_chop(
    overlay: &Overlay,
    origin: Point<i32, Logical>,
    scale: f64,
    rects: &mut Vec<(i32, i32, i32, i32)>,
) {
    let slice = overlay.slice;
    for piece in &overlay.pieces {
        if piece.alpha_mask.is_empty()
            || piece.alpha_mask.width() == 0
            || piece.alpha_mask.height() == 0
        {
            continue;
        }
        let (x, w) = band_span(
            piece.column,
            overlay.rect.x,
            overlay.rect.w,
            slice.left,
            slice.right,
        );
        let (y, h) = band_span(
            piece.row,
            overlay.rect.y,
            overlay.rect.h,
            slice.top,
            slice.bottom,
        );
        if w <= 0 || h <= 0 {
            continue;
        }
        let dst_x = f64::from(x - origin.x) * scale;
        let dst_y = f64::from(y - origin.y) * scale;
        let mx = (f64::from(w) * scale) / f64::from(piece.alpha_mask.width());
        let my = (f64::from(h) * scale) / f64::from(piece.alpha_mask.height());
        for r in piece.alpha_mask.iter_rects() {
            let px0 = (dst_x + f64::from(r.x) * mx).floor() as i32;
            let py0 = (dst_y + f64::from(r.y) * my).floor() as i32;
            let px1 = (dst_x + f64::from(r.x + r.w) * mx).ceil() as i32;
            let py1 = (dst_y + f64::from(r.y + r.h) * my).ceil() as i32;
            if px1 > px0 && py1 > py0 {
                rects.push((px0, py0, px1 - px0, py1 - py0));
            }
        }
    }
}

/// The frame's extents around a window, zero without one.
pub fn frame_extents(state: &AppState, id: WindowId) -> Extents {
    state
        .wm
        .as_ref()
        .and_then(|wm| wm.frames.get(&id))
        .map(|f| f.extents)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A sliced picture is cut into nine pieces whose bands tile any rectangle with the borders
    /// at their size, the middle read a logical pixel inside each border; an unsliced one is
    /// one piece stretched whole.
    #[test]
    fn a_sliced_overlay_keeps_its_borders_and_stretches_its_middle_from_within() {
        let image = Image {
            width: 40,
            height: 24,
            scale: 2,
            rgba: Arc::from(vec![0u8; 40 * 24 * 4]),
        };
        let slice = Extents {
            top: 4,
            left: 6,
            right: 8,
            bottom: 4,
        };
        let pieces = overlay_pieces(&image, slice);
        assert_eq!(pieces.len(), 9);
        let middle = pieces
            .iter()
            .find(|p| p.column == Band::Middle && p.row == Band::Middle)
            .unwrap();
        assert_eq!(
            middle.src,
            Rectangle::new((1.0, 1.0).into(), (4.0, 2.0).into())
        );
        let rect = Rect::new(100, 50, 300, 200);
        let columns: Vec<(i32, i32)> = [Band::Start, Band::Middle, Band::End]
            .iter()
            .map(|b| band_span(*b, rect.x, rect.w, slice.left, slice.right))
            .collect();
        assert_eq!(columns, vec![(100, 6), (106, 286), (392, 8)]);
        let whole = overlay_pieces(&image, Extents::default());
        assert_eq!(whole.len(), 1);
        assert_eq!(
            band_span(Band::Middle, rect.y, rect.h, 0, 0),
            (rect.y, rect.h)
        );
    }
}
