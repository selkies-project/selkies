/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Headless Smithay compositor that stands in for a real display server so ordinary Wayland
//! clients have somewhere to render — their composited output is exactly what the capture pipeline
//! reads back and H.264-encodes. There is no monitor, KMS, or libinput in this process, so
//! everything a desktop session normally receives from hardware — an output to map windows onto, a
//! seat to deliver input to, a clipboard to share — this frontend has to synthesize itself.
//!
//! This module owns `AppState`, the single context threaded through every Smithay protocol
//! handler, and implements those handlers: `wl_compositor` commit handling with the window
//! map/configure/focus state machine, seat/keyboard/pointer/touch routing through `FocusTarget`,
//! clipboard and primary-selection bridging to Python, and the xdg-shell / layer-shell /
//! xdg-activation / decoration / fractional-scale / dmabuf wiring. It also resolves cursor images
//! to PNG for the Python callback and provides the serial and monotonic-time helpers the input
//! path stamps onto events.

use std::borrow::Cow;
use std::fs::File;
use std::time::{Duration, Instant};

use gbm::{BufferObject, Device as RawGbmDevice};
use std::sync::Mutex;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use smithay::backend::renderer::utils::{RendererSurfaceState, RendererSurfaceStateUserData};
use smithay::backend::input::InputTime;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{ Buffer, Fourcc};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::{
    Bind, ExportMem, gles::GlesRenderer, pixman::PixmanRenderer, ImportDma,
};
use smithay::backend::allocator::Modifier;
use smithay::backend::drm::DrmNode;
use smithay::output::WeakOutput;
use smithay::wayland::image_capture_source::{
    ImageCaptureSource, ImageCaptureSourceHandler, ImageCaptureSourceState,
    OutputCaptureSourceHandler, OutputCaptureSourceState,
};
use smithay::wayland::image_copy_capture::{
    BufferConstraints, CaptureFailureReason, DmabufConstraints, Frame as CopyFrame,
    FrameRef as CopyFrameRef, ImageCopyCaptureHandler, ImageCopyCaptureState,
    Session as CopySession, SessionRef as CopySessionRef,
};
use smithay::input::dnd::{DnDGrab, DndFocus, GrabType, Source};
use std::sync::Arc;
use crate::wayland::cursor::{
    Cursor, CursorJob, CursorSender, is_sprite_sized, shm_sprite,
};
use crate::wayland::keymap::KeymapPolicy;
use smithay::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
    zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
    zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
};
use smithay::reexports::wayland_server::{DataInit, Dispatch, GlobalDispatch, New};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::pointer_warp::{PointerWarpHandler, PointerWarpManager};
use smithay::reexports::wayland_server::protocol::wl_pointer::WlPointer;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, PointerConstraint, PointerConstraintsHandler, PointerConstraintsState,
};
use smithay::input::pointer::PointerHandle;
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::desktop::utils::under_from_surface_tree;
use smithay::desktop::{PopupKind, PopupManager, WindowSurfaceType};
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::wayland::shell::xdg::decoration::{
    XdgDecorationHandler, XdgDecorationState,
};
use smithay::desktop::{layer_map_for_output, LayerSurface as DesktopLayerSurface};
use smithay::wayland::shell::wlr_layer::{
    WlrLayerShellHandler, WlrLayerShellState, Layer as WlrLayer, LayerSurface as WlrLayerSurface,
};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use smithay::wayland::selection::wlr_data_control::{DataControlHandler, DataControlState};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::keyboard_shortcuts_inhibit::{
    KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState, KeyboardShortcutsInhibitor,
};

use smithay::{
    delegate_dispatch2,
    desktop::{Space, Window},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageAttributes, CursorImageStatus, Focus,
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData, MotionEvent, PointerGrab,
            PointerInnerHandle, PointerTarget, RelativeMotionEvent,
        },
        touch::{DownEvent, FrameMarker, OrientationEvent, ShapeEvent, TouchTarget, UpEvent},
    },
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::{xdg_toplevel::State as XdgState, xdg_wm_base},
        wayland_server::{
            Client, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId, ObjectId},
            protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
        },
    },
    utils::{Clock, IsAlive, Logical, Monotonic, Point, Rectangle, Serial},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            SurfaceAttributes, TraversalAction, get_role, with_states, with_surface_tree_downward,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState},
        output::{OutputHandler, OutputManagerState},
        seat::WaylandFocus,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
                request_data_device_client_selection, set_data_device_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XDG_POPUP_ROLE, XdgPopupSurfaceData,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
        shm::{BufferAccessError, ShmHandler, ShmState, with_buffer_contents},
    },
};

use crate::CaptureSettings;
use crate::encoders::FrameEncoder;
use crate::encoders::overlay::OverlayState;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};

static SERIAL_COUNTER: AtomicU32 = AtomicU32::new(1);

/// Hand out the next unique, monotonically increasing Wayland event serial.
///
/// Wayland tags each event with a serial so clients and Smithay can prove a request was caused
/// by a specific event (popup grab, selection change). Every injected input event draws a fresh
/// value from this process-wide atomic counter.
///
/// # Returns
///
/// A new [`Serial`] value.
pub fn next_serial() -> Serial {
    Serial::from(SERIAL_COUNTER.fetch_add(1, Ordering::SeqCst))
}

/// Timestamp for injected input events, from `CLOCK_MONOTONIC` at microsecond granularity.
///
/// The seat hands clients the wrapping millisecond count the core protocol carries and the
/// relative-pointer protocol the full microseconds, both read from this one sample.
pub fn wayland_time() -> InputTime {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    InputTime::from_micros(
        (ts.tv_sec as u64)
            .wrapping_mul(1_000_000)
            .wrapping_add((ts.tv_nsec as u64) / 1_000),
    )
}

use crate::pace::{FramePace, TickTrigger};

/// A zero-copy session's encoder, shared between the event loop and the encode thread that
/// drives it; empty once it was taken back or given up.
pub type ZeroCopyEncoder = Arc<Mutex<Option<FrameEncoder>>>;

/// One capture pipeline bound to one output (display id): its settings, encoder set,
/// frame pools, delivery thread, and per-stream bookkeeping. Exactly one capture may run per
/// output; all fields mirror the pipeline strategy documented on [`AppState`], instantiated
/// per display.
pub struct WlCapture {
    pub settings: CaptureSettings,
    /// The frame sink, shared with the delivery thread. Kept here so a reconfigure the
    /// calloop performs on its own (a host that kept a different mode) can respawn delivery
    /// with the same consumer; `None` for a recorder-owned capture.
    pub callback: Option<Arc<dyn crate::sink::FrameSink>>,
    /// Zero-copy GPU session (GLES render + same-GPU dmabuf encode), driven by the encode
    /// thread on `gpu_pool`'s targets and taken back by a restart (`crate::wayland::thread::ZeroCopySession`);
    /// `None` whenever a readback path is active for this display.
    pub zero_copy: Option<ZeroCopyEncoder>,
    /// The zero-copy session's render targets, handed between the calloop, which composites
    /// into one, and the encode thread, which encodes it in place; `gpu_ring` owns them.
    pub gpu_pool: Option<Arc<crate::wayland::thread::WlFramePool<Dmabuf>>>,
    pub gpu_ring: Vec<(BufferObject<()>, Dmabuf)>,
    /// A quiet host's GPU frame copied out of the stream's buffer (`detach_retained_gpu`).
    pub host_still: Option<(BufferObject<()>, Dmabuf)>,
    /// Host frames replaced while a frame in flight to the encode thread still reads them,
    /// each with the count of recycled frames (`WlEncodeStats::recycled`) after which it is
    /// free to go back to the host; `published` counts the frames handed over.
    pub host_inflight: Vec<(u64, crate::wayland::host::HostFrame)>,
    /// Client buffers encoded as they stood (`crate::wayland::thread::scanout_candidate`), each held, so its
    /// client is not told to draw into it again, until the recycled count passes the frame
    /// that reads it, as `host_inflight` holds host frames.
    pub scanout_inflight: Vec<(u64, smithay::backend::renderer::utils::Buffer)>,
    /// Whether the last frame was encoded from a client's buffer, else why it was composited,
    /// so only a change is logged; `None` before the first frame.
    pub direct: Option<Result<(), &'static str>>,
    /// The ticks in a row whose zero-copy render target the renderer refused to bind
    /// (`crate::wayland::thread::note_target_bind`).
    pub target_bind_refusals: u32,
    pub published: u64,
    /// The frame count of the last publish that encodes the retained host frame.
    pub host_retained_use: u64,
    pub recording_sink: Option<Arc<crate::recording_sink::RecordingSink>>,
    pub deliver_tx: Option<std::sync::mpsc::SyncSender<crate::sink::Delivery>>,
    pub deliver_join: Option<std::thread::JoinHandle<()>>,
    /// Raised at teardown so the deliver thread stops calling the sink and
    /// only drains: its exit is then bounded by the one in-flight call.
    pub deliver_discard: Option<Arc<AtomicBool>>,
    pub encode_pool: Option<Arc<crate::wayland::thread::WlFramePool>>,
    pub encode_join: Option<std::thread::JoinHandle<Option<FrameEncoder>>>,
    pub encode_controls: Arc<crate::wayland::thread::WlEncodeControls>,
    pub encode_stats: Arc<crate::wayland::thread::WlEncodeStats>,
    /// What this capture streams and how, for `ScreenCapture::stream_info`.
    pub report: Arc<crate::report::StreamReport>,
    pub pool_last_render: Vec<u64>,
    pub render_seq: u64,
    pub pool_content_gen: Vec<u64>,
    pub content_gen: u64,
    pub frame_counter: u16,
    pub pending_force_idr: bool,
    pub needs_full_render: bool,
    /// A full render is due for a client's key frame alone (`request_client_idr`).
    pub client_redraw: bool,
    /// One frame a period, a change taking its period's frame as it lands, and the extra frames
    /// a change in a taken period may spend (`FramePace::windowed`), as the X11 captures pace.
    pub pace: FramePace,
    /// A change (a client's commit, input, a host frame) found its period's frame taken and
    /// waits for the next period to open (`serve_changes`); any frame rendered clears it.
    pub change_pending: bool,
    /// The clients, by the surface their frame callbacks go out through ([`callback_root`]),
    /// whose commit is not rendered yet ([`Self::note_commit`]): their callbacks wait for its
    /// render (`answer_frame_callbacks`), every other client's go out on the boundary, and input
    /// and the compositor's own changes hold back none.
    pub pending_commits: Vec<ObjectId>,
    /// When the last change arrived ([`Self::note_change`]).
    pub last_change: Option<Instant>,
    /// A pending change held for the next change (`FramePace::merge_until`): since when, and
    /// until when at most; any frame rendered clears it.
    pub merge_hold: Option<(Instant, Instant)>,
    /// Since when the next frame waits for room on its consumers' paths (`Self::waits_for_room`).
    pub room_hold: Option<Instant>,
    /// Host capture: the damage and the host's stamp of the host's frame a hold began on, taken
    /// as the display's content without a frame (`serve_changes`) so the host has a buffer to
    /// copy its next frame into; the next frame rendered publishes it with that damage, the
    /// hold's end among them.
    pub host_merged: Option<(Vec<Rectangle<i32, smithay::utils::Physical>>, i64)>,
    /// Until when a quiet host's retained frame goes on being encoded (`crate::wayland::thread::HOST_REFINE_S`).
    pub host_refine_until: Option<Instant>,
    /// The window boundary whose frame callbacks went out (`answer_frame_callbacks`).
    pub callbacks_at: Option<Instant>,
    /// The clients a boundary's frame callbacks skipped for their commit still pending at it,
    /// answered by the render that shows it.
    pub owed_callbacks: Vec<ObjectId>,
    /// Each client's last commit and the average spacing of its commits, by
    /// [`callback_root`], from which the client drawing at the cadence is read
    /// ([`Self::follows_source`]).
    pub commit_rhythm: Vec<(ObjectId, Instant, Option<Duration>)>,
    /// The client drawing at the cadence that the capture's frames follow while it does.
    pub source: Option<ObjectId>,
}

/// How long past a source's last frame its next one is waited for, in periods, before the
/// changes waiting on it are paced as on any other screen.
const SOURCE_WAIT_PERIODS: f64 = 1.25;
/// The average spacing of a client's commits, in periods, that counts as drawing at the
/// cadence: one a boundary, as a client drawing on frame callbacks does, a missed callback now
/// and then included. No sooner than the pacing's own bound on the rate (a thirty-second over
/// the cadence), so following a client never raises the display's rate, and no slower than an
/// eighth of a period, so a client drawing at a lower rate of its own (a 50 fps video on a 60 fps
/// display) is not followed and the display keeps its cadence.
const SOURCE_SPACING: (f64, f64) = (1.0 - 1.0 / 32.0, 1.0 + 1.0 / 8.0);
/// How long a client's commits are remembered for reading its rhythm.
const RHYTHM_MEMORY: Duration = Duration::from_secs(1);

/// The surface a commit on `surface` is answered through: the root of its subsurface tree, and
/// for a popup the toplevel or layer surface it opens from, whose `send_frame` reaches its
/// popups and subsurfaces too.
pub fn callback_root(popups: &PopupManager, surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
        root = parent;
    }
    match popups.find_popup(&root) {
        Some(kind) => smithay::desktop::find_popup_root_surface(&kind).unwrap_or(root),
        None => root,
    }
}

/// Puts every surface drawn from `root` on `output` at its scale: the surface, its subsurfaces and
/// its popups with theirs enter the output and take its preferred buffer scale, and each
/// fractional scale object among them its preferred scale, wherever in the tree the client bound
/// one (Firefox binds it on a subsurface of its toplevel).
pub fn show_on_output(root: &WlSurface, output: &Output) {
    let scale = output.current_scale().fractional_scale();
    let popups =
        PopupManager::popups_for_surface(root).map(|(popup, _)| popup.wl_surface().clone());
    for tree in std::iter::once(root.clone()).chain(popups) {
        with_surface_tree_downward(
            &tree,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                output.enter(surface);
                smithay::wayland::compositor::send_surface_state(
                    surface,
                    states,
                    scale.ceil() as i32,
                    smithay::utils::Transform::Normal,
                );
                smithay::wayland::fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(scale);
                });
            },
            |_, _, _| true,
        );
    }
}

/// Whether `output` shows the client whose callbacks go out through `root`: one of its windows
/// or layer surfaces, as `answer_frame_callbacks` reaches them.
fn shows_surface(space: &Space<Window>, output: &Output, root: &WlSurface) -> bool {
    space
        .elements_for_output(output)
        .any(|w| w.wl_surface().is_some_and(|s| *s == *root))
        || layer_map_for_output(output)
            .layers()
            .any(|l| l.wl_surface() == root)
}

impl WlCapture {
    /// A change arrived: a client's commit, input, or a host frame.
    pub fn note_change(&mut self) {
        self.change_pending = true;
        self.last_change = Some(Instant::now());
    }

    /// A client this capture's output shows committed new content ([`Self::note_change`]);
    /// `root` is the surface its frame callbacks go out through ([`callback_root`]), and
    /// `on_root` says the commit was on that surface itself, the one commit of the client's
    /// frame its rhythm is read from: its subsurfaces and popups commit beside it.
    pub fn note_commit(&mut self, root: &ObjectId, on_root: bool) {
        self.note_change();
        if !self.pending_commits.contains(root) {
            self.pending_commits.push(root.clone());
        }
        if !on_root {
            return;
        }
        let now = Instant::now();
        self.commit_rhythm
            .retain(|(_, at, _)| now.saturating_duration_since(*at) < RHYTHM_MEMORY);
        match self.commit_rhythm.iter_mut().find(|(id, _, _)| id == root) {
            Some((_, at, spacing)) => {
                let dt = now.saturating_duration_since(*at);
                *spacing = Some(spacing.map_or(dt, |avg| avg.mul_f64(0.875) + dt.mul_f64(0.125)));
                *at = now;
            }
            None => self.commit_rhythm.push((root.clone(), now, None)),
        }
    }

    /// When `client` last committed, if it draws at the cadence of `period`: its commits come
    /// a period apart on average ([`SOURCE_SPACING`]), and the last is younger than
    /// [`SOURCE_WAIT_PERIODS`].
    fn paced_at(&self, client: &ObjectId, period: Duration, now: Instant) -> Option<Instant> {
        let (fastest, slowest) = SOURCE_SPACING;
        self.commit_rhythm
            .iter()
            .find(|(id, _, _)| id == client)
            .filter(|(_, at, spacing)| {
                spacing
                    .is_some_and(|s| s >= period.mul_f64(fastest) && s <= period.mul_f64(slowest))
                    && now.saturating_duration_since(*at) < period.mul_f64(SOURCE_WAIT_PERIODS)
            })
            .map(|(_, at, _)| *at)
    }

    /// Whether a render for `trigger` follows the client drawing at the cadence: `Some(true)`
    /// renders now, `Some(false)` waits for that client's next frame, and `None` leaves it to
    /// the pacing.
    ///
    /// A client drawing on frame callbacks at the cadence already gives the display its frame
    /// rate, one commit a boundary, so its commit is rendered as it lands, and everything else
    /// (input, another client's commit, the compositor's own change) goes out with its next
    /// frame rather than rendering on its own. The window pacing (`FramePace::windowed`) is
    /// for sources on a clock of their own: here, a change taking the window ahead of the
    /// client's frame, an extra frame, or a hold of the client's own commit for a next frame it
    /// cannot draw until it is answered, each moves its frames off the boundaries its callbacks
    /// keep, and it loses frames until its rhythm is back. A source that misses its next frame
    /// by [`SOURCE_WAIT_PERIODS`] leaves the changes to the pacing, and one source is followed
    /// while it keeps the cadence.
    pub fn follows_source(
        &mut self,
        trigger: TickTrigger,
        period: Duration,
        now: Instant,
    ) -> Option<bool> {
        if trigger == TickTrigger::Timer {
            return None;
        }
        if self
            .source
            .as_ref()
            .is_none_or(|s| self.paced_at(s, period, now).is_none())
        {
            self.source = self
                .commit_rhythm
                .iter()
                .map(|(id, _, _)| id)
                .find(|id| self.paced_at(id, period, now).is_some())
                .cloned();
        }
        let source = self.source.as_ref()?;
        Some(self.pending_commits.contains(source))
    }

    /// Until when a pending change waits for the source's next frame ([`Self::follows_source`]).
    fn source_wait(&self, period: Duration, now: Instant) -> Option<Instant> {
        let source = self.source.as_ref()?;
        if self.pending_commits.contains(source) {
            return None;
        }
        self.paced_at(source, period, now)
            .map(|at| at + period.mul_f64(SOURCE_WAIT_PERIODS))
    }

    /// Until when a stream thinner than its display (`CaptureSettings::thins_stream`) holds
    /// its next frame (`FramePace::thinned_until`). None where it may render now.
    ///
    /// The display keeps its own period for everything its clients see (the windows, the
    /// frame callbacks on their boundaries, the output's refresh), and only the frames it
    /// renders and encodes are thinned, so an application drawing on frame callbacks keeps the
    /// display's rate whatever the stream's: one whose clock is its frames (a game stepping
    /// once a frame) would otherwise run as much slower.
    pub fn stream_hold(&self, now: Instant) -> Option<Instant> {
        if !self.settings.thins_stream() {
            return None;
        }
        self.pace
            .thinned_until(crate::frame_period(self.settings.target_fps), now)
    }

    /// Whether the next frame waits at `now` for room on its consumers' paths
    /// (`CaptureSettings::frame_room`), as the X11 capture's does: no longer than
    /// `FRAME_ROOM_WAIT`, and not where `keyed`, a key frame being asked for. `last` is the
    /// last frame coded.
    pub fn waits_for_room(
        &mut self,
        last: Option<crate::CodedFrame>,
        keyed: bool,
        now: Instant,
    ) -> bool {
        if keyed || last.is_none_or(|last| self.settings.frame_room.takes(last)) {
            self.room_hold = None;
            return false;
        }
        now.saturating_duration_since(*self.room_hold.get_or_insert(now)) < crate::FRAME_ROOM_WAIT
    }

    /// A frame was rendered: whatever was pending is on it.
    pub fn changes_rendered(&mut self) {
        self.change_pending = false;
        self.pending_commits.clear();
        self.merge_hold = None;
        self.room_hold = None;
    }

    /// Whether the pending change waits for the next one at `now` rather than taking the
    /// frame its pacing allows: held for a source's next frame (`FramePace::merge_until`) until
    /// another change arrives or the hold's time is up.
    pub fn holds_change(&mut self, period: std::time::Duration, now: Instant) -> bool {
        if self.merge_hold.is_none() {
            self.merge_hold = self.pace.merge_until(period, now).map(|until| (now, until));
        }
        self.merge_hold.is_some_and(|(since, until)| {
            now < until && self.last_change.is_none_or(|at| at <= since)
        })
    }

    /// When the event loop next has to wake for this capture: the end of a hold where a change
    /// is held, else what the pacing says (`FramePace::next_wake`). A hold never sleeps past the
    /// next window boundary either, where the clients' frame callbacks go out. A stream thinner
    /// than its display wakes for its next frame (`Self::stream_hold`) and for the boundaries
    /// before it (`FramePace::thinned_wake`).
    pub fn next_wake(&self, period: std::time::Duration, now: Instant) -> Instant {
        if self.stream_hold(now).is_some() {
            let stream = crate::frame_period(self.settings.target_fps);
            return self.pace.thinned_wake(period, stream, now);
        }
        if self.change_pending
            && let Some(until) = self.source_wait(period, now)
        {
            return until.min(self.pace.next_wake(period, now, false));
        }
        match self.merge_hold {
            Some((_, until)) if self.change_pending => {
                until.min(self.pace.next_wake(period, now, false))
            }
            _ => self.pace.next_wake(period, now, self.change_pending),
        }
    }

    /// Arm a keyframe on whichever path is live, plus a full render so a static
    /// screen still produces the frame. Exactly ONE flag is set: the pool encode
    /// loop consumes the atomic, every other path consumes `pending_force_idr` —
    /// setting both would leave one armed forever (the host-mode idle gate polls
    /// them every tick, so a stuck flag disables idle skipping for the session).
    pub fn request_idr(&mut self) {
        if self.pooled() {
            self.encode_controls
                .force_idr
                .store(true, Ordering::Relaxed);
        } else {
            self.pending_force_idr = true;
        }
        self.needs_full_render = true;
    }

    /// A key frame for a client (`request_idr`), whose full render is known to redraw a picture
    /// that stands where nothing changed since the last frame.
    pub fn request_client_idr(&mut self) {
        let owed = self.needs_full_render;
        self.request_idr();
        self.needs_full_render = owed;
        self.client_redraw = true;
    }

    /// Leave frame `frame_id` and every frame after it out of the predictions, for a client that
    /// lost it or a sender that withheld it (`withheld`): handed to the encode thread, which
    /// applies it ahead of its next encode. An encoder that cannot codes a keyframe instead.
    pub fn invalidate_reference(&mut self, frame_id: u16, withheld: bool) {
        use crate::encoders::reference::ReferenceReport;
        self.take_report(if withheld {
            ReferenceReport::Withheld(frame_id)
        } else {
            ReferenceReport::Lost(frame_id)
        });
    }

    /// Note that every consumer holds frame `frame_id`, or where not `held` was sent it
    /// (`ReferenceWindow::acknowledge`), handed on as `invalidate_reference` hands a loss.
    pub fn acknowledge_reference(&mut self, frame_id: u16, held: bool) {
        use crate::encoders::reference::ReferenceReport;
        self.take_report(if held {
            ReferenceReport::Held(frame_id)
        } else {
            ReferenceReport::Sent(frame_id)
        });
    }

    fn take_report(&mut self, report: crate::encoders::reference::ReferenceReport) {
        if self.pooled() {
            self.encode_controls
                .reference_reports
                .lock()
                .unwrap()
                .push(report);
        }
    }

    /// Whether an encode thread runs this capture's encodes (a readback pool or the
    /// zero-copy session's): every one does once its delivery is up.
    pub fn pooled(&self) -> bool {
        self.encode_pool.is_some() || self.gpu_pool.is_some()
    }
}

/// One virtual output and everything sized to it: the Smithay `Output` + its advertised
/// global, its layout position, the damage tracker, render targets, and the (at most one)
/// capture bound to it. `id` is the Python-facing display key; id 0 is the primary
/// HEADLESS-1 output, which is never destroyed.
pub struct OutputNode {
    pub id: u32,
    pub output: Output,
    /// The wl_output global this node published, and `None` for a view: a view
    /// captures a rectangle of another node's output rather than a screen of its
    /// own, so it publishes nothing and the session sees one screen for all the
    /// views over it. That is what keeps a pointer grab -- a window drag -- inside
    /// one surface as it crosses from one display to the next.
    pub global: Option<GlobalId>,
    /// The node whose output this one is a view of; `None` when it owns its output.
    pub owner: Option<u32>,
    /// The rectangle size a view's damage tracker was built for, so a display that
    /// changes resolution rebuilds it rather than tracking damage for the old one.
    pub view_size: (i32, i32),
    /// The scale the view's tracker maps windows with; a screen's tracker follows its output.
    pub view_scale: f64,
    /// Layout offset: the output's logical position in the Space AND its physical offset
    /// for absolute input injection. The two coincide at scale 1; with mixed scales the
    /// caller must place outputs so neither the logical nor the physical rectangles
    /// overlap.
    pub pos: (i32, i32),
    pub damage_tracker: OutputDamageTracker,
    /// What changed on the output between one software-rendered frame and the next, apart
    /// from `damage_tracker`'s answer, which is what the buffer rendered into has to have
    /// repainted: that render goes straight into a pool buffer, and one the encoder held
    /// through a slow frame is older than the tracker's history, so repainting it damages
    /// the whole output though nothing on it changed. Built on the first such frame, and
    /// again after the output changes size.
    pub content_tracker: Option<OutputDamageTracker>,
    /// Host-side scratch target: pixman throttle path renders here, GLES screenshots read
    /// back here.
    pub frame_buffer: Vec<u8>,
    /// GPU render target for this output (GLES mode): the GBM BO and its dmabuf export.
    pub offscreen_buffer: Option<(BufferObject<()>, Dmabuf)>,
    /// Watermark overlay for THIS output: loaded at the output's scale, positioned (and,
    /// for the bouncing anchor, animated) against the output's own frame dimensions.
    pub overlay_state: OverlayState,
    pub capture: Option<WlCapture>,
    /// Monotonic count of frames reported presented through wp_presentation.
    pub frame_seq: u64,
    /// Whether the render target already holds a fully composited frame, so a
    /// capture-less render (screenshot, copy-capture client) may use buffer age
    /// instead of redrawing everything. Cleared whenever the target is replaced.
    pub target_seeded: bool,
    /// Deadline for this output's post-reconfigure content hold. While it is set, the
    /// display composites but does not publish: a resized or freshly created output paints
    /// its clear color wherever a client has not yet answered the new size, and that gray
    /// must not reach the stream. Cleared by the first tick a client covers the output, and
    /// by the deadline for one that never does.
    pub content_hold_until: Option<Instant>,
}

/// A host-capture layout request in flight for one display: the epoch of the apply it
/// rode on, when it was issued, the size the capture was configured for, and the geometry
/// readers parked behind it, answered once the host has decided so they report the size
/// actually captured (the realized-geometry barrier).
pub struct PendingHostLayout {
    pub epoch: u64,
    pub issued: std::time::Instant,
    pub want: (i32, i32),
    pub geometry_waiters: Vec<std::sync::mpsc::Sender<(i32, i32, f64)>>,
}

/// One ext-image-copy-capture session: an external client capturing one of this
/// compositor's outputs. A requested frame parks in `pending` until the render loop
/// has content for it, so delivery happens at most once per composited frame and an
/// unchanged screen holds the frame instead of duplicating it.
pub struct OutputCopySession {
    pub session: CopySession,
    pub output: WeakOutput,
    pub pending: Option<CopyFrame>,
    /// The first frame of a session ships without waiting for damage; only
    /// afterwards does an unchanged screen hold the frame.
    pub delivered_once: bool,
}

/// Every window placed on `display_id` and actually composited there. Keyed off the window's
/// own output tag rather than the Space's output map, which only catches up on the next
/// `Space::refresh`; a parked window carries the tag but is mapped clear of every output.
pub fn windows_on_output(space: &Space<Window>, display_id: u32) -> impl Iterator<Item = &Window> {
    space.elements().filter(move |w| {
        window_output_id(w) == display_id
            && !window_meta(w)
                .map(|m| m.parked.load(Ordering::Relaxed))
                .unwrap_or(false)
    })
}

/// Whether a client on this display has COMMITTED content spanning the whole output. Under
/// forced fullscreen a window answers its configure at the output's logical size, so one
/// still carrying its pre-configure size reads as not covering and holds the display's frames.
pub fn output_content_covers(
    space: &Space<Window>,
    display_id: u32,
    logical_w: f64,
    logical_h: f64,
) -> bool {
    windows_on_output(space, display_id).any(|w| {
        let size = w.geometry().size;
        f64::from(size.w) >= logical_w && f64::from(size.h) >= logical_h
    })
}

impl OutputNode {
    /// The output's logical geometry in layout coordinates: origin plus mode/scale-derived
    /// logical size. A view's size is its own rectangle -- the mode belongs to the
    /// screen it is cut from.
    pub fn logical_geometry(&self) -> Option<Rectangle<i32, Logical>> {
        let scale = self.output.current_scale().fractional_scale();
        let (w, h) = if self.owner.is_some() {
            self.capture
                .as_ref()
                .map(|c| (c.settings.width, c.settings.height))
                .unwrap_or(self.view_size)
        } else {
            let mode = self.output.current_mode()?;
            (mode.size.w, mode.size.h)
        };
        Some(Rectangle::new(
            Point::from(self.pos),
            (
                (f64::from(w) / scale).round() as i32,
                (f64::from(h) / scale).round() as i32,
            )
                .into(),
        ))
    }
}

pub(crate) static NEXT_WINDOW_ID: AtomicU32 = AtomicU32::new(1);

/// Per-window bookkeeping carried in the window's user-data map: a stable numeric id the
/// Python side addresses the window by, the display id of the output it is placed on, and
/// whether that output has been chosen yet.
pub struct WindowMeta {
    pub id: u32,
    pub output: AtomicU32,
    /// Set once the first commit has picked the window's output. The choice cannot key off
    /// xdg's `initial_configure_sent`: a client that negotiates xdg-decoration (every
    /// wlroots-based nested compositor, GTK, and Qt) is answered with a configure before it
    /// ever commits, which would leave every window on the pointer's output.
    pub placed: AtomicBool,
    /// Set while the window is mapped outside every output, tagged to the output it will
    /// take once one exists. See `park_window`.
    pub parked: AtomicBool,
}

/// Where a parked window is mapped: clear of every output, so it is composited into none of
/// them. Layout offsets are non-negative — the union layout Selkies computes re-anchors at
/// the origin — so far negative coordinates can never collide with a real output.
pub const PARKED_POS: (i32, i32) = (-(1 << 20), -(1 << 20));

/// The logical size a parked screen is held at. A nested session lays its desktop out across
/// every screen it has, including one waiting here: at the size of a real screen it would
/// double the session's coordinate space, sending anything a client centers on the desktop
/// (X11 applications place themselves) onto the screen nobody is watching. Small enough not
/// to move that center, large enough to lay out on; `place_window_on_output` configures the
/// real size the moment the screen is given an output.
pub const PARKED_LOGICAL_SIZE: (i32, i32) = (320, 240);

/// Whether a window is an X11 override-redirect one, which places and stacks itself.
pub fn is_override_redirect(window: &Window) -> bool {
    window
        .x11_surface()
        .is_some_and(|s| s.is_override_redirect())
}

/// The window's meta, inserted at `new_toplevel`; windows created before that (none in
/// practice) read as id 0 / primary output.
pub fn window_meta(window: &Window) -> Option<&WindowMeta> {
    window.user_data().get::<WindowMeta>()
}

/// The display id of the output this window is placed on (primary when untagged).
pub fn window_output_id(window: &Window) -> u32 {
    window_meta(window)
        .map(|m| m.output.load(Ordering::Relaxed))
        .unwrap_or(0)
}

/// A screenshot waiting for its output to render; pixels are owned by the receiver.
pub(crate) struct ScreenshotRequest {
    pub display_id: u32,
    pub resp: std::sync::mpsc::Sender<Result<crate::computer_use::ScreenshotFrame, String>>,
    pub canceled: Arc<AtomicBool>,
    pub deadline: Instant,
}

impl ScreenshotRequest {
    fn inactive_reason(&self, now: Instant) -> Option<&'static str> {
        if self.canceled.load(Ordering::Acquire) {
            Some("Screenshot canceled")
        } else if now >= self.deadline {
            Some("Screenshot timed out")
        } else {
            None
        }
    }
}

/// Bounded admission on the compositor: one pending readback per output.
#[derive(Default)]
pub(crate) struct ScreenshotQueue {
    requests: Vec<ScreenshotRequest>,
}

impl ScreenshotQueue {
    pub fn enqueue(&mut self, request: ScreenshotRequest, now: Instant) {
        self.prune(now);
        let error = request.inactive_reason(now).or_else(|| {
            if self.requests.len() >= crate::computer_use::MAX_SCREENSHOT_REQUESTS
                || self.contains(request.display_id)
            {
                Some("Screenshot busy: a readback is already pending or the queue is full")
            } else {
                None
            }
        });
        if let Some(error) = error {
            let _ = request.resp.send(Err(error.to_string()));
        } else {
            self.requests.push(request);
        }
    }

    pub fn prune(&mut self, now: Instant) {
        self.requests.retain(|request| {
            if let Some(error) = request.inactive_reason(now) {
                let _ = request.resp.send(Err(error.to_string()));
                false
            } else {
                true
            }
        });
    }

    pub fn contains(&self, display_id: u32) -> bool {
        self.requests.iter().any(|r| r.display_id == display_id)
    }

    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    pub fn take(&mut self, display_id: u32, now: Instant) -> Option<ScreenshotRequest> {
        self.prune(now);
        let index = self
            .requests
            .iter()
            .position(|r| r.display_id == display_id)?;
        Some(self.requests.remove(index))
    }

    pub fn fail_display(&mut self, display_id: u32, reason: &str) {
        if let Some(index) = self
            .requests
            .iter()
            .position(|r| r.display_id == display_id)
        {
            let request = self.requests.remove(index);
            let _ = request.resp.send(Err(reason.to_string()));
        }
    }

    pub fn fail_all(&mut self, reason: &str) {
        for request in self.requests.drain(..) {
            let _ = request.resp.send(Err(reason.to_string()));
        }
    }
}

#[cfg(test)]
mod screenshot_queue_tests {
    use super::{ScreenshotQueue, ScreenshotRequest};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::{Duration, Instant};

    fn request(
        display_id: u32,
        deadline: Instant,
    ) -> (
        ScreenshotRequest,
        mpsc::Receiver<Result<crate::computer_use::ScreenshotFrame, String>>,
    ) {
        let (resp, rx) = mpsc::channel();
        (
            ScreenshotRequest {
                display_id,
                resp,
                canceled: Arc::new(AtomicBool::new(false)),
                deadline,
            },
            rx,
        )
    }

    #[test]
    fn screenshot_duplicate_does_not_replace_the_waiter() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let (first, first_rx) = request(7, now + Duration::from_secs(1));
        let (second, second_rx) = request(7, now + Duration::from_secs(1));
        queue.enqueue(first, now);
        queue.enqueue(second, now);
        assert!(
            second_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap()
                .contains("busy")
        );
        assert!(matches!(
            first_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(
            queue
                .take(7, now)
                .unwrap()
                .resp
                .send(Err("first reply".to_string()))
                .is_ok()
        );
        assert_eq!(
            first_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "first reply"
        );
    }

    #[test]
    fn screenshot_outputs_have_independent_bounded_slots() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let mut receivers = Vec::new();
        for display in 0..crate::computer_use::MAX_SCREENSHOT_REQUESTS as u32 {
            let (request, rx) = request(display, now + Duration::from_secs(1));
            queue.enqueue(request, now);
            receivers.push(rx);
        }
        let (overflow, rx) = request(99, now + Duration::from_secs(1));
        queue.enqueue(overflow, now);
        assert!(
            rx.recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap()
                .contains("busy")
        );
        assert_eq!(queue.take(2, now).unwrap().display_id, 2);
        assert!(queue.contains(0));
        assert!(queue.contains(1));
        assert!(queue.contains(3));
        let (replacement, _) = request(99, now + Duration::from_secs(1));
        queue.enqueue(replacement, now);
        assert!(queue.contains(99));
    }

    #[test]
    fn screenshot_canceled_and_expired_requests_release_slots() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let (canceled, canceled_rx) = request(0, now + Duration::from_secs(2));
        let flag = canceled.canceled.clone();
        let (expired, expired_rx) = request(1, now + Duration::from_secs(1));
        queue.enqueue(canceled, now);
        queue.enqueue(expired, now);
        flag.store(true, Ordering::Release);
        queue.prune(now + Duration::from_secs(1));
        assert!(queue.is_empty());
        assert_eq!(
            canceled_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "Screenshot canceled"
        );
        assert_eq!(
            expired_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "Screenshot timed out"
        );
        let (fresh, _) = request(0, now + Duration::from_secs(3));
        queue.enqueue(fresh, now + Duration::from_secs(1));
        assert!(queue.contains(0));
    }

    #[test]
    fn screenshot_inactive_requests_never_enter_the_queue() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let (expired, rx) = request(0, now);
        queue.enqueue(expired, now);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "Screenshot timed out"
        );
        let (canceled, rx) = request(0, now + Duration::from_secs(1));
        canceled.canceled.store(true, Ordering::Release);
        queue.enqueue(canceled, now);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "Screenshot canceled"
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn screenshot_timeout_is_checked_again_before_handoff() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let (pending, rx) = request(4, now + Duration::from_secs(1));
        queue.enqueue(pending, now);
        assert!(queue.take(4, now + Duration::from_secs(1)).is_none());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "Screenshot timed out"
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn screenshot_output_removal_does_not_cancel_other_outputs() {
        let now = Instant::now();
        let mut queue = ScreenshotQueue::default();
        let (removed, removed_rx) = request(2, now + Duration::from_secs(1));
        let (other, other_rx) = request(3, now + Duration::from_secs(1));
        queue.enqueue(removed, now);
        queue.enqueue(other, now);
        queue.fail_display(2, "removed");
        assert_eq!(
            removed_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "removed"
        );
        assert!(queue.contains(3));
        assert!(matches!(
            other_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let (reused, _) = request(2, now + Duration::from_secs(1));
        queue.enqueue(reused, now);
        assert!(queue.contains(2));
        queue.fail_all("disconnected");
        assert!(queue.is_empty());
        assert_eq!(
            other_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .err()
                .unwrap(),
            "disconnected"
        );
    }
}

/// Where the seat's pointer is, as `PointerShare::read` returns it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerAt {
    /// Physical union-layout coordinates, the space absolute motion is injected in.
    pub x: f64,
    pub y: f64,
    /// The fractional scale of the output the pointer is on: a relative move, applied in
    /// logical pixels, travels this many physical pixels per pixel.
    pub scale: f64,
    /// The last numbered motion command the compositor has applied (`WaylandBackend`).
    pub motion: u64,
}

/// The seat's pointer for Python to read without a round trip to the compositor thread:
/// written once per event-loop pass from wherever it moved (an injected move, a client's
/// warp, an output going away) under a sequence count, so a read never pairs one pass's
/// position with another's motion number and the compositor never waits on a reader.
#[derive(Default)]
pub struct PointerShare {
    /// Odd while a pass writes, zero before the first.
    version: AtomicU64,
    /// x and y as two `f32`s, x in the low half.
    position: AtomicU64,
    scale: AtomicU64,
    motion: AtomicU64,
}

impl PointerShare {
    /// Called from the compositor thread alone.
    pub fn publish(&self, at: PointerAt) {
        let position =
            u64::from((at.x as f32).to_bits()) | u64::from((at.y as f32).to_bits()) << 32;
        let scale = at.scale.to_bits();
        let version = self.version.load(Ordering::Relaxed);
        if version != 0
            && self.position.load(Ordering::Relaxed) == position
            && self.scale.load(Ordering::Relaxed) == scale
            && self.motion.load(Ordering::Relaxed) == at.motion
        {
            return;
        }
        self.version.store(version + 1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.position.store(position, Ordering::Relaxed);
        self.scale.store(scale, Ordering::Relaxed);
        self.motion.store(at.motion, Ordering::Relaxed);
        self.version.store(version + 2, Ordering::Release);
    }

    pub fn read(&self) -> Option<PointerAt> {
        loop {
            let version = self.version.load(Ordering::Acquire);
            if version == 0 {
                return None;
            }
            if version & 1 == 0 {
                let position = self.position.load(Ordering::Relaxed);
                let scale = self.scale.load(Ordering::Relaxed);
                let motion = self.motion.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if self.version.load(Ordering::Relaxed) == version {
                    return Some(PointerAt {
                        x: f64::from(f32::from_bits(position as u32)),
                        y: f64::from(f32::from_bits((position >> 32) as u32)),
                        scale: f64::from_bits(scale),
                        motion,
                    });
                }
            }
            std::hint::spin_loop();
        }
    }
}

/// Central context threaded through every Smithay handler; owns the Wayland globals, the
/// GBM/EGL (or pixman) renderer state, and the capture/encode pipeline state.
///
/// A single `AppState` lives for the whole compositor thread and is mutated in place by the
/// calloop event sources (client dispatch, input injection, the capture timer). The frame
/// pipeline is instantiated PER DISPLAY: each `OutputNode` in `output_nodes` owns its output,
/// damage tracker, and render targets, and its optional `WlCapture` owns that display's
/// encoder set and delivery. The non-obvious `WlCapture`/`OutputNode` fields encode the
/// pipeline's threading and buffer strategy:
///
/// 1. **Render / encode targets** (per display):
///    - **`video_encoder`**: the zero-copy GPU session only (GLES render + same-GPU dmabuf
///      encode). Its EGL/dmabuf handles are calloop-affine, so this encoder runs inline on the
///      calloop thread; it is `None` whenever a readback path is active.
///    - **`encode_pool` / `encode_join`**: the readback capture||encode split. The calloop renders
///      and reads back into a pooled host buffer and publishes it, while a separate encode thread
///      owns the CPU / cross-GPU / pixman-HW encoders. `encode_join` returns that thread's hardware
///      session on shutdown so a restart can reconfigure it in place rather than rebuild it. Both
///      are `None` while a zero-copy GPU session runs.
///    - **`frame_buffer`**: scratch render target used only by the pixman memory-throttle path; the
///      normal readback path renders and reads back into the pooled buffers instead.
///    - **`pool_last_render` / `render_seq`**: buffer-age bookkeeping for the pixman path, which
///      renders directly into the pooled buffers (an age is "renders since this slot was last the
///      target"). The GLES path renders into one fixed offscreen buffer and never consults these.
///    - **`pool_content_gen` / `content_gen`**: staleness bookkeeping for the GLES readback path,
///      which skips the GPU readback on no-damage ticks. `content_gen` advances whenever a render
///      reports damage; a pooled buffer whose stamp lags it holds pre-damage pixels and must be
///      read back once before publishing, so the encoder's paint-over / burst / recovery sends
///      never ship stale content.
///
/// 2. **Delivery** (`deliver_tx` / `deliver_join`): encoded frames go to a dedicated delivery
///    thread over a capacity-1 rendezvous channel, mirroring the X11 single-slot FramePool
///    (non-dropping, ordered, at most one frame of blocking backpressure), so a slow GIL-holding
///    Python callback can never stall input/control dispatch on the calloop thread.
///
/// 3. **Keyframes** (`pending_force_idr`): set by an IDR request (client reconnect / decoder reset)
///    and consumed once on the next captured frame to force an immediate keyframe.
///
/// 4. **Clipboard** (`pending_clipboard_read`): stages the mimes chosen in `new_selection`, or a
///    cleared selection; the loop drains them only after the dispatch that stores the new client
///    source, so the read targets the new selection rather than the previous one.
///
/// 5. **GPU selection** (`auto_gpu_selected`): records that automatic (not explicit) selection
///    picked `render_node_path`, so `StartCapture` aims the encoder at that same node unless a
///    device was chosen explicitly.
pub struct AppState {
    pub compositor_state: CompositorState,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub viewporter_state: ViewporterState,
    pub presentation_state: PresentationState,
    pub shm_state: ShmState,
    pub single_pixel_buffer: SinglePixelBufferState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: Option<DmabufGlobal>,
    pub ext_data_control_state: ExtDataControlState,
    pub cursor_shape_state: CursorShapeManagerState,
    pub tablet_manager_state: smithay::wayland::tablet_manager::TabletManagerState,
    /// The tablet browsers' pens reach the seat by, made on the first pen's sample.
    pub tablet: Option<smithay::input::tablet::Tablet>,
    /// Each pen's tools and state, by its id.
    pub pens: std::collections::HashMap<u64, PenState>,
    pub image_capture_source_state: ImageCaptureSourceState,
    pub output_capture_source_state: OutputCaptureSourceState,
    pub image_copy_capture_state: ImageCopyCaptureState,
    pub copy_sessions: Vec<OutputCopySession>,
    pub output_state: OutputManagerState,
    pub seat_state: SeatState<AppState>,
    pub shell_state: XdgShellState,
    pub layer_shell_state: WlrLayerShellState,
    pub space: Space<Window>,
    pub data_device_state: DataDeviceState,
    pub data_control_state: DataControlState,
    pub dh: DisplayHandle,
    pub seat: Seat<AppState>,
    /// Every live output with its per-display render/capture state; index 0 is the
    /// primary (display id 0), which is never destroyed.
    pub output_nodes: Vec<OutputNode>,
    pub pending_windows: Vec<Window>,

    pub foreign_toplevel_list: ForeignToplevelListState,
    /// The shortcuts-inhibit protocol: a client whose window has the keyboard may ask that the
    /// window policy's binds stand aside while it reads a chord (the desktop shell's shortcut
    /// editor); the policy's key filter honors an active inhibitor on the focused window.
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    pub xdg_decoration_state: XdgDecorationState,
    pub xdg_activation_state: XdgActivationState,
    pub primary_selection_state: PrimarySelectionState,
    pub popups: PopupManager,

    /// Screenshot readback buffers, ahead of the renderer: dropped first, they forget their
    /// mappings while its GL context still holds them.
    pub(crate) screenshot_readbacks: crate::wayland::thread::ScreenshotReadbacks,
    /// Those a zero-copy session's still screen is read back into.
    pub(crate) still_readbacks: crate::wayland::thread::ScreenshotReadbacks,
    pub gles_renderer: Option<GlesRenderer>,
    pub pixman_renderer: Option<PixmanRenderer>,

    pub gbm_device: Option<RawGbmDevice<File>>,

    /// Mirror of the PRIMARY display's capture settings (geometry fallbacks, computer-use
    /// info); per-display settings live on each capture.
    pub settings: CaptureSettings,
    /// A cursor sink is registered on the `wl-cursor` worker (which owns it); tracked here
    /// so sprite resolution is skipped while nobody listens.
    pub cursor_callback_set: bool,
    /// Cursor delivery jobs to the `wl-cursor` worker (PNG encode + sink call off-thread).
    pub cursor_tx: CursorSender,
    pub clipboard_callback: Option<Arc<dyn crate::sink::ClipboardSink>>,
    /// The mimes of the current client selection staged for one read, delivered together; an
    /// empty list stages the report of a selection a client cleared.
    pub pending_clipboard_read: Option<Vec<String>>,
    /// Bumped by every staged delivery. A reader thread hands its entries over only while its
    /// delivery is still the newest, so a slow source cannot land after a later copy or clear.
    pub clipboard_generation: Arc<AtomicU64>,
    /// The mimes chosen from the current CLIENT-owned clipboard selection, recorded even while
    /// no callback is registered so `SetClipboardCallback` can re-stage a read of a copy made
    /// in the gap; empty when the selection is cleared or compositor-owned.
    pub current_selection_mimes: Vec<String>,

    pub last_log_time: Instant,
    pub start_time: Instant,
    pub clock: Clock<Monotonic>,

    pub use_gpu: bool,
    /// The GL renderer refused to bind a zero-copy capture's render targets, so every capture
    /// starts on the readback path (`crate::wayland::thread::demote_zero_copy_to_readback`).
    pub zero_copy_targets_refused: bool,

    pub cursor_helper: Cursor,

    /// Seat keymap owner: base layout plus batched overlay binds. Every seat keymap swap
    /// flows through this policy, so keymap identity has exactly one writer.
    pub keymap_policy: KeymapPolicy,
    /// Host-capture session when pixelflux captures an EXTERNAL compositor:
    /// frames arrive by screencopy and input routes to its virtual devices.
    pub host: Option<crate::wayland::host::HostSession>,
    /// Per display, the layout request the host has not answered yet. A capture start
    /// submits its mode and carries on at that size; the render tick waits for the host to
    /// answer, then re-sizes the capture to the mode the host announces. Emptied with the
    /// host session.
    pub host_layout_pending: std::collections::HashMap<u32, PendingHostLayout>,
    /// Per display, the epoch of a request settled on the output's own mode because the portal
    /// stream feeding it had not negotiated a size by `LAYOUT_DEADLINE`; once the stream has
    /// one, the request is settled again against it. Emptied with the host session.
    pub host_size_late: std::collections::HashMap<u32, u64>,
    /// Wakes the calloop when a host capture thread has queued a frame, so its display
    /// renders that frame at once (at frame pace, see `FramePace`) rather than on the next
    /// timer tick.
    pub host_frame_tx: smithay::reexports::calloop::channel::Sender<usize>,
    /// Per display, how many mode requests in a row the host has answered with a different
    /// mode; cleared when it applies one. Past a few, the log names the remedy.
    pub host_mode_refusals: std::collections::HashMap<u32, u32>,

    pub current_cursor_icon: Option<CursorImageStatus>,
    /// A surface-backed cursor set during the dispatch in progress and not delivered yet:
    /// clients commit the sprite's buffer after `set_cursor` in the same batch, so delivery
    /// waits for that commit, or for the end of the dispatch when none comes, rather than
    /// shipping the surface's previous sprite under the new hotspot.
    pub cursor_surface_pending: bool,
    pub cursor_buffer: Option<WlBuffer>,
    /// The icon a client's drag carries, drawn at the pointer into every frame while the drag
    /// lasts (the cursor itself is the browser's to draw, a drag's icon is not), with the offset
    /// from the pointer its commits moved it to.
    pub dnd_icon: Option<(WlSurface, Point<i32, Logical>)>,
    pub render_cursor_on_framebuffer: bool,
    pub pointer_warp_state: PointerWarpManager,
    pub relative_pointer_state: RelativePointerManagerState,
    pub pointer_constraints_state: PointerConstraintsState,
    pub render_node_path: String,
    pub auto_gpu_selected: bool,
    /// Screenshot readbacks waiting for their output's next render.
    pub(crate) pending_screenshots: ScreenshotQueue,
    /// The command channel, drained in place (wakeups arrive on a separate ping channel) so
    /// the render tick can apply every queued command BEFORE starting a long render/encode —
    /// queued input is never starved behind the tick it arrived during.
    pub command_rx: Option<smithay::reexports::calloop::channel::Channel<crate::ThreadCommand>>,
    /// When the last input command landed: the no-capture tick speeds up right
    /// after input so apps pacing on frame callbacks respond promptly (they
    /// are the ones noticing the idle rate while nobody encodes).
    pub last_input_at: Option<Instant>,
    /// When the last pointer move landed, and the smoothed spacing between moves: what
    /// tells a client pacing its moves at the frame cadence from a faster or slower one
    /// (`FramePace::input_paced`). A gap longer than a few periods is a pause rather than a
    /// spacing and is clamped before it enters the average.
    pub pointer_motion_at: Option<Instant>,
    pub input_interval: Option<Duration>,
    /// Where the pointer is, published each event-loop pass for the backend's `pointer_location`.
    pub pointer_share: Arc<PointerShare>,
    /// The captured host's clipboard as the backend's `clipboard_*_app` callers reach it, filled
    /// while [`Self::host`] is connected.
    pub(crate) host_clipboard: Arc<crate::wayland::mutterclip::HostSlot>,
    /// The highest motion number among the motion commands applied (`PointerAt::motion`).
    pub motion_applied: u64,
    /// Whether the frame timer is armed at the long idle interval: input
    /// arriving then must not wait that deadline out, so the wake handler
    /// sends the idle frame callbacks itself (frame-paced via
    /// `last_idle_service_at`) instead of waiting for the timer.
    pub frame_idle_long: bool,
    /// When idle frame callbacks were last serviced, bounding the wake
    /// handler's servicing to frame pace under an input storm.
    pub last_idle_service_at: Option<Instant>,
    /// A capture started in this dispatch, possibly inside the frame timer's own callback: the
    /// event loop then fires the timer at once rather than at its pending (often idle) deadline,
    /// for the capture's first frame and its clients' frame callbacks.
    pub capture_started: bool,
    /// Deliver threads of stopped captures, joined without blocking the event
    /// loop: the timer tick reaps the finished ones, and the shutdown Barrier
    /// drains the rest so nothing that can attach to Python outlives it.
    pub deliver_reaper: Vec<std::thread::JoinHandle<()>>,
    /// Encode threads whose teardown-time harvest expired (wedged behind a
    /// consumer inside Python); reaped like the deliver threads, with the
    /// unclaimed encoder dropped here on the event loop — its usual home.
    pub encode_reaper: Vec<std::thread::JoinHandle<Option<crate::FrameEncoder>>>,
    /// Zero-copy encoders of stopped captures whose encode threads were still at a frame,
    /// dropped here on the event loop once they are done with it.
    pub zero_copy_reaper: Vec<ZeroCopyEncoder>,
    /// The installed window policy and what the compositor keeps for it; `None` leaves every
    /// window fullscreen on its output (`crate::wayland::wm`).
    pub wm: Option<crate::wayland::wm::WmState>,
    /// The window list taskbars read (`zwlr_foreign_toplevel_manager_v1`).
    pub foreign_toplevel: crate::wayland::foreign_toplevel::ForeignToplevelState,
    /// The virtual desktops pagers read and switch (`ext_workspace_manager_v1`).
    pub workspace: crate::wayland::workspace::WorkspaceState,
    /// The text inputs that report the focused field's caret (`zwp_text_input_v3`).
    pub text_input: crate::wayland::text_input::TextInputState,
    /// Xwayland and its window manager, started under a window policy.
    pub xwm: crate::wayland::xwm::XwmState,
    /// The compositor's event loop, for sources started after it is up (Xwayland).
    pub loop_handle: smithay::reexports::calloop::LoopHandle<'static, AppState>,
    /// The window holding the keyboard, as the seat last reported it: read where the seat's
    /// own lock is held (`focus_changed` runs under it), where asking the keyboard would wait
    /// on itself.
    pub keyboard_focus: Option<u32>,
}

/// Pointer-constraints protocol. A lock is activated for the surface the pointer already holds,
/// and `activate_constraint_under` picks up one asked for ahead of the pointer when the motion
/// that enters it arrives: SDL asks as relative mode goes on, which is before it has the pointer.
/// Under the window policy a confinement holds the pointer in its region (`confined`), the way
/// Xwayland asks for an X11 grab confined to a window; cursor-position hints are still accepted
/// as no-ops, since the client's pointer is absolute and sets the position on its next move.
impl PointerConstraintsHandler for AppState {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        let Some(focus) = pointer.current_focus() else {
            return;
        };
        if focus.wl_surface().as_deref() != Some(surface) {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(constraint) = constraint {
                constraint.activate();
            }
        });
    }
}

/// Foreign-toplevel-list protocol: exposes the managed state so Smithay can advertise each
/// toplevel (title / app-id) to listing clients such as taskbars.
impl ForeignToplevelListHandler for AppState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.foreign_toplevel_list
    }
}

/// xdg-activation protocol: hands out activation tokens and, on redemption, raises the
/// target window.
///
/// `token_created` accepts every token. `request_activation` honors a token only while it is fresh
/// (issued less than 10 seconds ago) so a stale or replayed token cannot steal focus, then raises
/// the window whose surface matches to the top of the space.
impl KeyboardShortcutsInhibitHandler for AppState {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.keyboard_shortcuts_inhibit_state
    }

    /// An inhibitor is granted only to the window that holds the keyboard, so a client cannot
    /// take the session's shortcuts away from behind another window.
    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        let focused = crate::wayland::wm::focused_surface(self);
        if focused.as_ref() == Some(inhibitor.wl_surface()) {
            inhibitor.activate();
        }
    }
}

impl XdgActivationHandler for AppState {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _token: XdgActivationToken, _data: XdgActivationTokenData) -> bool {
        true
    }

    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() < 10 {
            let window = self
                .space
                .elements()
                .find(|w| w.wl_surface().as_deref() == Some(&surface))
                .cloned();
            if let Some(window) = window {
                let id = window_meta(&window).map(|m| m.id).unwrap_or(0);
                if !crate::wayland::wm::request(self, id, crate::wm::Request::Activate) {
                    self.space.raise_element(&window, true);
                }
            }
        }
    }
}

/// Carry the X11-style primary selection so middle-click paste works between clients.
/// Exposing the managed state lets Smithay record which client currently owns the primary selection;
/// `focus_changed` then keeps that ownership tracking keyboard focus, so a middle-click pastes from
/// whichever client the user is actually working in.
impl PrimarySelectionHandler for AppState {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

/// Default every toplevel to server-side decorations so clients don't bake their own title
/// bars and borders into the captured image.
///
/// The frontend shows fullscreen application content with no window-manager chrome, so a client
/// left to draw client-side decorations would paint a stray title bar straight into the encoded
/// frame. Pinning the negotiation to `Mode::ServerSide` (in `new_decoration`, and again when a
/// client unsets its preference in `unset_mode`) hands decoration duty to the compositor — which
/// draws none — leaving clean, borderless output; `request_mode` still grants a mode a client
/// explicitly insists on. Each path acknowledges with a configure.
impl XdgDecorationHandler for AppState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        toplevel.send_configure();
        // A client that asks and states no preference leaves the choice to the policy; one
        // that never asks draws its own frame.
        if let Some(window) = self.window_of_toplevel(&toplevel) {
            crate::wayland::wm::set_decoration(self, &window, crate::wm::Decoration::Unspecified);
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: Mode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        toplevel.send_configure();
        if let Some(window) = self.window_of_toplevel(&toplevel) {
            let preference = match mode {
                Mode::ClientSide => crate::wm::Decoration::Client,
                _ => crate::wm::Decoration::Server,
            };
            crate::wayland::wm::set_decoration(self, &window, preference);
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(Mode::ServerSide);
        });
        toplevel.send_configure();
        if let Some(window) = self.window_of_toplevel(&toplevel) {
            crate::wayland::wm::set_decoration(self, &window, crate::wm::Decoration::Unspecified);
        }
    }
}

/// wlr-layer-shell protocol: places panels / overlays / backgrounds (layer surfaces).
///
/// `new_layer_surface` resolves the requested output (or the first output), configures the surface
/// to that output's full pixel size, and maps it into the output's layer map so the render loop
/// composites it in the correct z-order. `layer_destroyed` drops the surface from every layer map
/// and arranges them again, so the work areas give back what it reserved.
impl WlrLayerShellHandler for AppState {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
        _layer: WlrLayer,
        namespace: String,
    ) {
        let smithay_output = if let Some(wlo) = output.as_ref() {
            self.output_nodes
                .iter()
                .map(|n| &n.output)
                .find(|o| o.owns(wlo))
        } else {
            self.primary_output()
        };

        if let Some(output) = smithay_output {
            let mode = output.current_mode().unwrap();

            surface.with_pending_state(|state| {
                state.size =
                    Some((f64::from(mode.size.w) as i32, f64::from(mode.size.h) as i32).into());
            });
            surface.send_configure();

            let layer = DesktopLayerSurface::new(surface, namespace);
            let _ = layer_map_for_output(output).map_layer(&layer);
        }
    }

    /// Register a popup whose parent was just attached to a `wlr-layer-shell` surface,
    /// constraining its positioner to that output before sending the initial configure.
    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        self.register_new_popup(popup);
    }

    fn layer_destroyed(&mut self, _surface: WlrLayerSurface) {
        for node in &self.output_nodes {
            let mut map = layer_map_for_output(&node.output);
            map.cleanup();
            map.arrange();
        }
        crate::wayland::wm::outputs_changed(self);
        crate::wayland::wm::sync_layer_keyboard(self);
    }
}

/// The most subsurfaces one below another a client may nest, itself included: a tree is walked by
/// recursion on every commit and render, which a chain of thousands overflows the stack of.
/// Toolkits nest a handful.
const MAX_SUBSURFACE_DEPTH: usize = 100;

/// Whether the tree `surface` just joined under `parent` runs past [`MAX_SUBSURFACE_DEPTH`].
fn nests_too_deep(surface: &WlSurface, parent: &WlSurface) -> bool {
    use smithay::wayland::compositor::{get_children, get_parent};
    let mut depth = 2;
    let mut above = get_parent(parent);
    while let Some(next) = above {
        depth += 1;
        above = get_parent(&next);
    }
    let mut below = get_children(surface);
    while depth <= MAX_SUBSURFACE_DEPTH && !below.is_empty() {
        depth += 1;
        below = below.iter().flat_map(get_children).collect();
    }
    depth > MAX_SUBSURFACE_DEPTH
}

/// The most popups one below another a client may nest: every one of them is walked through for
/// each below it, on every commit and render, so a chain of a thousand holds the compositor up for
/// seconds. Menus nest some ten deep, each opened from the one before by its user.
const MAX_POPUP_DEPTH: usize = 100;

/// Whether `popup` stands further below its window than [`MAX_POPUP_DEPTH`].
fn popup_too_deep(popup: &PopupSurface) -> bool {
    let mut above = popup.get_parent_surface();
    for _ in 0..MAX_POPUP_DEPTH {
        let Some(parent) = above.filter(|s| get_role(s) == Some(XDG_POPUP_ROLE)) else {
            return false;
        };
        above = with_states(&parent, |states| {
            let data = states.data_map.get::<XdgPopupSurfaceData>()?;
            data.lock().unwrap().parent.clone()
        });
    }
    above.is_some()
}

/// Core `wl_compositor` protocol: per-surface commit handling plus the window
/// map/configure/focus state machine.
impl CompositorHandler for AppState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) {
        if nests_too_deep(surface, parent) {
            surface.post_error(
                smithay::reexports::wayland_server::protocol::wl_surface::Error::DefunctRoleObject,
                format!("subsurfaces nested past {MAX_SUBSURFACE_DEPTH}"),
            );
        }
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &data.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    /// Fold a client's `wl_surface.commit` into compositor state and — the reason the window
    /// logic lives in this handler — walk a brand-new toplevel through the xdg-shell handshake it
    /// must finish before it may be shown.
    ///
    /// A window cannot just appear on its first commit: xdg-shell requires the compositor to send an
    /// initial configure (telling the client the size and state to draw at) and the client to ack it
    /// and commit a buffer matching that size before the surface counts as mapped. Mapping earlier
    /// would flash an unconfigured, wrongly-sized window into the captured frame. So a pending
    /// toplevel is carried across two commits instead of one, while everything else here is
    /// per-commit housekeeping that must run whether or not a map is in flight. On each commit, in
    /// order:
    ///
    /// 1. **Buffer intake**: `on_commit_buffer_handler` ingests the newly attached buffer.
    /// 2. **Layer relayout**: if the surface is a mapped layer surface, re-arrange the output's
    ///    layer map so geometry tracks the new content.
    /// 3. **Cursor refresh**: if the surface backs the current cursor, re-send its image so a client
    ///    animating its own cursor surface is reflected downstream.
    /// 4. **Foreign-toplevel metadata**: push the current title / app-id to the foreign-toplevel
    ///    handle for taskbar-style clients.
    /// 5. **Window on-commit**: forward the commit to the matching mapped `Window`.
    /// 6. **Two-phase map of a pending toplevel**:
    ///    - **First commit — no initial configure sent yet**: this commit is the client announcing
    ///      it wants to be shown, so compute the logical size from the output mode/scale (falling
    ///      back to the settings resolution), send a fullscreen + activated configure, and re-queue
    ///      the window to wait for the client's acked commit — nothing is mapped yet.
    ///    - **Acked commit — the client has drawn to that configure**: map the element at the origin,
    ///      refresh its cached bounding box *before* reading geometry (so the drift check sees
    ///      current geometry and doesn't fire a redundant configure), enter the output, and, only if
    ///      the client's geometry still drifts more than a pixel from the expected fullscreen size,
    ///      send one corrective configure. Finally give the new window keyboard focus so input lands
    ///      on it at once.
    ///
    /// An ungrabbed pointer on a subsurface whose branch just lost its buffer (an overlay plane a
    /// nested compositor retires stays a live `wl_surface`) refocuses at once, onto what is under it.
    fn commit(&mut self, surface: &WlSurface) {
        // New content (a buffer or damage) on any surface but the cursor's, read before the
        // renderer state takes it: the captures render it as it lands (`serve_changes`) and the
        // change tracker records significant damage even when no stream is capturing.
        let commit_damage: Option<Vec<crate::screen_change::ChangeRect>> =
            with_states(surface, |states| {
                if states.role == Some("cursor_image") {
                    return None;
                }
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                if current.buffer.is_none() && current.damage.is_empty() {
                    return None;
                }
                let scale = current.buffer_scale.max(1);
                let mut rects = Vec::new();
                for dmg in &current.damage {
                    let (x, y, w, h, scale) = match *dmg {
                        smithay::wayland::compositor::Damage::Surface(r) => {
                            (r.loc.x, r.loc.y, r.size.w, r.size.h, 1)
                        }
                        smithay::wayland::compositor::Damage::Buffer(r) => {
                            (r.loc.x, r.loc.y, r.size.w, r.size.h, scale)
                        }
                    };
                    rects.extend(crate::screen_change::ChangeRect::from_damage(
                        x, y, w, h, scale,
                    ));
                }
                Some(rects)
            });
        // Under host capture the host's frames are what is captured, and they mark their own.
        if let Some(mut rects) = commit_damage
            && self.host.is_none()
        {
            let root = callback_root(&self.popups, surface);
            let root_origin = self
                .space
                .elements()
                .find(|w| w.wl_surface().as_deref() == Some(&root))
                .and_then(|w| {
                    self.space
                        .element_location(w)
                        .map(|loc| (loc, w.geometry().size))
                });
            let placed = root_origin.is_some();
            if let Some((loc, size)) = root_origin {
                if rects.is_empty() && size.w > 0 && size.h > 0 {
                    rects.push(crate::screen_change::ChangeRect {
                        x: loc.x,
                        y: loc.y,
                        width: size.w as u32,
                        height: size.h as u32,
                    });
                } else {
                    for rect in &mut rects {
                        rect.x = rect.x.saturating_add(loc.x);
                        rect.y = rect.y.saturating_add(loc.y);
                    }
                }
            }
            let shown: Vec<bool> = self
                .output_nodes
                .iter()
                .map(|node| shows_surface(&self.space, &node.output, &root))
                .collect();
            let bounds: Vec<Option<crate::screen_change::ChangeRect>> = self
                .output_nodes
                .iter()
                .map(|node| {
                    let g = self.space.output_geometry(&node.output)?;
                    Some(crate::screen_change::ChangeRect {
                        x: g.loc.x,
                        y: g.loc.y,
                        width: u32::try_from(g.size.w).ok()?,
                        height: u32::try_from(g.size.h).ok()?,
                    })
                })
                .collect();
            let on_root = root == *surface;
            let root = root.id();
            for ((node, shown), bounds) in self.output_nodes.iter_mut().zip(shown).zip(bounds) {
                if shown {
                    if rects.is_empty() {
                        crate::screen_change::global().note_change(node.id, None);
                    } else {
                        let on_display: Vec<_> = match bounds.filter(|_| placed) {
                            Some(b) => rects.iter().filter_map(|r| r.clipped(b)).collect(),
                            None => rects.clone(),
                        };
                        crate::screen_change::global().note_damage(node.id, &on_display);
                    }
                }
                if let Some(cap) = node.capture.as_mut() {
                    if shown {
                        cap.note_commit(&root, on_root);
                    } else {
                        cap.note_change();
                    }
                }
            }
        }
        smithay::backend::renderer::utils::on_commit_buffer_handler::<Self>(surface);
        let subsurface_unmapped = self.seat.get_pointer().is_some_and(|pointer| {
            !pointer.is_grabbed()
                && matches!(
                    pointer.current_focus(),
                    Some(FocusTarget::Subsurface(ref focused, _)) if unmapped_under(focused, surface)
                )
        });
        if subsurface_unmapped {
            self.refocus_pointer();
        }
        if let Some((icon, offset)) = self.dnd_icon.as_mut()
            && icon == surface
        {
            let delta = with_states(surface, |states| {
                states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_delta
                    .take()
            });
            *offset += delta.unwrap_or_default();
        }
        // Advance PopupManager's per-surface commit state for tracked popups and their roots.
        self.popups.commit(surface);

        for node in &self.output_nodes {
            let mut layer_map = layer_map_for_output(&node.output);
            let found = layer_map
                .layers()
                .any(|layer| layer.wl_surface() == surface);
            if found {
                layer_map.arrange();
                drop(layer_map);
                crate::wayland::wm::outputs_changed(self);
                crate::wayland::wm::sync_layer_keyboard(self);
                break;
            }
        }

        if let Some(CursorImageStatus::Surface(ref cursor_surface)) = self.current_cursor_icon
            && cursor_surface == surface
        {
            let status = CursorImageStatus::Surface(surface.clone());
            self.cursor_surface_pending = false;
            self.send_cursor_image(&status);
        }

        let mut foreign_update = None;
        if let Some(handle) = with_states(surface, |states| {
            let slot = states.data_map.get::<ListedToplevel>()?;
            slot.0.lock().unwrap().clone()
        }) && let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().as_deref() == Some(surface))
            && let Some(_toplevel) = window.toplevel()
        {
            let (title, app_id) = with_states(surface, |states| {
                let attributes = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                (attributes.title.clone(), attributes.app_id.clone())
            });

            handle.send_title(&title.unwrap_or_default());
            handle.send_app_id(&app_id.unwrap_or_default());
            handle.send_done();
            foreign_update = window_meta(window).map(|m| m.id);
        }
        if let Some(id) = foreign_update {
            crate::wayland::foreign_toplevel::update(self, id);
        }

        let mapped = self
            .space
            .elements()
            .find(|w| {
                w.toplevel()
                    .map(|tl| tl.wl_surface() == surface)
                    .unwrap_or(false)
            })
            .cloned();
        if let Some(window) = mapped {
            window.on_commit();
            // A null-buffer commit unmaps the toplevel (xdg-shell): purge it from the
            // space so it no longer lists or renders, and re-queue it so a client that
            // maps again goes back through the configure handshake.
            let has_buffer =
                smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
                    s.buffer().is_some()
                })
                .unwrap_or(false);
            if !has_buffer {
                let loc = self.space.element_location(&window);
                let size = window.geometry().size;
                let region = loc.and_then(|l| {
                    (size.w > 0 && size.h > 0).then_some(crate::screen_change::ChangeRect {
                        x: l.x,
                        y: l.y,
                        width: size.w as u32,
                        height: size.h as u32,
                    })
                });
                let output_id = window_output_id(&window);
                crate::screen_change::global().note_change(output_id, region);
                self.space.unmap_elem(&window);
                if let Some(id) = window_meta(&window).map(|m| m.id) {
                    crate::wayland::foreign_toplevel::remove(self, id);
                }
                crate::wayland::wm::window_unmapped(self, &window);
                self.pending_windows.push(window);
                self.refocus_keyboard();
                self.refocus_pointer();
                return;
            }
            let size = window.geometry().size;
            crate::wayland::wm::window_resized(
                self,
                &window,
                crate::wm::Size {
                    w: size.w,
                    h: size.h,
                },
            );
        }

        if let Some(idx) = self.pending_windows.iter().position(|w| {
            w.toplevel()
                .map(|tl| tl.wl_surface() == surface)
                .unwrap_or(false)
        }) {
            let window = self.pending_windows.remove(idx);
            let toplevel = window.toplevel().unwrap();

            // Whether this window still needs an output. Deliberately not xdg's
            // `initial_configure_sent`: the decoration handshake answers with a configure
            // before the client's first commit, which would skip the choice below for
            // every client that negotiates decorations.
            let needs_placement = window_meta(&window)
                .map(|meta| !meta.placed.swap(true, Ordering::Relaxed))
                .unwrap_or(false);

            if needs_placement && crate::wayland::wm::active(self) {
                // Under a window policy the policy configures the window; the output under
                // the pointer is where it opens unless the policy says otherwise.
                let target_id = self.pointer_display();
                if let Some(meta) = window_meta(&window) {
                    meta.output.store(target_id, Ordering::Relaxed);
                }
                self.pending_windows.push(window.clone());
                crate::wayland::wm::window_added(self, &window);
                if !toplevel.is_initial_configure_sent() {
                    toplevel.send_configure();
                }
            } else if needs_placement {
                // A new toplevel opens fullscreened on the output the pointer is on
                // (primary when indeterminate); the choice is pinned on the window's
                // meta so the acked commit maps to the same output.
                let mut target_id = self.pointer_display();
                // A second fullscreen surface from a client that already owns one on
                // the target output is screen-like (a nested compositor opens one
                // host toplevel per screen): give it an empty output when one exists,
                // and park it otherwise rather than let it cover the screen already
                // there. `create_output` hands it the output it is waiting for.
                let mut park = false;
                if self.would_cover_screen(&window, target_id) {
                    // Screens only: a view is a capture over someone else's
                    // screen, and no window is ever tagged to one, so a view
                    // always reads as empty and would swallow the screen-like
                    // toplevel that `create_output` later needs parked.
                    let empty = self
                        .output_nodes
                        .iter()
                        .filter(|n| n.owner.is_none())
                        .map(|n| n.id)
                        .find(|oid| {
                            !self
                                .space
                                .elements()
                                .chain(self.pending_windows.iter())
                                .any(|w| window_output_id(w) == *oid)
                        });
                    match empty {
                        Some(oid) => target_id = oid,
                        None => park = true,
                    }
                }
                if let Some(meta) = window_meta(&window) {
                    meta.output.store(target_id, Ordering::Relaxed);
                    meta.parked.store(park, Ordering::Relaxed);
                }
                let (logical_width, logical_height) = if park {
                    PARKED_LOGICAL_SIZE
                } else if let Some(size) = self.logical_size_of(target_id) {
                    size
                } else {
                    let scale = self.settings.scale.max(0.1);
                    (
                        (f64::from(self.settings.width) / scale).round() as i32,
                        (f64::from(self.settings.height) / scale).round() as i32,
                    )
                };

                toplevel.with_pending_state(|state| {
                    state.states.set(XdgState::Activated);
                    state.states.set(XdgState::Fullscreen);
                    state.size = Some((logical_width, logical_height).into());
                });
                toplevel.send_configure();

                self.pending_windows.push(window);
            } else if smithay::backend::renderer::utils::with_renderer_surface_state(surface, |s| {
                s.buffer().is_none()
            })
            .unwrap_or(true)
            {
                // Configured but still buffer-less (a decoration-triggered configure, an
                // ack-only commit, or a remap after a null-buffer unmap — xdg
                // initial_configure_sent stays true there): keep waiting; mapping now would
                // list and hit-test a phantom window. Answer with the forced-fullscreen
                // configure so the client draws its first buffer at the right geometry;
                // under a policy its configure stands.
                let tl = toplevel.clone();
                self.pending_windows.push(window);
                if !crate::wayland::wm::active(self) {
                    self.send_forced_fullscreen_configure(&tl);
                }
            } else if crate::wayland::wm::active(self) {
                let id = window_meta(&window).map(|m| m.id).unwrap_or(0);
                let rect = crate::wayland::wm::rect_of(self, id);
                let node_idx = self.node_idx_for_id(window_output_id(&window)).unwrap_or(0);
                let (target_output, pos) = {
                    let node = &self.output_nodes[node_idx];
                    (node.output.clone(), node.pos)
                };
                let at = rect.map(|r| (r.x, r.y)).unwrap_or(pos);
                self.space.map_element(window.clone(), at, false);
                window.on_commit();
                show_on_output(surface, &target_output);
                let size = window.geometry().size;
                crate::wayland::wm::window_mapped(
                    self,
                    &window,
                    crate::wm::Size {
                        w: size.w,
                        h: size.h,
                    },
                );
                crate::wayland::foreign_toplevel::add(self, &window);
                self.refocus_pointer();
            } else {
                let target_id = window_output_id(&window);
                let parked = window_meta(&window)
                    .map(|meta| meta.parked.load(Ordering::Relaxed))
                    .unwrap_or(false);
                let node_idx = self.node_idx_for_id(target_id).unwrap_or(0);
                let (target_output, pos) = {
                    let node = &self.output_nodes[node_idx];
                    (node.output.clone(), node.pos)
                };
                // A parked window enters no output and takes no focus: it is waiting for
                // an output of its own, and holds its size until one arrives.
                self.space.map_element(
                    window.clone(),
                    if parked { PARKED_POS } else { pos },
                    !parked,
                );
                window.on_commit();

                if !parked {
                    show_on_output(surface, &target_output);

                    if let Some(geo_out) = self.output_nodes[node_idx].logical_geometry() {
                        let (expected_w, expected_h) = (geo_out.size.w, geo_out.size.h);
                        let geo = window.geometry();
                        if (geo.size.w - expected_w).abs() > 1
                            || (geo.size.h - expected_h).abs() > 1
                        {
                            toplevel.with_pending_state(|state| {
                                state.states.set(XdgState::Activated);
                                state.states.set(XdgState::Fullscreen);
                                state.size = Some((expected_w, expected_h).into());
                            });
                            toplevel.send_configure();
                        }
                    }

                    let serial = next_serial();
                    let target = FocusTarget::Window(window.clone());
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        keyboard.set_focus(self, Some(target), serial);
                    }
                    crate::wayland::foreign_toplevel::add(self, &window);
                    self.refocus_pointer();
                } else {
                    // A client that drew before answering the parked size (a nested
                    // compositor's spare screen starts at its backend's own default)
                    // is told again now that it has mapped, so the session lays out
                    // on a screen the size of the one it is waiting for.
                    let geo = window.geometry();
                    if (geo.size.w - PARKED_LOGICAL_SIZE.0).abs() > 1
                        || (geo.size.h - PARKED_LOGICAL_SIZE.1).abs() > 1
                    {
                        let tl = toplevel.clone();
                        self.send_forced_fullscreen_configure(&tl);
                    }
                }
            }
        }
    }
}

impl AppState {
    /// The window (shown, pending, or hidden by the policy) a toplevel belongs to.
    pub(crate) fn window_of_toplevel(&self, toplevel: &ToplevelSurface) -> Option<Window> {
        self.space
            .elements()
            .chain(self.pending_windows.iter())
            .chain(self.wm.iter().flat_map(|wm| wm.hidden.values()))
            .find(|w| w.toplevel().is_some_and(|t| t == toplevel))
            .cloned()
    }

    /// The policy's id of a toplevel's window.
    pub(crate) fn id_of_toplevel(&self, toplevel: &ToplevelSurface) -> Option<u32> {
        self.window_of_toplevel(toplevel)
            .and_then(|w| window_meta(&w).map(|m| m.id))
    }

    /// The primary (display id 0) output.
    pub(crate) fn primary_output(&self) -> Option<&Output> {
        self.output_nodes.first().map(|n| &n.output)
    }

    pub(crate) fn node_idx_for_id(&self, id: u32) -> Option<usize> {
        self.output_nodes.iter().position(|n| n.id == id)
    }

    /// The ids of the views onto `id`'s output.
    pub(crate) fn view_ids_of(&self, id: u32) -> Vec<u32> {
        self.output_nodes
            .iter()
            .filter(|n| n.owner == Some(id))
            .map(|n| n.id)
            .collect()
    }

    /// The node whose output `id` draws from: itself, or the node it views.
    pub(crate) fn screen_id_of(&self, id: u32) -> u32 {
        self.node_idx_for_id(id)
            .and_then(|i| self.output_nodes[i].owner)
            .unwrap_or(id)
    }

    /// Index of the node whose LOGICAL rect contains `p`.
    pub(crate) fn node_idx_under(&self, p: Point<f64, Logical>) -> Option<usize> {
        self.output_nodes.iter().position(|n| {
            n.logical_geometry()
                .map(|g| g.to_f64().contains(p))
                .unwrap_or(false)
        })
    }

    /// Map absolute PHYSICAL union-layout coordinates to a logical layout point: each
    /// output occupies the physical rectangle at its layout offset sized by its mode; the
    /// point is clamped into the nearest output when it falls outside all of them, so the
    /// pointer can never leave the layout.
    pub(crate) fn layout_physical_to_logical(&self, x: f64, y: f64) -> Point<f64, Logical> {
        let mut best: Option<(f64, Point<f64, Logical>)> = None;
        for node in self.output_nodes.iter().filter(|n| n.owner.is_none()) {
            let Some(mode) = node.output.current_mode() else {
                continue;
            };
            let scale = node.output.current_scale().fractional_scale();
            let (px, py) = (f64::from(node.pos.0), f64::from(node.pos.1));
            let cx = x.max(px).min(px + f64::from(mode.size.w) - 1.0);
            let cy = y.max(py).min(py + f64::from(mode.size.h) - 1.0);
            let d2 = (x - cx).powi(2) + (y - cy).powi(2);
            let logical = Point::from((
                f64::from(node.pos.0) + (cx - px) / scale,
                f64::from(node.pos.1) + (cy - py) / scale,
            ));
            if best.as_ref().map(|(bd, _)| d2 < *bd).unwrap_or(true) {
                best = Some((d2, logical));
            }
        }
        best.map(|(_, p)| p).unwrap_or_else(|| (0.0, 0.0).into())
    }

    /// Whether an active lock holds the pointer where it is, so a motion must carry the delta
    /// alone. Only the surface the pointer has entered can hold it, and only inside the region
    /// the lock names.
    pub(crate) fn pointer_locked(
        &self,
        pointer: &PointerHandle<Self>,
        under: &Option<(FocusTarget, Point<f64, Logical>)>,
        location: Point<f64, Logical>,
    ) -> bool {
        let Some((target, origin)) = under.as_ref() else {
            return false;
        };
        if pointer.current_focus().as_ref() != Some(target) {
            return false;
        }
        let Some(surface) = target.wl_surface() else {
            return false;
        };
        with_pointer_constraint(&surface, pointer, |constraint| match constraint {
            Some(constraint) if constraint.is_active() => {
                let local = (location - *origin).to_i32_round();
                constraint
                    .region()
                    .is_none_or(|region| region.contains(local))
                    && matches!(&*constraint, PointerConstraint::Locked(_))
            }
            _ => false,
        })
    }

    /// `p` held inside the region an active confinement of the pointer's focus names, or the
    /// whole surface where it names none; `p` itself where no confinement holds the pointer. The
    /// region is taken as its bounding box of added rectangles, which is every region Xwayland
    /// asks for.
    pub(crate) fn confined(
        &self,
        pointer: &PointerHandle<Self>,
        p: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let Some(focus) = pointer.current_focus() else {
            return p;
        };
        let Some((target, origin)) = self
            .pointer_target_under(pointer.current_location())
            .filter(|(target, _)| *target == focus)
        else {
            return p;
        };
        let Some(surface) = target.wl_surface() else {
            return p;
        };
        // The surface is measured once the constraint's lock is released: its state sits
        // behind that same lock.
        let region = with_pointer_constraint(&surface, pointer, |constraint| match constraint {
            Some(constraint)
                if constraint.is_active()
                    && matches!(&*constraint, PointerConstraint::Confined(_)) =>
            {
                Some(constraint.region().map(|region| {
                    region
                        .rects
                        .iter()
                        .filter(|(kind, _)| {
                            matches!(kind, smithay::wayland::compositor::RectangleKind::Add)
                        })
                        .map(|(_, rect)| *rect)
                        .reduce(|a, b| a.merge(b))
                        .unwrap_or_default()
                }))
            }
            _ => None,
        });
        let bounds = region.map(|region| {
            region.unwrap_or_else(|| {
                smithay::desktop::utils::bbox_from_surface_tree(&surface, (0, 0))
            })
        });
        let Some(bounds) = bounds.filter(|b| b.size.w > 0 && b.size.h > 0) else {
            return p;
        };
        let left = origin.x + f64::from(bounds.loc.x);
        let top = origin.y + f64::from(bounds.loc.y);
        Point::from((
            p.x.clamp(left, left + f64::from(bounds.size.w - 1)),
            p.y.clamp(top, top + f64::from(bounds.size.h - 1)),
        ))
    }

    /// What the pointer targets at a logical layout point: an overlay layer surface, an X11
    /// override-redirect window on top under the point, a top layer surface, then a window, then
    /// a bottom or background layer surface, each through its popup where one lies under the
    /// point, since a popup takes pointer events on its own surface. That is the order they are
    /// drawn in: off a fullscreen output an override-redirect window anywhere in the stacking
    /// lies over the top layer, and on an output a window shows fullscreen on
    /// ([`crate::wayland::wm::fullscreen_on_top`]) the top layer comes after the windows and an
    /// override-redirect window counts only where it is stacked topmost. Layer geometry is
    /// output-local, so layers are hit-tested with the point local to the output under it. Whatever is found is then resolved to the subsurface of its tree that
    /// takes input at the point ([`FocusTarget::under_point`]): a subsurface takes pointer events
    /// on its own surface too, and handed to the surface below it, a click on a browser's bubble
    /// lands on the page under the bubble. A nested KWin is the exception
    /// ([`Self::is_nested_kwin`]).
    ///
    /// While an X11 popup menu is open, the pointer is that menu's wherever it is, outside the
    /// menu too: an X11 client grabs the pointer for its menu and closes the menu on a click
    /// elsewhere, but rootless Xwayland hears of the pointer only over its own windows, so a
    /// click on a Wayland surface would leave the menu open and holding the pointer.
    /// [`x11_menu_open`]'s window gets the events, at points Xwayland turns into the root
    /// coordinates the grab is delivered with.
    pub(crate) fn pointer_target_under(
        &self,
        p: Point<f64, Logical>,
    ) -> Option<(FocusTarget, Point<f64, Logical>)> {
        use smithay::wayland::shell::wlr_layer::Layer;
        let layer_hit = |layers: &[Layer]| {
            let node = &self.output_nodes[self.node_idx_under(p)?];
            let origin = Point::<i32, Logical>::from(node.pos);
            let local = (p - origin.to_f64()).to_i32_round();
            let layer_map = layer_map_for_output(&node.output);
            layer_map.layers().rev().find_map(|layer| {
                if !layers.contains(&layer.layer()) {
                    return None;
                }
                let bbox = layer_map.layer_geometry(layer)?;
                popup_under(layer.wl_surface(), bbox.loc + origin, p).or_else(|| {
                    // The surface's input region decides, so a wallpaper that takes input on
                    // its icons alone leaves the rest of the screen to what lies under it.
                    layer
                        .surface_under((local - bbox.loc).to_f64(), WindowSurfaceType::ALL)
                        .map(|_| {
                            (
                                FocusTarget::LayerSurface(layer.clone()),
                                (bbox.loc + origin).to_f64(),
                            )
                        })
                })
            })
        };
        if let Some(menu) = self.x11_menu_open() {
            return Some(menu);
        }
        let under_fullscreen = self.node_idx_under(p).is_some_and(|idx| {
            crate::wayland::wm::fullscreen_on_top(
                &self.space,
                self.wm.as_ref(),
                &self.output_nodes[idx].output,
            )
        });
        let found = layer_hit(&[Layer::Overlay])
            .or_else(|| {
                if under_fullscreen {
                    self.space
                        .element_under(p)
                        .filter(|(window, _)| is_override_redirect(window))
                } else {
                    self.override_redirect_under(p)
                }
                .map(|(window, loc)| (FocusTarget::Window(window.clone()), loc.to_f64()))
            })
            .or_else(|| match under_fullscreen {
                true => None,
                false => layer_hit(&[Layer::Top]),
            })
            .or_else(|| {
                self.space.element_under(p).map(|(window, loc)| {
                    window
                        .wl_surface()
                        .and_then(|root| popup_under(&root, loc + window.geometry().loc, p))
                        .unwrap_or_else(|| (FocusTarget::Window(window.clone()), loc.to_f64()))
                })
            })
            .or_else(|| match under_fullscreen {
                true => layer_hit(&[Layer::Top]),
                false => None,
            })
            .or_else(|| layer_hit(&[Layer::Bottom, Layer::Background]));
        found.map(|(target, origin)| {
            if target.wl_surface().is_some_and(|s| self.is_nested_kwin(&s)) {
                (target, origin)
            } else {
                target.under_point(origin, p)
            }
        })
    }

    /// Whether `surface` is a nested KWin's, which takes every pointer event on its window's own
    /// surface.
    ///
    /// KWin shows windows on subsurfaces that take input and adds the position it gave one last
    /// to the events there, while an event already on its way is local to the position this
    /// compositor has applied. The pointer would jump by the difference whenever a subsurface
    /// moves; the window's own surface never does. A KWin that leaves its subsurfaces out of the
    /// input region gets the same events either way.
    ///
    /// KWin sets no app id and translates its title, so the connected process names it, read once
    /// per client.
    fn is_nested_kwin(&self, surface: &WlSurface) -> bool {
        let Some(client) = surface.client() else {
            return false;
        };
        let Some(data) = client.get_data::<ClientState>() else {
            return false;
        };
        *data.nested_kwin.get_or_init(|| {
            client
                .get_credentials(&self.dh)
                .ok()
                .and_then(|c| std::fs::read_to_string(format!("/proc/{}/comm", c.pid)).ok())
                .is_some_and(|comm| names_kwin(&comm))
        })
    }

    /// The topmost X11 override-redirect window whose input region holds the point, with where
    /// its surface is drawn, whatever window is stacked above it: off a fullscreen output the
    /// frame lifts every such window over the top layer and the other windows.
    fn override_redirect_under(
        &self,
        p: Point<f64, Logical>,
    ) -> Option<(&Window, Point<i32, Logical>)> {
        use smithay::desktop::space::SpaceElement;
        self.space
            .elements()
            .rev()
            .filter(|window| is_override_redirect(window))
            .find_map(|window| {
                let loc = self.space.element_location(window)? - window.geometry().loc;
                window
                    .is_in_input_region(&(p - loc.to_f64()))
                    .then_some((window, loc))
            })
    }

    /// The topmost X11 popup menu that is open, with where it lies. A menu Xwayland has not yet
    /// given its surface is not one: the pointer would take it as its focus with no enter sent,
    /// and Xwayland drops every motion after that until the focus changes again.
    fn x11_menu_open(&self) -> Option<(FocusTarget, Point<f64, Logical>)> {
        use smithay::xwayland::xwm::WmWindowType;
        let menu = self.space.elements().rev().find(|window| {
            window.x11_surface().is_some_and(|surface| {
                surface.is_override_redirect()
                    && surface.wl_surface().is_some()
                    && matches!(
                        surface.window_type(),
                        Some(
                            WmWindowType::PopupMenu
                                | WmWindowType::DropdownMenu
                                | WmWindowType::Menu
                        )
                    )
            })
        })?;
        let loc = self.space.element_location(menu)? - menu.geometry().loc;
        Some((FocusTarget::Window(menu.clone()), loc.to_f64()))
    }

    /// Live global logical origin of a focus target, or `None` when it is no longer mapped.
    ///
    /// Used during a pointer click grab so a grabbed subsurface or window that moves while the
    /// pointer lies outside its bounds still receives surface-local coordinates relative to its
    /// current position rather than the stale position captured at press time.
    pub(crate) fn focus_target_location(
        &self,
        target: &FocusTarget,
    ) -> Option<Point<f64, Logical>> {
        match target {
            FocusTarget::Window(window) => {
                let loc = self.space.element_location(window)? - window.geometry().loc;
                Some(loc.to_f64())
            }
            FocusTarget::LayerSurface(layer) => self.output_nodes.iter().find_map(|node| {
                let bbox = layer_map_for_output(&node.output).layer_geometry(layer)?;
                Some((bbox.loc + Point::<i32, Logical>::from(node.pos)).to_f64())
            }),
            FocusTarget::Popup(popup) => self.popup_location(popup),
            FocusTarget::Subsurface(subsurface, owner) => {
                let owner_origin = self.focus_target_location(owner)?.to_i32_round();
                let root = owner.wl_surface()?;
                surface_origin_in_tree(&root, owner_origin, subsurface).map(Point::to_f64)
            }
        }
    }

    /// Live global logical origin of a mapped popup, walking the mapped windows and layer
    /// surfaces that can own it.
    fn popup_location(&self, target: &PopupKind) -> Option<Point<f64, Logical>> {
        for window in self.space.elements() {
            let Some(root) = window.wl_surface() else {
                continue;
            };
            let Some(origin) = self.space.element_location(window) else {
                continue;
            };
            if let Some((popup, location)) =
                PopupManager::popups_for_surface(&root).find(|(p, _)| p == target)
            {
                return Some((origin + location - popup.geometry().loc).to_f64());
            }
        }
        for node in &self.output_nodes {
            let output_origin = Point::<i32, Logical>::from(node.pos);
            let layer_map = layer_map_for_output(&node.output);
            for layer in layer_map.layers() {
                let Some(bbox) = layer_map.layer_geometry(layer) else {
                    continue;
                };
                let origin = bbox.loc + output_origin;
                if let Some((popup, location)) =
                    PopupManager::popups_for_surface(layer.wl_surface()).find(|(p, _)| p == target)
                {
                    return Some((origin + location - popup.geometry().loc).to_f64());
                }
            }
        }
        None
    }

    /// Hands the keyboard to the topmost window shown once the window holding it is closed,
    /// unmapped, or parked, where typing would be lost until the next press on a window. A
    /// window policy moves the focus itself, and a layer surface keeps the keyboard.
    pub(crate) fn refocus_keyboard(&mut self) {
        if crate::wayland::wm::active(self) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let shown: Vec<&Window> = self
            .space
            .elements()
            .filter(|w| window_meta(w).is_none_or(|m| !m.parked.load(Ordering::Relaxed)))
            .collect();
        let kept = match keyboard.current_focus() {
            Some(FocusTarget::Window(window)) => shown.contains(&&window),
            Some(_) => true,
            None => false,
        };
        if !kept {
            let top = shown.last().map(|w| FocusTarget::Window((*w).clone()));
            keyboard.set_focus(self, top, next_serial());
        }
    }

    /// Hands pointer focus to what now lies under a still pointer once a window maps, unmaps,
    /// or moves, and ahead of a button or scroll that comes with no motion (a pointer-locked
    /// one), so input reaches what is shown there. A held grab keeps its focus until it ends.
    /// An enter reaches only the wl_pointers a client already holds and is not repeated to one
    /// bound later, so a client yet to bind one is not entered here: the window no longer shown
    /// is left, and the client's first input after it binds enters it.
    pub(crate) fn refocus_pointer(&mut self) {
        if self.host.is_some() || self.wm.as_ref().is_some_and(|wm| wm.pointer_taken) {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        let location = pointer.current_location();
        let under = self.pointer_target_under(location).filter(|(target, _)| {
            target
                .wl_surface()
                .and_then(|surface| surface.client())
                .is_none_or(|client| pointer.client_pointers(&client).next().is_some())
        });
        if pointer.current_focus() == under.as_ref().map(|(t, _)| t.clone()) {
            return;
        }
        let time = wayland_time();
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location,
                serial: next_serial(),
                time,
            },
        );
        if under.is_some() {
            pointer.motion(
                self,
                under.clone(),
                &MotionEvent {
                    location,
                    serial: next_serial(),
                    time,
                },
            );
        }
        pointer.frame(self);
        self.activate_constraint_under(&pointer, &under, location);
    }

    /// Activates a constraint waiting on the surface the pointer has arrived over.
    pub(crate) fn activate_constraint_under(
        &self,
        pointer: &PointerHandle<Self>,
        under: &Option<(FocusTarget, Point<f64, Logical>)>,
        location: Point<f64, Logical>,
    ) {
        let Some((target, origin)) = under.as_ref() else {
            return;
        };
        let Some(surface) = target.wl_surface() else {
            return;
        };
        with_pointer_constraint(&surface, pointer, |constraint| {
            if let Some(constraint) = constraint
                && !constraint.is_active()
                && constraint
                    .region()
                    .is_none_or(|region| region.contains((location - *origin).to_i32_round()))
            {
                constraint.activate();
            }
        });
    }

    /// Clamp a logical layout point into the nearest output's logical rectangle.
    pub(crate) fn clamp_logical(&self, p: Point<f64, Logical>) -> Point<f64, Logical> {
        let mut best: Option<(f64, Point<f64, Logical>)> = None;
        for node in self.output_nodes.iter().filter(|n| n.owner.is_none()) {
            let Some(geo) = node.logical_geometry() else {
                continue;
            };
            let scale = node.output.current_scale().fractional_scale();
            let g = geo.to_f64();
            let margin = 1.0 / scale.max(0.1);
            let cx = p.x.max(g.loc.x).min(g.loc.x + g.size.w - margin);
            let cy = p.y.max(g.loc.y).min(g.loc.y + g.size.h - margin);
            let d2 = (p.x - cx).powi(2) + (p.y - cy).powi(2);
            if best.as_ref().map(|(bd, _)| d2 < *bd).unwrap_or(true) {
                best = Some((d2, (cx, cy).into()));
            }
        }
        best.map(|(_, p)| p).unwrap_or(p)
    }

    /// Logical layout point -> physical union-layout coordinates (inverse of
    /// `layout_physical_to_logical` for in-bounds points; primary-relative otherwise).
    pub(crate) fn layout_logical_to_physical(&self, p: Point<f64, Logical>) -> (f64, f64) {
        let (x, y, _) = self.layout_logical_to_physical_scaled(p);
        (x, y)
    }

    /// `layout_logical_to_physical`, with the scale of the output it mapped through.
    pub(crate) fn layout_logical_to_physical_scaled(
        &self,
        p: Point<f64, Logical>,
    ) -> (f64, f64, f64) {
        let idx = self.node_idx_under(p).unwrap_or(0);
        let Some(node) = self.output_nodes.get(idx) else {
            return (p.x, p.y, 1.0);
        };
        let scale = node.output.current_scale().fractional_scale();
        (
            f64::from(node.pos.0) + (p.x - f64::from(node.pos.0)) * scale,
            f64::from(node.pos.1) + (p.y - f64::from(node.pos.1)) * scale,
            scale,
        )
    }

    /// Logical size of the given display's output.
    pub(crate) fn logical_size_of(&self, id: u32) -> Option<(i32, i32)> {
        let idx = self.node_idx_for_id(id)?;
        let geo = self.output_nodes[idx].logical_geometry()?;
        Some((geo.size.w, geo.size.h))
    }

    /// Whether the pointer's focus is an X11 window, as it is through a grab an X11 client's
    /// press holds.
    pub(crate) fn x11_holds_pointer(&self, pointer: &PointerHandle<Self>) -> bool {
        pointer.current_focus().is_some_and(
            |focus| matches!(focus.owner(), FocusTarget::Window(w) if w.x11_surface().is_some()),
        )
    }

    /// A nested session opens one host toplevel per screen, and a drag it carries from
    /// one screen to the next is its own to continue: the implicit grab that would keep
    /// handing the first window motion past its edge is released at the crossing, so
    /// the pointer enters the next screen's window and the session places its cursor
    /// through that window, at that screen's scale. Only a click grab still holding the
    /// window it started on is released, and only for another window of the same client.
    ///
    /// Under the window policy no nested session runs and the grab is kept, as wlroots keeps
    /// it: every X11 window is a window of the one Xwayland client, so a menu an X11 client
    /// maps under the pointer at a press would take the pointer before the release, and
    /// Xwayland, entering the menu with the button still down, sends the client a release of
    /// its own that the toolkit reads as the click choosing the item under the pointer.
    pub(crate) fn release_grab_across_screens(
        &mut self,
        pointer: &PointerHandle<Self>,
        under: &Option<(FocusTarget, Point<f64, Logical>)>,
        serial: Serial,
        time: InputTime,
    ) {
        if crate::wayland::wm::active(self) {
            return;
        }
        let Some(FocusTarget::Window(next)) = under.as_ref().map(|(t, _)| t.owner()) else {
            return;
        };
        let Some(GrabStartData {
            focus: Some((start, _)),
            ..
        }) = pointer.grab_start_data()
        else {
            return;
        };
        let FocusTarget::Window(held) = start.owner().clone() else {
            return;
        };
        let focused = pointer.current_focus();
        if held == *next
            || focused.as_ref().map(FocusTarget::owner) != Some(&FocusTarget::Window(held.clone()))
        {
            return;
        }
        let client_of = |w: &Window| w.wl_surface().and_then(|s| s.client()).map(|c| c.id());
        if client_of(&held).is_some() && client_of(&held) == client_of(next) {
            pointer.unset_grab(self, serial, time);
        }
    }

    /// Where the pointer is shown: where the window policy took it while it takes the pointer's
    /// motion, else the seat's pointer ([`crate::wayland::wm::judged_location`]). A frame drag
    /// whose press grabbed for the client moves the window and not the seat's pointer, so the
    /// cursor drawn into the stream, the position the page is told, and the display the pointer
    /// is on would otherwise stay where the drag began until it ends.
    pub(crate) fn pointer_shown_at(&self) -> Option<Point<f64, Logical>> {
        self.seat
            .get_pointer()
            .map(|p| crate::wayland::wm::judged_location(self, p.current_location()))
    }

    /// The display id under the pointer (primary when indeterminate).
    pub(crate) fn pointer_display(&self) -> u32 {
        self.pointer_shown_at()
            .and_then(|pos| self.node_idx_under(pos))
            .map(|idx| self.output_nodes[idx].id)
            .unwrap_or(0)
    }

    /// Whether `window` would land on top of a screen another window from the same client
    /// already occupies. A nested session opens one host toplevel per screen, and a second
    /// one covering the first would replace what the display shows rather than add to it.
    pub(crate) fn would_cover_screen(&self, window: &Window, id: u32) -> bool {
        let Some(client) = window.wl_surface().and_then(|s| s.client()) else {
            return false;
        };
        self.space
            .elements()
            .chain(self.pending_windows.iter())
            .filter(|w| !std::ptr::eq(*w, window) && w.wl_surface() != window.wl_surface())
            .any(|w| {
                window_output_id(w) == id
                    && !window_meta(w)
                        .map(|m| m.parked.load(Ordering::Relaxed))
                        .unwrap_or(false)
                    && w.wl_surface()
                        .and_then(|s| s.client())
                        .is_some_and(|c| c.id() == client.id())
            })
    }

    /// Map `window` clear of every output while keeping it tagged for `id`, so it holds its
    /// size and its place in the window list without being composited anywhere. A nested
    /// session's spare screens wait here until `create_output` gives them one.
    pub(crate) fn park_window(&mut self, window: &Window, id: u32) {
        let old_id = window_output_id(window);
        if let Some(meta) = window_meta(window) {
            meta.output.store(id, Ordering::Relaxed);
            meta.parked.store(true, Ordering::Relaxed);
        }
        if let (Some(surface), Some(idx)) = (window.wl_surface(), self.node_idx_for_id(old_id)) {
            self.output_nodes[idx].output.leave(&surface);
        }
        self.space.map_element(window.clone(), PARKED_POS, false);
        self.refocus_keyboard();
        self.refocus_pointer();
        if let Some(toplevel) = window.toplevel() {
            let toplevel = toplevel.clone();
            self.send_forced_fullscreen_configure(&toplevel);
        }
    }

    /// Place `window` on output `id`: retag its meta, remap it at the output's layout
    /// origin, move output enter/leave, push the output's fractional scale, and send the
    /// forced-fullscreen configure at that output's logical size.
    pub(crate) fn place_window_on_output(&mut self, window: &Window, id: u32) -> bool {
        let Some(idx) = self.node_idx_for_id(id) else {
            return false;
        };
        let old_id = window_output_id(window);
        let (new_output, pos) = {
            let node = &self.output_nodes[idx];
            (node.output.clone(), node.pos)
        };
        let old_output = self
            .node_idx_for_id(old_id)
            .map(|i| self.output_nodes[i].output.clone());
        if let Some(meta) = window_meta(window) {
            meta.output.store(id, Ordering::Relaxed);
            meta.parked.store(false, Ordering::Relaxed);
        }
        self.space.map_element(window.clone(), pos, true);
        self.refocus_pointer();
        if let Some(surface) = window.wl_surface() {
            if let Some(old) = old_output
                && old_id != id
            {
                old.leave(&surface);
            }
            show_on_output(&surface, &new_output);
        }
        if let Some(toplevel) = window.toplevel() {
            let toplevel = toplevel.clone();
            self.send_forced_fullscreen_configure(&toplevel);
        }
        true
    }

    /// Drain the clipboard delivery staged by `new_selection` and hand its `(mime, bytes)`
    /// entries, the flavors of one copy, to the clipboard sink off-thread; a cleared selection
    /// is handed over as no entries.
    ///
    /// Runs from the loop *after* the dispatch that stored the new client source, so the requests
    /// target the current selection rather than the previous one. It clones the callback, opens a
    /// pipe per mime, and asks the owning client source to write each into its pipe's writer. A
    /// spawned reader thread then reads the responses in turn. The overall bound is by SIZE (64
    /// MiB per flavor, then delivered truncated) so a hostile client cannot balloon memory; time
    /// only bounds INACTIVITY — a producer that keeps bytes flowing may take as long as it needs
    /// (a large transfer from a slow source still delivers), while one that goes silent for 10 s
    /// without closing its fd is dropped so each clipboard change cannot leak a pinned thread +
    /// pipe. Deliveries leave in the order they were staged: one that a later copy or clear
    /// overtook is dropped (`clipboard_generation`). The `SHUTDOWN` checks keep this off a
    /// consumer that is gone.
    pub(crate) fn process_pending_clipboard_read(&mut self) {
        let Some(mimes) = self.pending_clipboard_read.take() else {
            return;
        };
        if crate::SHUTDOWN.load(Ordering::Relaxed) {
            return;
        }
        let Some(cb) = self.clipboard_callback.clone() else {
            return;
        };
        let cleared = mimes.is_empty();
        let mut pipes = Vec::new();
        for mime in mimes {
            let Ok((reader, writer)) = std::io::pipe() else {
                continue;
            };
            let writer: std::os::fd::OwnedFd = writer.into();
            let served = match request_data_device_client_selection::<AppState>(
                &self.seat,
                mime.clone(),
                writer,
            ) {
                Ok(()) => true,
                Err(_) => match (std::io::pipe(), self.xwm.wm.as_mut()) {
                    (Ok((again, writer)), Some(xwm)) => {
                        drop(reader);
                        if xwm
                            .send_selection(SelectionTarget::Clipboard, mime.clone(), writer.into())
                            .is_ok()
                        {
                            pipes.push((mime, again));
                        }
                        continue;
                    }
                    _ => false,
                },
            };
            if served {
                pipes.push((mime, reader));
            }
        }
        if pipes.is_empty() && !cleared {
            return;
        }
        let generations = self.clipboard_generation.clone();
        let generation = generations.fetch_add(1, Ordering::Relaxed) + 1;
        std::thread::spawn(move || {
            let entries: Vec<(String, Vec<u8>)> = pipes
                .into_iter()
                .filter_map(|(mime, reader)| staged_flavor(mime, read_selection(reader)))
                .collect();
            if (entries.is_empty() && !cleared) || crate::SHUTDOWN.load(Ordering::Relaxed) {
                return;
            }
            if generations.load(Ordering::Relaxed) != generation {
                return;
            }
            cb.selection(entries);
        });
    }

    /// Resolve a `CursorImageStatus` into a job for the `wl-cursor` worker, which does the
    /// PNG encode, caching, and the GIL-bound Python call off the calloop thread. Also re-invoked
    /// from the calloop command handlers to replay the retained cursor when a callback
    /// (re)registers or a capture restarts.
    ///
    /// Only the renderer/surface-affine work happens here:
    ///
    /// 1. **Named** / **Hidden**: forwarded as-is (the worker owns its own theme handle).
    /// 2. **Surface** (a client-supplied cursor sprite): ignore any surface without the
    ///    `cursor_image` role, read the hotspot, then read the backing buffer by one of two paths:
    ///    - **SHM**: hash only the sprite's sub-region — width/height/stride/offset/format plus the
    ///      pixel span — because many sprites share one pool and differ only by `offset`, so hashing
    ///      the whole pool would collide; ship the raw pool bytes plus descriptor to the worker.
    ///    - **dmabuf** (`NotManaged`): bind it to the GLES renderer, copy the framebuffer to
    ///      `Abgr8888`, map it back (calloop-affine), and ship the raw RGBA readback.
    ///
    ///    A sprite whose buffer could not be read is dropped by the worker, preserving the
    ///    consumer's last cursor instead of blanking it (only "hide" carries empty data).
    pub(crate) fn send_cursor_image(&mut self, image: &CursorImageStatus) {
        if !self.cursor_callback_set {
            return;
        }
        let job = match image {
            CursorImageStatus::Named(icon) => {
                self.cursor_buffer = None;
                CursorJob::Named {
                    name: cursor_icon_to_str(icon),
                }
            }
            CursorImageStatus::Hidden => {
                self.cursor_buffer = None;
                CursorJob::Hide
            }
            CursorImageStatus::Surface(surface) => {
                let mut hot_x = 0;
                let mut hot_y = 0;
                let mut is_cursor_role = false;

                // The hotspot is set in logical surface coordinates; the consumer gets the
                // sprite in buffer pixels, so the hotspot ships in the same units.
                with_states(surface, |states| {
                    if states.role == Some("cursor_image") {
                        is_cursor_role = true;
                    }
                    let buffer_scale = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_scale
                        .max(1);
                    if let Some(attributes) = states.data_map.get::<Mutex<CursorImageAttributes>>()
                        && let Ok(guard) = attributes.lock()
                    {
                        hot_x = guard.hotspot.x * buffer_scale;
                        hot_y = guard.hotspot.y * buffer_scale;
                    }
                });

                if !is_cursor_role {
                    return;
                }

                let buffer_found = with_states(surface, |states| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();

                    if let Some(BufferAssignment::NewBuffer(b)) = &attrs.current().buffer {
                        return Some(b.clone());
                    }

                    if let Some(mutex) = states.data_map.get::<Mutex<RendererSurfaceState>>()
                        && let Ok(renderer_state) = mutex.try_lock()
                        && let Some(b) = renderer_state.buffer()
                    {
                        let wl_buffer: &wayland_server::protocol::wl_buffer::WlBuffer = b;
                        return Some(wl_buffer.clone());
                    }
                    None
                });

                let Some(buffer) = buffer_found else { return };

                let shm_result = with_buffer_contents(&buffer, |ptr, len, spec| {
                    // SAFETY: smithay maps the pool for `len` bytes for the span of this closure.
                    let pool = unsafe { std::slice::from_raw_parts(ptr, len) };
                    let bytes =
                        shm_sprite(pool, spec.width, spec.height, spec.stride, spec.offset)?;
                    let mut hasher = DefaultHasher::new();
                    spec.width.hash(&mut hasher);
                    spec.height.hash(&mut hasher);
                    spec.format.hash(&mut hasher);
                    bytes.hash(&mut hasher);
                    Some(CursorJob::Shm {
                        hash: hasher.finish(),
                        width: spec.width,
                        height: spec.height,
                        stride: spec.width * 4,
                        offset: 0,
                        opaque: spec.format == wl_shm::Format::Xrgb8888,
                        bytes,
                        hot_x,
                        hot_y,
                    })
                });

                let job = match shm_result {
                    Ok(job) => job,
                    Err(BufferAccessError::NotManaged) => {
                        let mut gles_job = None;
                        let dmabuf_opt = get_dmabuf(&buffer).ok().cloned();
                        if let Some(mut dmabuf) = dmabuf_opt
                            && is_sprite_sized(dmabuf.width() as i32, dmabuf.height() as i32)
                            && let Some(renderer) = self.gles_renderer.as_mut()
                        {
                            let width = dmabuf.width() as i32;
                            let height = dmabuf.height() as i32;

                            match renderer.bind(&mut dmabuf) {
                                Ok(frame) => {
                                    let rect =
                                        Rectangle::new((0, 0).into(), (width, height).into());
                                    match renderer.copy_framebuffer(&frame, rect, Fourcc::Abgr8888)
                                    {
                                        Ok(mapping) => match renderer.map_texture(&mapping) {
                                            Ok(data) => {
                                                let mut hasher = DefaultHasher::new();
                                                data.hash(&mut hasher);
                                                gles_job = Some(CursorJob::Gles {
                                                    hash: hasher.finish(),
                                                    width,
                                                    height,
                                                    bytes: data.to_vec(),
                                                    hot_x,
                                                    hot_y,
                                                });
                                            }
                                            Err(e) => eprintln!("Failed to map texture: {:?}", e),
                                        },
                                        Err(e) => eprintln!("Failed to copy framebuffer: {:?}", e),
                                    }
                                }
                                Err(e) => eprintln!("Failed to bind dmabuf to renderer: {:?}", e),
                            }
                        }
                        gles_job
                    }
                    Err(_) => None,
                };

                self.cursor_buffer = Some(buffer);
                let Some(job) = job else { return };
                job
            }
        };
        let _ = self.cursor_tx.send(job);
    }

    /// Deliver a surface-backed cursor whose dispatch ended without a commit of its surface
    /// (a client re-showing a sprite it attached earlier).
    pub(crate) fn flush_pending_cursor(&mut self) {
        if !self.cursor_surface_pending {
            return;
        }
        self.cursor_surface_pending = false;
        if let Some(icon) = self.current_cursor_icon.clone() {
            self.send_cursor_image(&icon);
        }
    }

    /// Re-apply the policy's keymap (base + overlays) to the seat keyboard, broadcasting to
    /// clients only when the content actually changed (smithay dedupes by content hash).
    pub(crate) fn apply_keymap_policy(&mut self) {
        let text = self.keymap_policy.keymap_text();
        self.apply_keymap_text(text);
    }

    /// Deliver `text` as the seat keymap (and the host virtual keyboard's, in
    /// host-capture mode). Empty text is ignored.
    pub(crate) fn apply_keymap_text(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        // Host-capture mode: the same managed keymap rides on the virtual
        // keyboard, so the host compositor translates injected keycodes with
        // selkies' keymap (overlay binds included) instead of its own.
        if let Some(host) = &self.host {
            host.set_keymap(&text);
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && let Err(e) = keyboard.set_keymap_from_string(self, text)
        {
            eprintln!("[Wayland] keymap swap failed: {e:?}");
        }
    }

    /// Resolve `keysyms` to `(keycode, level)` pairs, overlay-binding whatever the base
    /// cannot produce — at most ONE keymap swap for the whole batch, and never rebinding a
    /// keycode that is currently held down. Serves computer-use; the interactive input path
    /// resolves keysyms in selkies and injects plain keycodes.
    pub(crate) fn bind_keysyms(&mut self, keysyms: &[u32]) -> Vec<(u32, u32)> {
        let pressed: std::collections::HashSet<u32> = self
            .seat
            .get_keyboard()
            .map(|k| k.pressed_keys().iter().map(|c| c.raw()).collect())
            .unwrap_or_default();
        let (out, changed) = self.keymap_policy.bind_many(keysyms, &pressed);
        if changed {
            self.apply_keymap_policy();
        }
        out
    }

    /// `bind_keysyms` restricted to level-0 resolutions (see
    /// [`KeymapPolicy::bind_many_plain`]); used by the virtual-keyboard translation path, which
    /// cannot synthesize modifiers.
    pub(crate) fn bind_keysyms_plain(&mut self, keysyms: &[u32]) -> Vec<u32> {
        let pressed: std::collections::HashSet<u32> = self
            .seat
            .get_keyboard()
            .map(|k| k.pressed_keys().iter().map(|c| c.raw()).collect())
            .unwrap_or_default();
        let (out, changed) = self.keymap_policy.bind_many_plain(keysyms, &pressed);
        if changed {
            self.apply_keymap_policy();
        }
        out
    }

    /// Answer any client fullscreen/maximize (un)set request with the compositor's forced
    /// policy: every toplevel is Fullscreen+Activated at the CURRENT logical size of the
    /// output the window is placed on. The configure is always sent, so an app toggling
    /// fullscreen gets an explicit, current-geometry answer instead of silence or stale
    /// pending state.
    pub(crate) fn send_forced_fullscreen_configure(&mut self, toplevel: &ToplevelSurface) {
        let output_id = self
            .space
            .elements()
            .chain(self.pending_windows.iter())
            .find(|w| w.toplevel().map(|t| t == toplevel).unwrap_or(false))
            .map(window_output_id)
            .unwrap_or(0);
        let parked = self
            .space
            .elements()
            .chain(self.pending_windows.iter())
            .find(|w| w.toplevel().map(|t| t == toplevel).unwrap_or(false))
            .and_then(window_meta)
            .map(|meta| meta.parked.load(Ordering::Relaxed))
            .unwrap_or(false);
        let (logical_width, logical_height) = if parked {
            PARKED_LOGICAL_SIZE
        } else if let Some(size) = self.logical_size_of(output_id) {
            size
        } else {
            let scale = self.settings.scale.max(0.1);
            (
                (f64::from(self.settings.width) / scale).round() as i32,
                (f64::from(self.settings.height) / scale).round() as i32,
            )
        };
        toplevel.with_pending_state(|state| {
            state.states.set(XdgState::Fullscreen);
            state.states.set(XdgState::Activated);
            state.size = Some((logical_width, logical_height).into());
        });
        toplevel.send_configure();
    }
}

/// Clipboard mime types the bridge hands to Python. A picture is read as the first of the
/// image types the client's source offers; text as its markup, when it offers any, and the
/// first of the plain-text names beneath it, so a paste gets the text the source itself wrote.
const CLIPBOARD_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/bmp",
    "image/svg+xml",
    "image/svg",
];
const CLIPBOARD_TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
/// The flavor a password manager offers beside a secret it copies (KeePassXC and KDE set it to
/// `secret`), in KDE's spelling and the prefixed ones a toolkit that validates mime types can
/// see. It is read with the copy it marks, so the consumer can keep the secret out of every
/// history it would otherwise enter.
pub(crate) const CLIPBOARD_SECRET_HINTS: &[&str] = &[
    "x-kde-passwordManagerHint",
    "text/x-kde-passwordManagerHint",
    "application/x-kde-passwordManagerHint",
];

/// The flavors of a client's copy the bridge reads, from the mimes its source offers: the
/// picture, else the markup and the plain text, and a password manager's hint beside either.
/// None for a copy offering nothing the bridge reads, which then reads like a cleared one.
pub(crate) fn clipboard_flavors(offered: &[String]) -> Vec<String> {
    let has = |want: &str| offered.iter().any(|m| m == want);
    match CLIPBOARD_IMAGE_MIMES.iter().find(|m| has(m)) {
        Some(image) => vec![*image],
        None => ["text/html"]
            .iter()
            .filter(|m| has(m))
            .chain(CLIPBOARD_TEXT_MIMES.iter().find(|m| has(m)))
            .copied()
            .collect(),
    }
    .into_iter()
    .chain(CLIPBOARD_SECRET_HINTS.iter().copied().filter(|m| has(m)))
    .map(str::to_string)
    .collect()
}

/// A staged flavor as the sink gets it: left out where nothing was read, except a password
/// manager's hint, whose offer alone marks the copy secret.
fn staged_flavor(mime: String, read: Option<Vec<u8>>) -> Option<(String, Vec<u8>)> {
    let hint = CLIPBOARD_SECRET_HINTS.contains(&mime.as_str());
    let bytes = read.or_else(|| hint.then(Vec::new))?;
    Some((mime, bytes))
}

/// One staged clipboard flavor read to its end: the source's bytes, or nothing for a source
/// that wrote none or went silent.
fn read_selection(reader: std::io::PipeReader) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    const CAP: usize = 64 * 1024 * 1024;
    const IDLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
    let mut last_data = Instant::now();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        let remaining = IDLE_DEADLINE.checked_sub(last_data.elapsed())?;
        let mut pfd = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128).max(1) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            continue;
        }
        match (&reader).read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                last_data = Instant::now();
                let take_n = n.min(CAP - buf.len());
                buf.extend_from_slice(&chunk[..take_n]);
                if buf.len() == CAP {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::Interrupted
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return None,
        }
    }
    (!buf.is_empty()).then_some(buf)
}

/// Selection (clipboard) bridge between Wayland clients and Python. `SelectionUserData` is
/// the Python-owned payload, one `(mime, bytes)` entry per offered flavor, served to
/// pasting clients when Python holds the selection.
impl SelectionHandler for AppState {
    type SelectionUserData = std::sync::Arc<Vec<(String, Vec<u8>)>>;

    /// A client took the clipboard, or cleared it: announce it to Xwayland, pick the flavors
    /// to read, and stage them for the loop.
    ///
    /// Both selections are announced to Xwayland, so X11 clients paste what a Wayland client
    /// copied. Only client-owned clipboard (not primary) selections are relayed to Python. The source's
    /// flavors (`clipboard_flavors`) are recorded in `pending_clipboard_read`, and a cleared
    /// selection as no flavors. The read itself is deferred: the new source is stored only after
    /// this handler returns, so `process_pending_clipboard_read` runs post-dispatch and reads the
    /// new selection rather than the previous one.
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        seat: Seat<Self>,
    ) {
        crate::wayland::xwm::announce_selection(
            self,
            ty,
            source.as_ref().map(SelectionSource::mime_types),
        );
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let chosen = source.map_or_else(Vec::new, |source| clipboard_flavors(&source.mime_types()));
        // Recorded even with no callback armed, so SetClipboardCallback can re-stage a
        // read of a copy made while nobody was listening.
        self.current_selection_mimes.clone_from(&chosen);
        if crate::SHUTDOWN.load(Ordering::Relaxed) {
            return;
        }
        if self.clipboard_callback.is_none() {
            return;
        }
        self.pending_clipboard_read = Some(chosen);
        let _ = seat;
    }

    /// A client pastes a compositor-owned selection: an X11 client's copy is read from
    /// Xwayland, the consumer's is served from its entries ([`serve_selection`]).
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        if ty != SelectionTarget::Clipboard && ty != SelectionTarget::Primary {
            return;
        }
        if user_data.is_empty()
            && let Some(xwm) = self.xwm.wm.as_mut()
        {
            if let Err(e) = xwm.send_selection(ty, mime_type, fd) {
                eprintln!("[Wayland] X11 selection not read: {e:?}");
            }
            return;
        }
        serve_selection(user_data.clone(), &mime_type, fd);
    }
}

/// Stream the entry of a compositor-owned selection that answers `mime_type` into a pasting
/// client's fd, on a spawned thread since the receiving pipe may backpressure, bounded by an
/// idle deadline so a client that never reads its paste fd cannot pin the thread.
///
/// The text aliases are all advertised for the first text entry, so a request for any of them
/// takes it; every other advertised mime is an entry of its own. A mime no entry answers
/// closes the fd unwritten.
pub(crate) fn serve_selection<E>(entries: E, mime_type: &str, fd: std::os::fd::OwnedFd)
where
    E: std::ops::Deref<Target = Vec<(String, Vec<u8>)>> + Send + 'static,
{
    let Some(index) = entries
        .iter()
        .position(|(mime, _)| mime == mime_type)
        .or_else(|| {
            entries
                .iter()
                .position(|(mime, _)| mime.starts_with("text/plain"))
                .filter(|_| !mime_type.contains('/') || mime_type.starts_with("text/plain"))
        })
    else {
        return;
    };
    std::thread::spawn(move || {
        let _ = crate::wayland::wlclient::write_fd_all(
            &fd,
            &entries[index].1,
            crate::wayland::wlclient::IO_TIMEOUT,
        );
    });
}

/// `wl_data_device` protocol: exposes the managed state for drag-and-drop and clipboard
/// data transfers.
impl DataDeviceHandler for AppState {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}
/// wlr-data-control protocol: exposes the managed state so privileged clients can read and
/// set selections.
impl DataControlHandler for AppState {
    fn data_control_state(&mut self) -> &mut DataControlState {
        &mut self.data_control_state
    }
}
/// The tablet a browser's pen reaches the seat by; the default no-op tool-image callback leaves
/// the pen's cursor to the client's surface and the stream's own cursor.
impl smithay::input::tablet::TabletSeatHandler for AppState {
    type ToolFocus = WlSurface;
}

/// One browser's pen: its pen and eraser tools, and where its last sample left them.
pub struct PenState {
    pub tablet: smithay::input::tablet::Tablet,
    tools: [smithay::input::tablet::tool::TabletToolHandle<AppState>; 2],
    /// The end in proximity, true for the eraser.
    pub near: Option<bool>,
    pub contact: bool,
    pub barrel: u8,
    /// The surface under the pen belongs to a client that bound no tablet: the pen drives the
    /// pointer until its stroke ends.
    pub as_pointer: bool,
}

impl PenState {
    pub fn new(
        tablet: smithay::input::tablet::Tablet,
        tip: smithay::input::tablet::tool::TabletToolHandle<AppState>,
        eraser: smithay::input::tablet::tool::TabletToolHandle<AppState>,
    ) -> Self {
        Self {
            tablet,
            tools: [tip, eraser],
            near: None,
            contact: false,
            barrel: 0,
            as_pointer: false,
        }
    }

    /// The tool of the end in range.
    pub fn tool(&self, eraser: bool) -> smithay::input::tablet::tool::TabletToolHandle<AppState> {
        self.tools[usize::from(eraser)].clone()
    }

    /// Out of range: nothing touches or is pressed.
    pub fn rest(&mut self) {
        (self.near, self.contact, self.barrel, self.as_pointer) = (None, false, 0, false);
    }
}

/// ext-data-control: the standardized successor of wlr-data-control. Both globals
/// stay advertised, sharing the same selection state, so older clipboard managers
/// keep working while current ones use the ext protocol.
impl ExtDataControlHandler for AppState {
    fn data_control_state(&mut self) -> &mut ExtDataControlState {
        &mut self.ext_data_control_state
    }
}

/// `wl_data_device.start_drag`: a client's drag becomes Smithay's drag-and-drop grab on the
/// pointer or the touch point that started it, which offers the source to the surface under it,
/// Wayland or X11 through the X11 window manager's bridge, and drops it on release; its icon is
/// drawn at the pointer until then (`AppState::dnd_icon`). The trait's own default cancels every
/// drag, which left a drag between two windows, or out of one, ending as it began.
impl WaylandDndGrabHandler for AppState {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.dnd_icon = icon.map(|surface| (surface, (0, 0).into()));
        let display = self.dh.clone();
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    source.cancel();
                    return;
                };
                let Some(start) = pointer.grab_start_data() else {
                    source.cancel();
                    return;
                };
                let grab = DnDGrab::new_pointer(&display, start, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    source.cancel();
                    return;
                };
                let Some(start) = touch.grab_start_data() else {
                    source.cancel();
                    return;
                };
                let grab = DnDGrab::new_touch(&display, start, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}
/// Buffer lifecycle hook: buffer destruction needs no bookkeeping here.
impl BufferHandler for AppState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}
/// `wl_shm` protocol: exposes the shared-memory buffer state.
impl ShmHandler for AppState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
/// Output protocol: a `wl_output` a client binds after the globals that name outputs enters
/// the workspace group and the window handles on it, since those enters reach only the
/// objects the client held when they were sent.
impl OutputHandler for AppState {
    fn output_bound(
        &mut self,
        output: Output,
        wl_output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    ) {
        crate::wayland::workspace::output_bound(self, &output, &wl_output);
        crate::wayland::foreign_toplevel::output_bound(self, &output, &wl_output);
    }
}

/// Linux-dmabuf protocol: imports client dmabufs into the GLES renderer.
///
/// `dmabuf_imported` attempts the import into the GLES renderer and signals the client through the
/// notifier — success only when a GLES renderer exists and the import succeeds, otherwise failure
/// (the software / pixman path advertises no dmabuf global, so it always fails here).
impl DmabufHandler for AppState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if let Some(renderer) = self.gles_renderer.as_mut() {
            if renderer.import_dmabuf(&dmabuf, None).is_ok() {
                let _ = notifier.successful::<AppState>();
            } else {
                notifier.failed();
            }
        } else {
            notifier.failed();
        }
    }
}

/// The handle `ext_foreign_toplevel_list_v1` lists a surface's toplevel under, kept on the
/// surface. A surface outlives its toplevel: an application that hides a window and shows it
/// again makes another on the same one, listed under a handle of its own.
#[derive(Default)]
struct ListedToplevel(Mutex<Option<ForeignToplevelHandle>>);

impl ImageCaptureSourceHandler for AppState {
    fn source_destroyed(&mut self, _source: ImageCaptureSource) {}
}

impl OutputCaptureSourceHandler for AppState {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.output_capture_source_state
    }

    fn output_source_created(&mut self, source: ImageCaptureSource, output: &Output) {
        source.user_data().insert_if_missing(|| output.downgrade());
    }
}

/// ext-image-copy-capture: external clients capturing this compositor's outputs.
///
/// A dmabuf-capable client gets the render formats of the GLES renderer and its frames
/// are filled with one GPU blit from the output's composited buffer; an shm client gets
/// a readback. Frames complete from the render loop, never from a stale backbuffer.
impl ImageCopyCaptureHandler for AppState {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        let output = source.user_data().get::<WeakOutput>()?.upgrade()?;
        output_capture_constraints(&output, self.gles_renderer.as_ref(), &self.render_node_path)
    }

    fn new_session(&mut self, session: CopySession) {
        let Some(output) = session.source().user_data().get::<WeakOutput>().cloned() else {
            session.stop();
            return;
        };
        match self.capture_constraints(&session.source()) {
            Some(constraints) => {
                session.update_constraints(constraints);
                self.copy_sessions.push(OutputCopySession {
                    session,
                    output,
                    pending: None,
                    delivered_once: false,
                });
            }
            None => session.stop(),
        }
    }

    fn frame(&mut self, session: &CopySessionRef, frame: CopyFrame) {
        match self
            .copy_sessions
            .iter_mut()
            .find(|cs| cs.session == *session)
        {
            Some(cs) => cs.pending = Some(frame),
            None => frame.fail(CaptureFailureReason::Unknown),
        }
    }

    fn frame_aborted(&mut self, frame: CopyFrameRef) {
        for cs in self.copy_sessions.iter_mut() {
            if cs.pending.as_ref().is_some_and(|f| *f == frame) {
                cs.pending = None;
            }
        }
    }

    fn session_destroyed(&mut self, session: CopySessionRef) {
        self.copy_sessions.retain(|cs| cs.session != session);
    }
}

impl AppState {
    pub fn copy_frame_pending_for(&self, output: &Output) -> bool {
        self.copy_sessions
            .iter()
            .any(|cs| cs.pending.is_some() && cs.output.upgrade().as_ref() == Some(output))
    }
}

/// Buffer constraints for capturing `output`: its current mode's size, the shm formats
/// both render paths can serve, and — with a GLES renderer — the renderer's dmabuf
/// render formats so a client buffer can be blitted to on the GPU.
pub fn output_capture_constraints(
    output: &Output,
    renderer: Option<&GlesRenderer>,
    render_node_path: &str,
) -> Option<BufferConstraints> {
    let mode = output.current_mode()?;
    let dma = renderer.and_then(|renderer| {
        let node = DrmNode::from_path(render_node_path).ok()?;
        let mut formats: Vec<(Fourcc, Vec<Modifier>)> = Vec::new();
        for f in Bind::<Dmabuf>::supported_formats(renderer)? {
            match formats.iter_mut().find(|(code, _)| *code == f.code) {
                Some((_, mods)) => mods.push(f.modifier),
                None => formats.push((f.code, vec![f.modifier])),
            }
        }
        (!formats.is_empty()).then_some(DmabufConstraints { node, formats })
    });
    Some(BufferConstraints {
        size: (mode.size.w, mode.size.h).into(),
        shm: vec![wl_shm::Format::Argb8888, wl_shm::Format::Xrgb8888],
        dma,
    })
}

/// Fractional-scale protocol: tells a newly-bound surface the current fractional scale of the
/// output that shows it (the primary's until it is shown) so it renders at the right pixel
/// density.
impl FractionalScaleHandler for AppState {
    fn new_fractional_scale(
        &mut self,
        surface: smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        let root = callback_root(&self.popups, &surface);
        let shown = self
            .output_nodes
            .iter()
            .find(|node| shows_surface(&self.space, &node.output, &root))
            .map(|node| &node.output);
        if let Some(output) = shown.or_else(|| self.primary_output()) {
            let scale = output.current_scale().fractional_scale();
            with_states(&surface, |states| {
                smithay::wayland::compositor::send_surface_state(
                    &surface,
                    states,
                    scale.ceil() as i32,
                    smithay::utils::Transform::Normal,
                );
                smithay::wayland::fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(scale);
                });
            });
        }
    }
}

/// Input-event target for Smithay's seat handlers. Smithay requires a concrete type as the
/// "target" of a keyboard / pointer / touch event; `FocusTarget` bridges that to the concrete
/// Wayland surface behind a window, popup, or layer surface.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum FocusTarget {
    Window(Window),
    Popup(PopupKind),
    LayerSurface(DesktopLayerSurface),
    /// A subsurface under the pointer, which takes the pointer's events on its own surface
    /// (a browser draws its permission and menu bubbles so), with the window, popup, or layer
    /// surface it belongs to, which everything but those events goes by: the keyboard, the
    /// window policy, a grab's window.
    Subsurface(WlSurface, Box<FocusTarget>),
}

impl FocusTarget {
    /// The window, popup, or layer surface this target is, or a subsurface belongs to.
    pub(crate) fn owner(&self) -> &FocusTarget {
        match self {
            FocusTarget::Subsurface(_, owner) => owner.owner(),
            target => target,
        }
    }

    /// This target, or the subsurface of its surface tree that takes input at the logical
    /// point `p` where one does, with the origin pointer events there are local to; `origin`
    /// is where this target's own surface lies. A point the tree takes no input at leaves the
    /// target as it is.
    fn under_point(
        self,
        origin: Point<f64, Logical>,
        p: Point<f64, Logical>,
    ) -> (FocusTarget, Point<f64, Logical>) {
        let Some(root) = self.wl_surface().map(Cow::into_owned) else {
            return (self, origin);
        };
        match under_from_surface_tree(&root, p, origin.to_i32_round(), WindowSurfaceType::ALL) {
            Some((surface, at)) if surface != root => (
                FocusTarget::Subsurface(surface, Box::new(self)),
                at.to_f64(),
            ),
            _ => (self, origin),
        }
    }
}

/// Whether `focused` is `committed` or lies under it, and `committed` holds no buffer now, which
/// unmaps its whole branch.
pub(crate) fn unmapped_under(focused: &WlSurface, committed: &WlSurface) -> bool {
    std::iter::successors(
        Some(focused.clone()),
        smithay::wayland::compositor::get_parent,
    )
    .any(|s| s == *committed)
        && !smithay::backend::renderer::utils::with_renderer_surface_state(committed, |s| {
            s.buffer().is_some()
        })
        .unwrap_or(false)
}

/// Global logical origin of `target` inside `root`'s mapped surface tree, where `root` sits at
/// `root_origin`.
///
/// Traverses down through mapped `surface_view` offsets and skips unmapped branches (surfaces
/// with no attached buffer), returning `None` if `target` has detached its buffer or left the
/// tree.
pub(crate) fn surface_origin_in_tree(
    root: &WlSurface,
    root_origin: Point<i32, Logical>,
    target: &WlSurface,
) -> Option<Point<i32, Logical>> {
    let found = std::cell::RefCell::new(None);
    with_surface_tree_downward(
        root,
        root_origin,
        |surface, states, loc: &Point<i32, Logical>| {
            if found.borrow().is_some() {
                return TraversalAction::SkipChildren;
            }
            let Some(view) = states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .and_then(|data| data.lock().unwrap().view())
            else {
                return TraversalAction::SkipChildren;
            };
            let at = *loc + view.offset;
            if surface == target {
                *found.borrow_mut() = Some(at);
                TraversalAction::SkipChildren
            } else {
                TraversalAction::DoChildren(at)
            }
        },
        |_, _, _| {},
        |_, _, _| found.borrow().is_none(),
    );
    found.into_inner()
}

/// Implicit pointer click grab that tracks the grabbed surface's live origin on every motion.
///
/// Smithay's default `ClickGrab` updates its stored surface origin only when the hit test
/// under the pointer still returns the exact same target. During a drag started on a moving
/// subsurface (such as a nested compositor's overlay plane), the pointer routinely outruns or
/// leaves the subsurface, freezing the stored origin while the client repositions the
/// subsurface and causing surface-local coordinates to jump by the stale-vs-live offset. When
/// a grabbed subsurface unmaps mid-drag (null buffer), the grab re-anchors to its owning
/// surface so motion stays aligned instead of targeting a detached subsurface.
struct LiveClickGrab {
    start_data: GrabStartData<AppState>,
    focus: Option<(FocusTarget, Point<f64, Logical>)>,
}

impl LiveClickGrab {
    fn new(start_data: GrabStartData<AppState>) -> Self {
        Self {
            focus: start_data.focus.clone(),
            start_data,
        }
    }
}

/// Refresh a click grab's stored `(target, origin)` before delivering motion.
///
/// Always queries `live_origin` for the held target so a moving subsurface or window never
/// delivers coordinates relative to its stale press-time origin when the pointer moves outside
/// it. If a held subsurface has unmapped (returning `None`), re-anchors the grab to its owning
/// surface when that owner is still mapped.
fn resolve_click_grab_focus<F>(
    grab_focus: &mut Option<(FocusTarget, Point<f64, Logical>)>,
    mut live_origin: F,
) where
    F: FnMut(&FocusTarget) -> Option<Point<f64, Logical>>,
{
    let Some((grab_target, grab_location)) = grab_focus.as_mut() else {
        return;
    };
    if let Some(live) = live_origin(grab_target) {
        *grab_location = live;
    } else if let FocusTarget::Subsurface(_, owner) = grab_target {
        let owner_target = owner.owner().clone();
        if let Some(owner_loc) = live_origin(&owner_target) {
            *grab_target = owner_target;
            *grab_location = owner_loc;
        }
    }
}

impl PointerGrab<AppState> for LiveClickGrab {
    fn motion(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        _focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        resolve_click_grab_focus(&mut self.focus, |target| data.focus_target_location(target));
        handle.motion(data, self.focus.clone(), event);
    }

    fn relative_motion(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, false);
        }
    }

    fn axis(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut AppState, handle: &mut PointerInnerHandle<'_, AppState>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut AppState,
        handle: &mut PointerInnerHandle<'_, AppState>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<AppState> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut AppState) {}
}

/// The popup of `root`, whose popups are placed from `origin`, that lies under the logical
/// point `p`, as a focus target with the popup's own origin.
fn popup_under(
    root: &WlSurface,
    origin: Point<i32, Logical>,
    p: Point<f64, Logical>,
) -> Option<(FocusTarget, Point<f64, Logical>)> {
    PopupManager::popups_for_surface(root).find_map(|(popup, location)| {
        let at = origin + location - popup.geometry().loc;
        under_from_surface_tree(popup.wl_surface(), p, at, WindowSurfaceType::ALL)
            .map(|_| (FocusTarget::Popup(popup), at.to_f64()))
    })
}

/// Wrap a `Window` as a focus target.
impl From<Window> for FocusTarget {
    fn from(w: Window) -> Self {
        FocusTarget::Window(w)
    }
}

/// Wrap a popup as a focus target.
impl From<PopupKind> for FocusTarget {
    fn from(p: PopupKind) -> Self {
        FocusTarget::Popup(p)
    }
}

/// Wrap a layer surface as a focus target.
impl From<DesktopLayerSurface> for FocusTarget {
    fn from(l: DesktopLayerSurface) -> Self {
        FocusTarget::LayerSurface(l)
    }
}

/// Liveness of a focus target: true while its underlying window / popup / layer surface is
/// still alive, so dead targets are dropped from focus.
impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            FocusTarget::Window(w) => w.alive(),
            FocusTarget::Popup(p) => p.alive(),
            FocusTarget::LayerSurface(l) => l.alive(),
            FocusTarget::Subsurface(surface, owner) => surface.alive() && owner.alive(),
        }
    }
}

/// Expose the wrapped target's underlying `wl_surface` and same-client checks so Smithay
/// can route focus and selection ownership by client.
impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            FocusTarget::Window(w) => w.wl_surface(),
            FocusTarget::Popup(p) => Some(Cow::Borrowed(p.wl_surface())),
            FocusTarget::LayerSurface(l) => Some(Cow::Borrowed(l.wl_surface())),
            FocusTarget::Subsurface(surface, _) => Some(Cow::Borrowed(surface)),
        }
    }
    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        match self {
            FocusTarget::Window(w) => w.same_client_as(object_id),
            FocusTarget::Popup(p) => p.wl_surface().id().same_client_as(object_id),
            FocusTarget::LayerSurface(l) => l.wl_surface().id().same_client_as(object_id),
            FocusTarget::Subsurface(surface, _) => surface.id().same_client_as(object_id),
        }
    }
}

impl FocusTarget {
    /// The X11 window this target is, or a subsurface belongs to, which takes the keyboard
    /// through Smithay's window manager rather than through its `wl_surface` alone.
    fn keyboard_x11(&self) -> Option<&smithay::xwayland::X11Surface> {
        match self.owner() {
            FocusTarget::Window(window) => window.x11_surface(),
            _ => None,
        }
    }

    /// Whether this target's surface belongs to a client being torn down, which no event may
    /// name ([`client_torn_down`]).
    fn client_torn_down(&self) -> bool {
        self.wl_surface()
            .is_some_and(|surface| client_torn_down(&surface))
    }
}

/// Whether `surface` is alive while its client is being torn down.
///
/// libwayland destroys a disconnected client's objects one at a time, in id order, after it has
/// unlinked the client, so a destructor that moves the seat's focus (a toplevel unmapping, which
/// refocuses the pointer) runs while the client's later objects are still alive: a pointer, a
/// keyboard, a text input, and the surface an event to them would name. wayland-backend panics
/// on such an event rather than refuse it, inside libwayland's destructor callback, where the
/// panic aborts the process. The client no longer resolves from its objects then, which tells
/// this window apart, and an event naming such a surface is not sent: the seat's state for the
/// client goes with it. A destroyed surface is not this window; an event to it is refused on its
/// own, and the seat still clears what it held for it.
pub(crate) fn client_torn_down(surface: &WlSurface) -> bool {
    surface.is_alive() && surface.client().is_none()
}

/// Forward every keyboard event (enter / leave / key / modifiers) to the target that carries
/// Smithay's real keyboard-target implementation; a subsurface's events go to the surface it
/// belongs to, since keyboard focus is a whole window's.
///
/// An X11 window's events go to its [`smithay::xwayland::X11Surface`], never straight to its
/// `wl_surface`: Xwayland routes a key to the X server's input focus, not to the surface the
/// seat entered, so the X focus has to follow the seat (`SetInputFocus` or `WM_TAKE_FOCUS` on
/// enter, by the window's ICCCM input model, and a release on leave), or every key goes to
/// whichever window an X client last focused itself. A window the policy focuses as it maps has
/// no `wl_surface` until Xwayland associates one, and the X11 surface holds that enter until it
/// does, where the bare surface would drop it and leave Xwayland hearing no keys at all.
///
/// The enter and leave that name the surface are not sent to a client being torn down
/// ([`client_torn_down`]).
impl KeyboardTarget<AppState> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        if self.owner().client_torn_down() {
            return;
        }
        if let Some(x11) = self.keyboard_x11() {
            KeyboardTarget::enter(x11, seat, data, keys, serial);
        } else if let Some(surface) = self.owner().wl_surface() {
            KeyboardTarget::enter(surface.as_ref(), seat, data, keys, serial);
        }
    }
    fn leave(&self, seat: &Seat<AppState>, data: &mut AppState, serial: Serial) {
        if self.owner().client_torn_down() {
            return;
        }
        if let Some(x11) = self.keyboard_x11() {
            KeyboardTarget::leave(x11, seat, data, serial);
        } else if let Some(surface) = self.owner().wl_surface() {
            KeyboardTarget::leave(surface.as_ref(), seat, data, serial);
        }
    }
    fn key(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        if let Some(x11) = self.keyboard_x11() {
            KeyboardTarget::key(x11, seat, data, key, state, serial, time);
        } else if let Some(surface) = self.owner().wl_surface() {
            KeyboardTarget::key(surface.as_ref(), seat, data, key, state, serial, time);
        }
    }
    fn modifiers(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        if let Some(x11) = self.keyboard_x11() {
            KeyboardTarget::modifiers(x11, seat, data, modifiers, serial);
        } else if let Some(surface) = self.owner().wl_surface() {
            KeyboardTarget::modifiers(surface.as_ref(), seat, data, modifiers, serial);
        }
    }
}

/// Forward drag-and-drop focus events (enter / motion / leave / drop) to the wrapped
/// target's underlying `wl_surface`, reusing the `WlSurface` offer-data type; the enter that
/// names the surface is not sent to a client being torn down ([`client_torn_down`]).
impl DndFocus<AppState> for FocusTarget {
    type OfferData<S: Source> = <WlSurface as DndFocus<AppState>>::OfferData<S>;

    fn enter<S: Source>(
        &self,
        data: &mut AppState,
        dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<AppState>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<Self::OfferData<S>> {
        if self.client_torn_down() {
            return None;
        }
        if let Some(surface) = self.wl_surface() {
            <WlSurface as DndFocus<AppState>>::enter(
                surface.as_ref(),
                data,
                dh,
                source,
                seat,
                location,
                serial,
            )
        } else {
            None
        }
    }

    fn motion<S: Source>(
        &self,
        data: &mut AppState,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<AppState>,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        if let Some(surface) = self.wl_surface() {
            <WlSurface as DndFocus<AppState>>::motion(
                surface.as_ref(),
                data,
                offer,
                seat,
                location,
                time,
            )
        }
    }

    fn leave<S: Source>(
        &self,
        data: &mut AppState,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<AppState>,
    ) {
        if let Some(surface) = self.wl_surface() {
            <WlSurface as DndFocus<AppState>>::leave(surface.as_ref(), data, offer, seat)
        }
    }

    fn drop<S: Source>(
        &self,
        data: &mut AppState,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<AppState>,
    ) {
        if let Some(surface) = self.wl_surface() {
            <WlSurface as DndFocus<AppState>>::drop(surface.as_ref(), data, offer, seat)
        }
    }
}

/// Forward every pointer event (motion, buttons, axis, and all swipe / pinch / hold gesture
/// phases) to the wrapped target's underlying `wl_surface`; the enter, leave, and gesture
/// beginnings that name the surface are not sent to a client being torn down
/// ([`client_torn_down`]).
impl PointerTarget<AppState> for FocusTarget {
    fn enter(&self, seat: &Seat<AppState>, data: &mut AppState, event: &MotionEvent) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::enter(surface.as_ref(), seat, data, event);
        }
    }
    fn motion(&self, seat: &Seat<AppState>, data: &mut AppState, event: &MotionEvent) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::motion(surface.as_ref(), seat, data, event);
        }
    }
    fn relative_motion(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &RelativeMotionEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::relative_motion(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn button(&self, seat: &Seat<AppState>, data: &mut AppState, event: &ButtonEvent) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::button(surface.as_ref(), seat, data, event);
        }
    }
    fn axis(&self, seat: &Seat<AppState>, data: &mut AppState, frame: AxisFrame) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::axis(surface.as_ref(), seat, data, frame);
        }
    }
    fn frame(&self, seat: &Seat<AppState>, data: &mut AppState) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::frame(surface.as_ref(), seat, data);
        }
    }
    fn leave(&self, seat: &Seat<AppState>, data: &mut AppState, serial: Serial, time: InputTime) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::leave(
                surface.as_ref(),
                seat,
                data,
                serial,
                time,
            );
        }
    }
    fn gesture_swipe_begin(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GestureSwipeBeginEvent,
    ) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_swipe_begin(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_swipe_update(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GestureSwipeUpdateEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_swipe_update(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_swipe_end(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GestureSwipeEndEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_swipe_end(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_pinch_begin(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GesturePinchBeginEvent,
    ) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_pinch_begin(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_pinch_update(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GesturePinchUpdateEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_pinch_update(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_pinch_end(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GesturePinchEndEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_pinch_end(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_hold_begin(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GestureHoldBeginEvent,
    ) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_hold_begin(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
    fn gesture_hold_end(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &GestureHoldEndEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::pointer::PointerTarget::gesture_hold_end(
                surface.as_ref(),
                seat,
                data,
                event,
            );
        }
    }
}

/// Forward every touch event (down / up / motion / frame / cancel / shape / orientation) to
/// the wrapped target's underlying `wl_surface`; the down that names the surface is not sent
/// to a client being torn down ([`client_torn_down`]).
impl TouchTarget<AppState> for FocusTarget {
    fn down(&self, seat: &Seat<AppState>, data: &mut AppState, event: &DownEvent) {
        if self.client_torn_down() {
            return;
        }
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::down(surface.as_ref(), seat, data, event);
        }
    }
    fn up(&self, seat: &Seat<AppState>, data: &mut AppState, event: &UpEvent) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::up(surface.as_ref(), seat, data, event);
        }
    }
    fn motion(
        &self,
        seat: &Seat<AppState>,
        data: &mut AppState,
        event: &smithay::input::touch::MotionEvent,
    ) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::motion(surface.as_ref(), seat, data, event);
        }
    }
    fn frame(&self, seat: &Seat<AppState>, data: &mut AppState, marker: FrameMarker) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::frame(surface.as_ref(), seat, data, marker);
        }
    }
    fn cancel(&self, seat: &Seat<AppState>, data: &mut AppState, marker: FrameMarker) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::cancel(surface.as_ref(), seat, data, marker);
        }
    }
    fn shape(&self, seat: &Seat<AppState>, data: &mut AppState, event: &ShapeEvent) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::shape(surface.as_ref(), seat, data, event);
        }
    }
    fn orientation(&self, seat: &Seat<AppState>, data: &mut AppState, event: &OrientationEvent) {
        if let Some(surface) = self.wl_surface() {
            smithay::input::touch::TouchTarget::orientation(surface.as_ref(), seat, data, event);
        }
    }
    fn last_frame(&self, seat: &Seat<AppState>, data: &mut AppState) -> Option<FrameMarker> {
        self.wl_surface().and_then(|surface| {
            smithay::input::touch::TouchTarget::last_frame(surface.as_ref(), seat, data)
        })
    }
}

/// Map a Smithay `CursorIcon` to its CSS cursor-name string, used both for themed-cursor
/// lookup and for the name handed to the Python cursor callback; unknown icons fall back to
/// `"default"`.
pub fn cursor_icon_to_str(icon: &CursorIcon) -> &'static str {
    match icon {
        CursorIcon::Default => "default",
        CursorIcon::ContextMenu => "context-menu",
        CursorIcon::Help => "help",
        CursorIcon::Pointer => "pointer",
        CursorIcon::Progress => "progress",
        CursorIcon::Wait => "wait",
        CursorIcon::Cell => "cell",
        CursorIcon::Crosshair => "crosshair",
        CursorIcon::Text => "text",
        CursorIcon::VerticalText => "vertical-text",
        CursorIcon::Alias => "alias",
        CursorIcon::Copy => "copy",
        CursorIcon::Move => "move",
        CursorIcon::NoDrop => "no-drop",
        CursorIcon::NotAllowed => "not-allowed",
        CursorIcon::Grab => "grab",
        CursorIcon::Grabbing => "grabbing",
        CursorIcon::AllScroll => "all-scroll",
        CursorIcon::ColResize => "col-resize",
        CursorIcon::RowResize => "row-resize",
        CursorIcon::NResize => "n-resize",
        CursorIcon::EResize => "e-resize",
        CursorIcon::SResize => "s-resize",
        CursorIcon::WResize => "w-resize",
        CursorIcon::NeResize => "ne-resize",
        CursorIcon::NwResize => "nw-resize",
        CursorIcon::SeResize => "se-resize",
        CursorIcon::SwResize => "sw-resize",
        CursorIcon::EwResize => "ew-resize",
        CursorIcon::NsResize => "ns-resize",
        CursorIcon::NeswResize => "nesw-resize",
        CursorIcon::NwseResize => "nwse-resize",
        CursorIcon::ZoomIn => "zoom-in",
        CursorIcon::ZoomOut => "zoom-out",
        _ => "default",
    }
}

/// Seat wiring: declares the keyboard / pointer / touch focus types and reacts to cursor
/// changes and keyboard-focus moves.
impl SeatHandler for AppState {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = FocusTarget;
    type TouchFocus = FocusTarget;
    fn seat_state(&mut self) -> &mut SeatState<AppState> {
        &mut self.seat_state
    }

    fn click_grab(&mut self, start_data: GrabStartData<Self>) -> impl PointerGrab<Self> {
        LiveClickGrab::new(start_data)
    }

    /// A client requested a cursor change (named, hidden, or surface-backed): retain it as
    /// the current icon and forward it to the Python cursor callback. A surface-backed one
    /// is delivered by the surface's commit or by `flush_pending_cursor`, whichever is first.
    /// Records the cursor a client asked for and shows it unless the policy shows its own: the
    /// seat resets to the default as the pointer leaves a client for a frame.
    fn cursor_image(&mut self, _seat: &Seat<AppState>, image: CursorImageStatus) {
        self.current_cursor_icon = Some(image.clone());
        self.cursor_surface_pending = matches!(image, CursorImageStatus::Surface(_));
        let policy_cursor = self.wm.as_ref().is_some_and(|wm| wm.cursor.is_some());
        if !self.cursor_surface_pending && !policy_cursor {
            self.send_cursor_image(&image);
        }
    }

    /// Keep BOTH selections' focus following keyboard focus: without the data-device half,
    /// the focused client never receives wl_data_offer events and Ctrl+V paste is a silent
    /// no-op even while the compositor-side selection is correct (primary covers only
    /// middle-click paste). The text inputs follow it too (`crate::wayland::text_input`).
    fn focus_changed(&mut self, seat: &Seat<AppState>, focus: Option<&Self::KeyboardFocus>) {
        let dh = &self.dh;
        let client = focus
            .and_then(|t| t.wl_surface())
            .and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
        crate::wayland::text_input::focus_changed(self, focus);
        self.keyboard_focus = match focus {
            Some(FocusTarget::Window(window)) => window_meta(window).map(|m| m.id),
            _ => None,
        };
        crate::wayland::foreign_toplevel::update_all(self);
        crate::wayland::xwm::publish_stacking(self);
    }
}

/// Pointer-warp protocol: lets a client teleport the pointer to a surface-local position
/// (games / remote-desktop style warps).
///
/// `warp_pointer` locates the requesting surface's origin in the global space, adds the requested
/// surface-local offset to get a global position, recomputes what element lies under it, and emits
/// a synthetic motion event so focus and enter/leave follow the warp.
impl PointerWarpHandler for AppState {
    fn warp_pointer(
        &mut self,
        surface: WlSurface,
        _pointer: WlPointer,
        pos: Point<f64, Logical>,
        serial: Serial,
    ) {
        let surface_origin = self.space.elements().find_map(|window| {
            if window.wl_surface().as_deref() == Some(&surface) {
                self.space.element_location(window)
            } else {
                None
            }
        });

        if let Some(origin) = surface_origin {
            let global_pos = origin.to_f64() + pos;
            let time = wayland_time();

            if let Some(pointer) = self.seat.get_pointer() {
                let under = self
                    .space
                    .element_under(global_pos)
                    .map(|(w, loc)| (FocusTarget::Window(w.clone()), loc.to_f64()));

                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: global_pos,
                        serial,
                        time,
                    },
                );
            }
        }
    }
}

/// Translate an output bounding rectangle from Space logical coordinates into the coordinate
/// system of a popup's immediate parent geometry (`bounds.loc - root_loc - parent_offset`), as
/// [`PositionerState::get_unconstrained_geometry`] expects.
fn popup_constraint_target(
    mut bounds: Rectangle<i32, Logical>,
    root_loc: Point<i32, Logical>,
    parent_offset: Point<i32, Logical>,
) -> Rectangle<i32, Logical> {
    bounds.loc.x = bounds
        .loc
        .x
        .saturating_sub(parent_offset.x)
        .saturating_sub(root_loc.x);
    bounds.loc.y = bounds
        .loc
        .y
        .saturating_sub(parent_offset.y)
        .saturating_sub(root_loc.y);
    bounds
}

/// Pick the single output rectangle that should constrain a toplevel popup.
///
/// Constraining against one output rather than the merged bounding box of every output a window
/// touches keeps popups out of off-screen voids between staggered or differently sized displays,
/// and prevents a window's CSD shadow from letting a submenu spill into an adjacent display.
/// Prefers an output that overlaps `window_geo` and contains `anchor_point`, then the output with
/// the largest intersection area with `window_geo`, then any output containing `anchor_point`, and
/// finally `preferred` or the first output.
fn select_popup_output_bounds(
    outputs: &[Rectangle<i32, Logical>],
    anchor_point: Point<i32, Logical>,
    window_geo: Rectangle<i32, Logical>,
    preferred: Option<Rectangle<i32, Logical>>,
) -> Option<Rectangle<i32, Logical>> {
    let overlap_area = |geo: Rectangle<i32, Logical>| -> i64 {
        geo.intersection(window_geo)
            .map_or(0, |r| i64::from(r.size.w) * i64::from(r.size.h))
    };
    if let Some(&geo) = outputs
        .iter()
        .find(|&&geo| geo.contains(anchor_point) && overlap_area(geo) > 0)
    {
        return Some(geo);
    }
    if let Some(geo) = outputs
        .iter()
        .filter_map(|&geo| {
            let area = overlap_area(geo);
            (area > 0).then_some((area, geo))
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, geo)| geo)
    {
        return Some(geo);
    }
    if let Some(&geo) = outputs.iter().find(|geo| geo.contains(anchor_point)) {
        return Some(geo);
    }
    preferred.or_else(|| outputs.first().copied())
}

/// Walk `popup`'s ancestor chain to its root toplevel or layer surface, accumulating the
/// configured location of each intermediate popup relative to its parent.
///
/// Uses each ancestor's pending or latest sent server state rather than `last_acked` alone so a
/// child popup created or repositioned while its parent's configure is still in flight still gets
/// the parent's updated offset.
fn popup_root_and_offset(popup: &PopupSurface) -> Option<(WlSurface, Point<i32, Logical>)> {
    let mut parent = popup.get_parent_surface()?;
    let mut offset: Point<i32, Logical> = (0, 0).into();
    while get_role(&parent) == Some(XDG_POPUP_ROLE) {
        let (loc, next_parent) = with_states(&parent, |states| {
            let Some(data) = states.data_map.get::<XdgPopupSurfaceData>() else {
                return (Point::default(), None);
            };
            let attrs = data.lock().unwrap();
            let loc = attrs
                .server_pending
                .as_ref()
                .map(|s| s.geometry.loc)
                .unwrap_or_else(|| attrs.current_server_state().geometry.loc);
            (loc, attrs.parent.clone())
        });
        offset.x = offset.x.saturating_add(loc.x);
        offset.y = offset.y.saturating_add(loc.y);
        parent = next_parent?;
    }
    Some((parent, offset))
}

impl AppState {
    /// Output bounds and root-surface geometry origin (both in Space logical coordinates) for a
    /// popup whose root surface is `root`: a mapped toplevel window (selecting a single output via
    /// [`select_popup_output_bounds`]) or a mapped layer surface on its owning output.
    fn popup_root_bounds(
        &self,
        root: &WlSurface,
        parent_offset: Point<i32, Logical>,
        anchor_rect: Rectangle<i32, Logical>,
    ) -> Option<(Rectangle<i32, Logical>, Point<i32, Logical>)> {
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().as_deref() == Some(root))
        {
            let window_loc = self.space.element_location(window)?;
            let window_geo = Rectangle::new(window_loc, window.geometry().size);
            let outputs: Vec<Rectangle<i32, Logical>> = self
                .output_nodes
                .iter()
                .filter(|n| n.owner.is_none())
                .filter_map(OutputNode::logical_geometry)
                .collect();
            let preferred = self
                .node_idx_for_id(self.screen_id_of(window_output_id(window)))
                .and_then(|i| self.output_nodes[i].logical_geometry())
                .or_else(|| {
                    self.output_nodes
                        .first()
                        .and_then(OutputNode::logical_geometry)
                });
            let anchor_point = Point::from((
                window_loc
                    .x
                    .saturating_add(parent_offset.x)
                    .saturating_add(anchor_rect.loc.x)
                    .saturating_add(anchor_rect.size.w / 2),
                window_loc
                    .y
                    .saturating_add(parent_offset.y)
                    .saturating_add(anchor_rect.loc.y)
                    .saturating_add(anchor_rect.size.h / 2),
            ));
            let bounds = select_popup_output_bounds(&outputs, anchor_point, window_geo, preferred)?;
            return Some((bounds, window_loc));
        }
        self.output_nodes
            .iter()
            .filter(|n| n.owner.is_none())
            .find_map(|node| {
                let map = layer_map_for_output(&node.output);
                let layer = map.layer_for_surface(root, WindowSurfaceType::TOPLEVEL)?;
                let output_geo = node.logical_geometry()?;
                let layer_geo = map.layer_geometry(layer)?;
                let root_loc = Point::from((
                    output_geo.loc.x.saturating_add(layer_geo.loc.x),
                    output_geo.loc.y.saturating_add(layer_geo.loc.y),
                ));
                Some((output_geo, root_loc))
            })
    }

    /// Constrain `popup`'s pending geometry against the output bounds of its root window or layer
    /// surface using its positioner's `flip`, `slide`, and `resize` adjustments.
    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Some((root, parent_offset)) = popup_root_and_offset(popup) else {
            return;
        };
        let anchor_rect = popup.with_pending_state(|state| state.positioner.anchor_rect);
        let Some((bounds, root_loc)) = self.popup_root_bounds(&root, parent_offset, anchor_rect)
        else {
            return;
        };
        let target = popup_constraint_target(bounds, root_loc, parent_offset);
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// Constrain a newly parented popup, track it in `PopupManager` once, and send its initial
    /// configure. Ignores duplicate calls for an already-tracked popup.
    fn register_new_popup(&mut self, popup: PopupSurface) {
        if self.popups.find_popup(popup.wl_surface()).is_some() {
            return;
        }
        if popup_too_deep(&popup) {
            popup.wl_surface().post_error(
                xdg_wm_base::Error::InvalidPopupParent,
                format!("popups nested past {MAX_POPUP_DEPTH}"),
            );
            return;
        }
        self.unconstrain_popup(&popup);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(popup.clone())) {
            eprintln!("[Wayland] Failed to track popup: {err:?}");
        }
        let _ = popup.send_configure();
    }
}

/// xdg-shell protocol: toplevel and popup lifecycle.
impl XdgShellHandler for AppState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell_state
    }
    /// A new toplevel appears: wrap it in a `Window`, queue it for mapping, and register a
    /// foreign-toplevel handle (seeded with title / app-id) stored on the surface for later updates.
    /// The window is pinned to the pointer's output HERE — the first commit can't be relied on
    /// for that, because a decoration-negotiating client (foot) has its initial configure sent
    /// by `new_decoration` before it ever commits, skipping the pre-configure commit branch.
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let target_id = self.pointer_display();
        let window = Window::new_wayland_window(surface.clone());
        window
            .user_data()
            .insert_if_missing_threadsafe(|| WindowMeta {
                id: NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed),
                output: AtomicU32::new(target_id),
                placed: AtomicBool::new(false),
                parked: AtomicBool::new(false),
            });
        self.pending_windows.push(window);
        // A null buffer about to be committed is the last chance to keep the window's picture
        // for the policy's close effect; the hook reads the pending state before it applies.
        smithay::wayland::compositor::add_pre_commit_hook::<AppState, _>(
            surface.wl_surface(),
            |state, _, surface| {
                let removing = with_states(surface, |states| {
                    matches!(
                        states
                            .cached_state
                            .get::<smithay::wayland::compositor::SurfaceAttributes>()
                            .pending()
                            .buffer,
                        Some(smithay::wayland::compositor::BufferAssignment::Removed)
                    )
                });
                if !removing {
                    return;
                }
                let window = state
                    .space
                    .elements()
                    .find(|w| w.toplevel().is_some_and(|t| t.wl_surface() == surface))
                    .cloned();
                if let Some(window) = window {
                    crate::wayland::wm::snapshot(state, &window);
                }
            },
        );
        let (title, app_id) = with_states(surface.wl_surface(), |states| {
            let attributes = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            (attributes.title.clone(), attributes.app_id.clone())
        });

        let handle = self
            .foreign_toplevel_list
            .new_toplevel::<AppState>(title.unwrap_or_default(), app_id.unwrap_or_default());

        with_states(surface.wl_surface(), |states| {
            let slot = states
                .data_map
                .get_or_insert_threadsafe(ListedToplevel::default);
            *slot.0.lock().unwrap() = Some(handle);
        });
    }
    /// Register a new popup (menu, tooltip, combo-box list) with the `PopupManager`, constrain
    /// its positioner against the display bounds of its root window or layer surface, and send
    /// the initial configure xdg-shell requires before the client is allowed to draw it.
    ///
    /// A popup created without a parent (as `wlr-layer-shell` clients do before calling
    /// `zwlr_layer_surface_v1.get_popup`) is deferred until [`WlrLayerShellHandler::new_popup`]
    /// attaches its layer-surface parent, so its initial configure carries constrained bounds.
    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        if surface.get_parent_surface().is_none() {
            return;
        }
        self.register_new_popup(surface);
    }
    /// Popup grab: find the popup's root surface and its window or layer surface, then install a
    /// popup grab so dismissal and pointer routing behave correctly.
    fn grab(
        &mut self,
        surface: PopupSurface,
        _seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        serial: Serial,
    ) {
        let kind = PopupKind::Xdg(surface);
        let Ok(root_surface) = smithay::desktop::find_popup_root_surface(&kind) else {
            return;
        };
        let root = self
            .space
            .elements()
            .find(|w| w.wl_surface().as_deref() == Some(&root_surface))
            .cloned()
            .map(FocusTarget::Window)
            .or_else(|| {
                self.output_nodes.iter().find_map(|node| {
                    layer_map_for_output(&node.output)
                        .layer_for_surface(&root_surface, WindowSurfaceType::TOPLEVEL)
                        .cloned()
                        .map(FocusTarget::LayerSurface)
                })
            });
        if let Some(root) = root {
            let _ = self.popups.grab_popup(root, kind, &self.seat, serial);
        }
    }
    /// Apply a client's new positioner (e.g. a submenu moving or flipping sides to stay
    /// on-screen), constrain it against the display bounds, and echo the reposition token with a
    /// configure event.
    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }
    /// Client fullscreen request: always granted at the compositor's forced-fullscreen
    /// geometry (the CURRENT logical size), so the toggle gets a definite answer. A request
    /// naming an output moves the window there, which is how a nested compositor puts each
    /// of its screens on a monitor of its choosing.
    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
    ) {
        if crate::wayland::wm::active(self) {
            let output_id = output.as_ref().and_then(|wlo| {
                self.output_nodes
                    .iter()
                    .find(|n| n.output.owns(wlo))
                    .map(|n| n.id)
            });
            if let Some(id) = self.id_of_toplevel(&surface) {
                crate::wayland::wm::request(self, id, crate::wm::Request::Fullscreen(output_id));
            }
            return;
        }
        if let Some(id) = output.as_ref().and_then(|wlo| {
            self.output_nodes
                .iter()
                .find(|n| n.output.owns(wlo))
                .map(|n| n.id)
        }) {
            let mapped = self
                .space
                .elements()
                .find(|w| w.toplevel().map(|tl| *tl == surface).unwrap_or(false))
                .cloned();
            if let Some(window) = mapped {
                if self.place_window_on_output(&window, id) {
                    return;
                }
            } else if let Some(meta) = self
                .pending_windows
                .iter()
                .find(|w| w.toplevel().map(|tl| *tl == surface).unwrap_or(false))
                .and_then(window_meta)
            {
                // Still waiting for its first buffer: record the output instead of mapping
                // it, so nothing renders or hit-tests before the client has drawn. The
                // configure below then carries that output's geometry.
                meta.output.store(id, Ordering::Relaxed);
                meta.placed.store(true, Ordering::Relaxed);
            }
        }
        self.send_forced_fullscreen_configure(&surface);
    }
    /// Client unfullscreen request: the forced-fullscreen policy stands, but the client
    /// still receives an explicit configure at the current geometry (the Smithay default sends
    /// NOTHING here, leaving the app waiting on a toggle that never answers).
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.id_of_toplevel(&surface)
            && crate::wayland::wm::request(self, id, crate::wm::Request::Unfullscreen)
        {
            return;
        }
        self.send_forced_fullscreen_configure(&surface);
    }
    /// Maximize request: the policy's where one is installed, else the forced-fullscreen
    /// configure (same geometry).
    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.id_of_toplevel(&surface)
            && crate::wayland::wm::request(self, id, crate::wm::Request::Maximize)
        {
            return;
        }
        self.send_forced_fullscreen_configure(&surface);
    }
    /// Unmaximize request: the policy's, else an explicit current-geometry configure.
    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.id_of_toplevel(&surface)
            && crate::wayland::wm::request(self, id, crate::wm::Request::Unmaximize)
        {
            return;
        }
        self.send_forced_fullscreen_configure(&surface);
    }
    /// Minimize request: the policy's; without one every window stays as it is.
    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.id_of_toplevel(&surface) {
            crate::wayland::wm::request(self, id, crate::wm::Request::Minimize);
        }
    }
    /// An interactive move the client started from a button it holds: the policy's drag.
    fn move_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _serial: Serial,
    ) {
        if let Some(id) = self.id_of_toplevel(&surface) {
            crate::wayland::wm::request(self, id, crate::wm::Request::Move);
        }
    }
    /// An interactive resize the client started: the policy's drag on the named edge.
    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _serial: Serial,
        edges: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
    ) {
        if let Some(id) = self.id_of_toplevel(&surface) {
            let edge = crate::wm::ResizeEdge::from_xdg(edges as u32);
            crate::wayland::wm::request(self, id, crate::wm::Request::Resize(edge));
        }
    }
    /// The client asks for its window menu: the policy's, at the point in the window.
    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        _seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
        _serial: Serial,
        location: Point<i32, Logical>,
    ) {
        if let Some(id) = self.id_of_toplevel(&surface) {
            crate::wayland::wm::request(
                self,
                id,
                crate::wm::Request::ShowMenu {
                    x: location.x,
                    y: location.y,
                },
            );
        }
    }
    /// The title changed: the policy's frame and the taskbars follow.
    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_of_toplevel(&surface) {
            crate::wayland::wm::window_changed(self, &window);
            if let Some(id) = window_meta(&window).map(|m| m.id) {
                crate::wayland::foreign_toplevel::update(self, id);
            }
        }
    }
    /// The app id changed: the policy's frame icon and the taskbars follow.
    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_of_toplevel(&surface) {
            crate::wayland::wm::window_changed(self, &window);
            if let Some(id) = window_meta(&window).map(|m| m.id) {
                crate::wayland::foreign_toplevel::update(self, id);
            }
        }
    }
    /// The parent changed: the policy stacks and places the dialog over it.
    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_of_toplevel(&surface) {
            crate::wayland::wm::window_changed(self, &window);
        }
    }
    /// A toplevel closed: drop it from the pending-window queue so a window that never
    /// finished mapping can't linger there, unmap it from the space at once so `list_windows`
    /// and hit-testing never see a husk (the periodic `space.refresh` would only reap it
    /// later), and remove its foreign-toplevel handle so taskbar-style clients stop listing a
    /// window that is gone.
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // The window's id is read before it leaves the space and the pending list, which is
        // where it is found.
        let id = self
            .wm
            .as_ref()
            .and_then(|wm| {
                wm.hidden
                    .iter()
                    .find(|(_, w)| w.toplevel().is_some_and(|t| *t == surface))
                    .map(|(id, _)| *id)
            })
            .or_else(|| {
                self.space
                    .elements()
                    .chain(self.pending_windows.iter())
                    .find(|w| w.toplevel().is_some_and(|t| *t == surface))
                    .and_then(|w| window_meta(w).map(|m| m.id))
            });
        if let Some(idx) = self
            .pending_windows
            .iter()
            .position(|w| w.toplevel().map(|t| *t == surface).unwrap_or(false))
        {
            self.pending_windows.remove(idx);
        }
        let mapped = self
            .space
            .elements()
            .find(|w| w.toplevel().map(|t| *t == surface).unwrap_or(false))
            .cloned();
        if let Some(window) = mapped {
            crate::wayland::wm::snapshot(self, &window);
            self.space.unmap_elem(&window);
            self.refocus_keyboard();
            self.refocus_pointer();
        }
        if let Some(handle) = with_states(surface.wl_surface(), |states| {
            let slot = states.data_map.get::<ListedToplevel>()?;
            slot.0.lock().unwrap().take()
        }) {
            self.foreign_toplevel_list.remove_toplevel(&handle);
        }
        if let Some(id) = id {
            crate::wayland::foreign_toplevel::remove(self, id);
            crate::wayland::wm::window_removed(self, id);
        }
    }
}

/// The text of a client's keymap, which the protocol hands over NUL-terminated. libxkbcommon
/// before 1.6 takes a NUL in the text for a syntax error.
fn keymap_text(mut bytes: Vec<u8>) -> Option<String> {
    if let Some(end) = bytes.iter().position(|&b| b == 0) {
        bytes.truncate(end);
    }
    String::from_utf8(bytes).ok()
}

/// In-house `zwp_virtual_keyboard_v1` implementation. Smithay's manager swaps the
/// client-visible seat keymap to the virtual keyboard's keymap on every VK event and never
/// restores it, leaving every client holding a foreign keymap (and killing the compositor's
/// overlay keycodes) after any VK use. Here VK key events are TRANSLATED instead: each keycode
/// resolves to its level-0 keysym under the VK client's own uploaded keymap, maps onto the seat
/// keymap (overlay-binding on demand, batched at keymap upload), and injects through the seat's
/// regular input path — the seat keymap identity never changes and modifier/pressed-key state
/// stays coherent with server-side injection. VK `modifiers` requests are ignored: applying a
/// foreign modifier mask would corrupt the seat's own tracked state, and the supported VK
/// client (selkies' wayland_typer) binds every keysym at level 0 and never sends them.
pub struct PfVirtualKeyboard {
    inner: Mutex<PfVkState>,
}

#[derive(Default)]
struct PfVkState {
    /// Level-0 keysym per xkb keycode of the client's uploaded keymap.
    syms: Option<std::collections::HashMap<u32, u32>>,
    /// VK xkb keycode -> injected seat keycode, so a release always matches its press even
    /// across policy rebinds.
    pressed: std::collections::HashMap<u32, u32>,
}

impl GlobalDispatch<ZwpVirtualKeyboardManagerV1, ()> for AppState {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwpVirtualKeyboardManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for AppState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZwpVirtualKeyboardManagerV1,
        request: zwp_virtual_keyboard_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_virtual_keyboard_manager_v1::Request::CreateVirtualKeyboard { seat: _, id } =
            request
        {
            data_init.init(
                id,
                PfVirtualKeyboard {
                    inner: Mutex::new(PfVkState::default()),
                },
            );
        }
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, PfVirtualKeyboard> for AppState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        data: &PfVirtualKeyboard,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use smithay::input::keyboard::xkb;
        match request {
            zwp_virtual_keyboard_v1::Request::Keymap { format, fd, size } => {
                if format != 1 {
                    return;
                }
                // The size is the client's word, and so is the file, which it can cut at any
                // time: a mapping of it would fault this thread. A keymap is tens of kilobytes.
                const MAX_KEYMAP_BYTES: u64 = 4 << 20;
                let file = std::fs::File::from(fd);
                let length = file.metadata().map(|m| m.len()).unwrap_or(0);
                if size == 0 || u64::from(size) > length || u64::from(size) > MAX_KEYMAP_BYTES {
                    eprintln!(
                        "[Wayland] virtual-keyboard keymap of {size} bytes in a {length}-byte file; ignoring."
                    );
                    return;
                }
                let mut text = vec![0u8; size as usize];
                let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                let keymap = std::os::unix::fs::FileExt::read_exact_at(&file, &mut text, 0)
                    .ok()
                    .and_then(|()| keymap_text(text))
                    .and_then(|text| {
                        xkb::Keymap::new_from_string(
                            &ctx,
                            text,
                            xkb::KEYMAP_FORMAT_TEXT_V1,
                            xkb::KEYMAP_COMPILE_NO_FLAGS,
                        )
                    });
                let Some(keymap) = keymap else {
                    eprintln!("[Wayland] virtual-keyboard keymap failed to compile; ignoring.");
                    return;
                };
                let syms = crate::wayland::keymap::level0_syms(&keymap);
                // Pre-bind everything this keymap can type that the seat cannot, in ONE
                // seat keymap swap, so the following key events bind nothing.
                let missing: Vec<u32> = syms
                    .values()
                    .copied()
                    .filter(|&s| !state.keymap_policy.resolves_plain(s))
                    .collect();
                if !missing.is_empty() {
                    let _ = state.bind_keysyms_plain(&missing);
                }
                data.inner.lock().unwrap().syms = Some(syms);
            }
            zwp_virtual_keyboard_v1::Request::Key {
                time: _,
                key,
                state: key_state,
            } => {
                let mut vk = data.inner.lock().unwrap();
                if vk.syms.is_none() {
                    drop(vk);
                    resource.post_error(
                        zwp_virtual_keyboard_v1::Error::NoKeymap,
                        "`key` sent before keymap.",
                    );
                    return;
                }
                let vk_kc = key.wrapping_add(8);
                let seat_kc = if key_state == 1 {
                    let sym = vk.syms.as_ref().and_then(|m| m.get(&vk_kc)).copied();
                    // Translate through the seat keymap; an untranslatable keycode
                    // passes through raw (base sections of both keymaps agree for
                    // ordinary pc keycodes).
                    let kc = match sym {
                        Some(sym) => {
                            let bound = state.bind_keysyms_plain(&[sym])[0];
                            if bound != 0 { bound } else { vk_kc }
                        }
                        None => vk_kc,
                    };
                    vk.pressed.insert(vk_kc, kc);
                    kc
                } else {
                    vk.pressed.remove(&vk_kc).unwrap_or(vk_kc)
                };
                drop(vk);
                let pressed = key_state == 1;
                if let Some(keyboard) = state.seat.get_keyboard() {
                    let serial = next_serial();
                    let time = wayland_time();
                    keyboard.input(
                        state,
                        smithay::backend::input::Keycode::new(seat_kc),
                        if pressed {
                            smithay::backend::input::KeyState::Pressed
                        } else {
                            smithay::backend::input::KeyState::Released
                        },
                        serial,
                        time,
                        |_, _, _| smithay::input::keyboard::FilterResult::<()>::Forward,
                    );
                }
            }
            zwp_virtual_keyboard_v1::Request::Modifiers { .. } => {}
            zwp_virtual_keyboard_v1::Request::Destroy => {}
            _ => {}
        }
    }

    /// Release every seat key this virtual keyboard still holds, so a VK client that
    /// disconnects mid-press cannot leave keys logically stuck.
    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ZwpVirtualKeyboardV1,
        data: &PfVirtualKeyboard,
    ) {
        let held: Vec<u32> = data
            .inner
            .lock()
            .unwrap()
            .pressed
            .drain()
            .map(|(_, kc)| kc)
            .collect();
        if held.is_empty() {
            return;
        }
        if let Some(keyboard) = state.seat.get_keyboard() {
            for kc in held {
                let serial = next_serial();
                let time = wayland_time();
                keyboard.input(
                    state,
                    smithay::backend::input::Keycode::new(kc),
                    smithay::backend::input::KeyState::Released,
                    serial,
                    time,
                    |_, _, _| smithay::input::keyboard::FilterResult::<()>::Forward,
                );
            }
        }
    }
}

/// Per-client data attached to every Wayland client connection; holds the compositor's
/// per-client surface state.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Whether the client is a nested KWin, read when the pointer is first over it.
    nested_kwin: std::sync::OnceLock<bool>,
}

/// Whether a process name as `/proc/<pid>/comm` has it is KWin's Wayland compositor, also behind
/// the wrapper NixOS puts around it (`.kwin_wayland-wrapped`, cut to 15 bytes).
fn names_kwin(comm: &str) -> bool {
    matches!(comm.trim_end(), "kwin_wayland" | ".kwin_wayland-w")
}

/// Client lifecycle hooks; connect and disconnect need no bookkeeping here.
impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

delegate_dispatch2!(AppState);

/// Row stride (bytes) of a tightly-mapped RGBA8 GPU readback, derived from the mapping
/// length rather than assuming `width*4`.
///
/// Dividing the buffer length by the height recovers a padded stride, so a padded readback cannot
/// skew the cursor image; the result never drops below one full `width*4` row, and a zero height
/// short-circuits to one row to avoid dividing by zero.
pub(crate) fn rgba_readback_stride(buf_len: usize, height: usize, width: usize) -> usize {
    let row = width.saturating_mul(4);
    if height == 0 {
        return row;
    }
    (buf_len / height).max(row)
}

/// Which processes are taken for a nested KWin.
#[cfg(test)]
mod nested_kwin_tests {
    use super::names_kwin;

    #[test]
    fn a_nested_kwin_is_known_by_its_whole_process_name() {
        assert!(names_kwin("kwin_wayland\n"));
        assert!(names_kwin(".kwin_wayland-w\n"));
        for other in ["", "kwin_x11\n", "kwin_wayland_wr\n", "firefox\n"] {
            assert!(!names_kwin(other), "{other:?}");
        }
    }
}

#[cfg(test)]
mod stride_tests {
    use super::rgba_readback_stride;

    /// A tightly-packed readback yields exactly `width*4` stride.
    #[test]
    fn packed_readback_is_width_times_four() {
        assert_eq!(rgba_readback_stride(64 * 4 * 48, 48, 64), 64 * 4);
        assert_eq!(rgba_readback_stride(3 * 4 * 2, 2, 3), 12);
    }

    /// A padded readback (extra bytes per row) recovers the true padded stride from the
    /// buffer length.
    #[test]
    fn padded_readback_recovers_real_stride() {
        let (w, h, pad) = (3usize, 2usize, 4usize);
        let stride = w * 4 + pad;
        assert_eq!(rgba_readback_stride(stride * h, h, w), stride);
    }

    /// Extracting pixels with the recovered stride from a padded buffer reproduces the
    /// written values with no row-to-row skew.
    #[test]
    fn padded_extraction_has_no_skew() {
        let (w, h) = (3usize, 2usize);
        let stride = 16usize;
        let mut buf = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let o = y * stride + x * 4;
                buf[o] = x as u8 + 1;
                buf[o + 1] = y as u8 + 1;
            }
        }
        let s = rgba_readback_stride(buf.len(), h, w);
        assert_eq!(s, stride);
        for y in 0..h {
            for x in 0..w {
                let o = y * s + x * 4;
                assert_eq!(buf[o], x as u8 + 1);
                assert_eq!(buf[o + 1], y as u8 + 1);
            }
        }
    }

    /// Zero height returns one full row instead of dividing by zero.
    #[test]
    fn zero_height_no_divide_by_zero() {
        assert_eq!(rgba_readback_stride(0, 0, 10), 40);
    }

    /// A buffer shorter than a single row still reports a full `width*4` row.
    #[test]
    fn truncated_buffer_keeps_full_row() {
        assert_eq!(rgba_readback_stride(10, 5, 64), 64 * 4);
    }
}

#[cfg(test)]
mod keymap_text_tests {
    use super::keymap_text;

    #[test]
    fn a_keymap_ends_before_its_nul() {
        let text = |bytes: &[u8]| keymap_text(bytes.to_vec());
        assert_eq!(text(b"xkb_keymap {};\0").as_deref(), Some("xkb_keymap {};"));
        assert_eq!(
            text(b"xkb_keymap {};\0\0\xff").as_deref(),
            Some("xkb_keymap {};")
        );
        assert_eq!(text(b"xkb_keymap {};").as_deref(), Some("xkb_keymap {};"));
        assert_eq!(text(b"\xff\0"), None);
    }
}

#[cfg(test)]
mod clipboard_flavor_tests {
    use super::{CLIPBOARD_SECRET_HINTS, clipboard_flavors, staged_flavor};

    fn offer(mimes: &[&str]) -> Vec<String> {
        clipboard_flavors(&mimes.iter().map(|m| m.to_string()).collect::<Vec<_>>())
    }

    /// A password manager's copy is read with its hint, whichever spelling it offers.
    #[test]
    fn a_secret_copy_is_read_with_its_hint() {
        for hint in CLIPBOARD_SECRET_HINTS {
            assert_eq!(
                offer(&["TEXT", "text/plain", "text/plain;charset=utf-8", hint]),
                vec!["text/plain;charset=utf-8".to_string(), hint.to_string()]
            );
        }
    }

    /// A hint that reads as nothing is still handed on; any other flavor is left out.
    #[test]
    fn a_hint_that_reads_as_nothing_is_handed_on() {
        for hint in CLIPBOARD_SECRET_HINTS {
            assert_eq!(
                staged_flavor(hint.to_string(), None),
                Some((hint.to_string(), Vec::new()))
            );
        }
        assert_eq!(staged_flavor("text/plain".to_string(), None), None);
    }

    /// An ordinary copy reads as before: the picture alone, or the markup and the text.
    #[test]
    fn an_ordinary_copy_reads_as_before() {
        assert_eq!(offer(&["text/plain", "image/png"]), vec!["image/png"]);
        assert_eq!(
            offer(&["UTF8_STRING", "text/html"]),
            vec!["text/html", "UTF8_STRING"]
        );
    }

    /// A copy offering nothing the bridge reads stages no flavors, like a cleared selection.
    #[test]
    fn an_unreadable_copy_stages_nothing() {
        assert!(offer(&["application/x-private"]).is_empty());
    }
}

#[cfg(test)]
mod pointer_share_tests {
    use super::{PointerAt, PointerShare};
    use std::sync::Arc;

    fn at(x: f64, y: f64, motion: u64) -> PointerAt {
        PointerAt {
            x,
            y,
            scale: 1.5,
            motion,
        }
    }

    /// Nothing reads as a position before the compositor's first pass, and a pass's fields
    /// read back together, at the precision a pixel position needs.
    #[test]
    fn a_published_position_reads_back_whole() {
        let share = PointerShare::default();
        assert_eq!(share.read(), None);
        share.publish(at(1920.5, 33.25, 7));
        assert_eq!(share.read(), Some(at(1920.5, 33.25, 7)));
        share.publish(at(-12.0, 7679.75, 9));
        assert_eq!(share.read(), Some(at(-12.0, 7679.75, 9)));
    }

    /// A reader racing the writer never sees one pass's position with another's motion
    /// number: every pass writes a position derived from its number.
    #[test]
    fn a_read_racing_the_writer_is_one_pass() {
        let share = Arc::new(PointerShare::default());
        let writer = {
            let share = share.clone();
            std::thread::spawn(move || {
                for n in 1..200_000u64 {
                    share.publish(at(n as f64, (n % 4096) as f64, n));
                }
            })
        };
        let mut seen = 0;
        while !writer.is_finished() || seen == 0 {
            if let Some(p) = share.read() {
                assert_eq!(p.x, f64::from(p.motion as f32));
                assert_eq!(p.y, (p.motion % 4096) as f64);
                seen += 1;
            }
        }
        writer.join().unwrap();
    }
}

#[cfg(test)]
mod popup_constraint_tests {
    use super::{popup_constraint_target, select_popup_output_bounds};
    use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_positioner::{
        Anchor, ConstraintAdjustment, Gravity,
    };
    use smithay::utils::{Logical, Point, Rectangle};
    use smithay::wayland::shell::xdg::PositionerState;

    fn submenu_positioner(
        anchor_rect: Rectangle<i32, Logical>,
        rect_size: (i32, i32),
        adjustments: ConstraintAdjustment,
    ) -> PositionerState {
        PositionerState {
            rect_size: rect_size.into(),
            anchor_rect,
            anchor_edges: Anchor::TopRight,
            gravity: Gravity::BottomRight,
            constraint_adjustment: adjustments,
            offset: (0, 0).into(),
            reactive: false,
            parent_size: None,
            parent_configure: None,
        }
    }

    /// A submenu opened from a menu near the right edge of a maximized window flips to the left
    /// side of its parent menu so it stays inside the display bounds.
    #[test]
    fn nested_submenu_near_right_edge_flips_left_inside_display() {
        let display = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let window_loc: Point<i32, Logical> = (0, 0).into();
        // Parent 3-dot menu sits at (1612, 48) with width 300 (right edge 1912).
        let parent_menu_offset: Point<i32, Logical> = (1612, 48).into();
        let target = popup_constraint_target(display, window_loc, parent_menu_offset);

        let pos = submenu_positioner(
            Rectangle::new((0, 160).into(), (300, 32).into()),
            (260, 400),
            ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideY,
        );
        // Without unconstraining, the submenu extends past 1920 (1612 + 300 + 260 = 2172).
        let raw = pos.get_geometry();
        assert_eq!(raw.loc, (300, 160).into());

        let constrained = pos.get_unconstrained_geometry(target);
        assert_eq!(
            constrained,
            Rectangle::new((-260, 160).into(), (260, 400).into()),
            "submenu flips to the left of the parent menu instead of extending off-screen"
        );
        let screen_x = window_loc.x + parent_menu_offset.x + constrained.loc.x;
        assert!(screen_x >= 0 && screen_x + constrained.size.w <= 1920);
    }

    /// A submenu opened from a non-maximized window placed near the right and bottom edges flips
    /// horizontally and slides vertically within that output's bounds.
    #[test]
    fn popup_on_offset_window_respects_window_location_and_bottom_edge() {
        let display = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let window_loc: Point<i32, Logical> = (2640, 180).into();
        let parent_menu_offset: Point<i32, Logical> = (900, 500).into();
        let target = popup_constraint_target(display, window_loc, parent_menu_offset);

        let pos = submenu_positioner(
            Rectangle::new((0, 150).into(), (280, 32).into()),
            (260, 350),
            ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideY,
        );
        let constrained = pos.get_unconstrained_geometry(target);
        let screen_x = window_loc.x + parent_menu_offset.x + constrained.loc.x;
        let screen_y = window_loc.y + parent_menu_offset.y + constrained.loc.y;
        assert_eq!(constrained.loc.x, -260);
        assert!(screen_x >= 1920 && screen_x + constrained.size.w <= 3840);
        assert!(screen_y >= 0 && screen_y + constrained.size.h <= 1080);
    }

    /// A submenu with plenty of room on the right keeps its requested right-hand placement.
    #[test]
    fn submenu_with_room_keeps_requested_side() {
        let display = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let target = popup_constraint_target(display, (100, 100).into(), (200, 48).into());
        let pos = submenu_positioner(
            Rectangle::new((0, 100).into(), (240, 32).into()),
            (220, 300),
            ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideY,
        );
        assert_eq!(
            pos.get_unconstrained_geometry(target),
            Rectangle::new((240, 100).into(), (220, 300).into())
        );
    }

    /// Differently sized side-by-side outputs constrain a popup to the output holding its anchor
    /// rather than a merged bounding box that includes an off-screen void below the shorter display.
    #[test]
    fn staggered_outputs_constrain_to_anchor_output_without_dead_zone() {
        let left = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::new((1920, 0).into(), (1280, 720).into());
        let window_geo = Rectangle::new((1600, 0).into(), (1500, 720).into());
        let anchor_point: Point<i32, Logical> = (2900, 600).into();

        let bounds =
            select_popup_output_bounds(&[left, right], anchor_point, window_geo, Some(left))
                .expect("should pick the right output");
        assert_eq!(bounds, right);

        let target = popup_constraint_target(bounds, window_geo.loc, (1200, 480).into());
        let pos = submenu_positioner(
            Rectangle::new((0, 100).into(), (280, 32).into()),
            (240, 300),
            ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideY,
        );
        let constrained = pos.get_unconstrained_geometry(target);
        let screen_y = window_geo.loc.y + 480 + constrained.loc.y;
        assert!(
            screen_y >= 0 && screen_y + constrained.size.h <= 720,
            "popup stays inside the 720px-tall right output instead of extending into the void"
        );
    }

    /// A window contained strictly on the left output keeps its popups on that output even when an
    /// anchor sits flush on the seam between two side-by-side displays.
    #[test]
    fn adjacent_output_does_not_leak_popup_from_single_output_window() {
        let left = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let window_geo = Rectangle::new((0, 0).into(), (1920, 1080).into());
        // Zero-width anchor flush at x = 1920 falls inside right.contains(), but window_geo only
        // overlaps left.
        let bounds =
            select_popup_output_bounds(&[left, right], (1920, 200).into(), window_geo, Some(left))
                .expect("should pick the window's output");
        assert_eq!(bounds, left);
    }

    /// A window spanning two outputs constrains each popup to whichever output holds its anchor.
    #[test]
    fn spanning_window_picks_output_containing_popup_anchor() {
        let left = Rectangle::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let window_geo = Rectangle::new((960, 100).into(), (1920, 800).into());

        assert_eq!(
            select_popup_output_bounds(&[left, right], (1200, 300).into(), window_geo, Some(left)),
            Some(left)
        );
        assert_eq!(
            select_popup_output_bounds(&[left, right], (2400, 300).into(), window_geo, Some(left)),
            Some(right)
        );
    }

    /// A popup anchored to a layer surface on a non-primary output cancels the output origin and
    /// flips inside that output's bounds.
    #[test]
    fn layer_surface_popup_on_non_primary_output_stays_within_its_output() {
        let output_geo = Rectangle::new((1920, 0).into(), (1280, 800).into());
        let layer_geo = Rectangle::new((0, 0).into(), (1280, 32).into());
        let root_loc = output_geo.loc + layer_geo.loc;
        let target = popup_constraint_target(output_geo, root_loc, (0, 0).into());

        let pos = PositionerState {
            rect_size: (260, 200).into(),
            anchor_rect: Rectangle::new((1200, 0).into(), (80, 32).into()),
            anchor_edges: Anchor::BottomLeft,
            gravity: Gravity::BottomRight,
            constraint_adjustment: ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideX,
            offset: (0, 0).into(),
            reactive: false,
            parent_size: None,
            parent_configure: None,
        };
        let constrained = pos.get_unconstrained_geometry(target);
        let screen_x = root_loc.x + constrained.loc.x;
        assert!(screen_x >= 1920 && screen_x + constrained.size.w <= 3200);
    }

    /// A deeply nested submenu opening leftward near the left display edge flips back right, and
    /// a tall menu near the bottom flips or resizes to stay inside the display height.
    #[test]
    fn deep_submenu_flips_back_right_at_left_edge_and_resizes_vertically() {
        let display = Rectangle::new((0, 0).into(), (800, 600).into());
        let target = popup_constraint_target(display, (0, 0).into(), (120, 420).into());
        let pos = PositionerState {
            rect_size: (220, 500).into(),
            anchor_rect: Rectangle::new((0, 0).into(), (180, 32).into()),
            anchor_edges: Anchor::TopLeft,
            gravity: Gravity::BottomLeft,
            constraint_adjustment: ConstraintAdjustment::FlipX
                | ConstraintAdjustment::SlideY
                | ConstraintAdjustment::ResizeY,
            offset: (0, 0).into(),
            reactive: false,
            parent_size: None,
            parent_configure: None,
        };
        let constrained = pos.get_unconstrained_geometry(target);
        let screen_x = 120 + constrained.loc.x;
        let screen_y = 420 + constrained.loc.y;
        assert!(screen_x >= 0 && screen_x + constrained.size.w <= 800);
        assert!(screen_y >= 0 && screen_y + constrained.size.h <= 600);
    }
}

#[cfg(test)]
mod subsurface_click_grab_tests {
    use super::{FocusTarget, resolve_click_grab_focus, surface_origin_in_tree, unmapped_under};
    use smithay::backend::renderer::utils::on_commit_buffer_handler;
    use smithay::desktop::Window;
    use smithay::reexports::wayland_server::{
        Client, Display, Resource,
        backend::{ClientData, ClientId, DisconnectReason},
        protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
    };
    use smithay::utils::{Logical, Point};
    use smithay::wayland::seat::WaylandFocus;
    use smithay::wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
        },
        shm::{ShmHandler, ShmState},
    };
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{
            wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_subcompositor,
            wl_subsurface, wl_surface,
        },
    };
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    #[derive(Default)]
    struct TestClientData(CompositorClientState);
    impl ClientData for TestClientData {
        fn initialized(&self, _client_id: ClientId) {}
        fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
    }

    struct ServerState {
        compositor: CompositorState,
        shm: ShmState,
        xdg: XdgShellState,
        window: Option<Window>,
        surfaces: Vec<WlSurface>,
    }

    impl CompositorHandler for ServerState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<TestClientData>().unwrap().0
        }
        fn commit(&mut self, surface: &WlSurface) {
            on_commit_buffer_handler::<Self>(surface);
            if !self.surfaces.iter().any(|s| s == surface) {
                self.surfaces.push(surface.clone());
            }
        }
    }
    impl BufferHandler for ServerState {
        fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
    }
    impl ShmHandler for ServerState {
        fn shm_state(&self) -> &ShmState {
            &self.shm
        }
    }
    impl XdgShellHandler for ServerState {
        fn xdg_shell_state(&mut self) -> &mut XdgShellState {
            &mut self.xdg
        }
        fn new_toplevel(&mut self, surface: ToplevelSurface) {
            surface.send_configure();
            self.window = Some(Window::new_wayland_window(surface));
        }
        fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}
        fn grab(
            &mut self,
            _surface: PopupSurface,
            _seat: smithay::reexports::wayland_server::protocol::wl_seat::WlSeat,
            _serial: smithay::utils::Serial,
        ) {
        }
        fn reposition_request(
            &mut self,
            _surface: PopupSurface,
            _positioner: PositionerState,
            _token: u32,
        ) {
        }
    }
    smithay::delegate_dispatch2!(ServerState);

    struct ClientState;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    macro_rules! noop_dispatch {
        ($($ty:ty),* $(,)?) => {
            $(
                impl Dispatch<$ty, ()> for ClientState {
                    fn event(
                        _: &mut Self,
                        _: &$ty,
                        _: <$ty as wayland_client::Proxy>::Event,
                        _: &(),
                        _: &Connection,
                        _: &QueueHandle<Self>,
                    ) {
                    }
                }
            )*
        };
    }
    impl Dispatch<xdg_surface::XdgSurface, ()> for ClientState {
        fn event(
            _: &mut Self,
            proxy: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                proxy.ack_configure(serial);
            }
        }
    }
    noop_dispatch!(
        wl_compositor::WlCompositor,
        wl_subcompositor::WlSubcompositor,
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
        wl_surface::WlSurface,
        wl_subsurface::WlSubsurface,
        xdg_wm_base::XdgWmBase,
        xdg_toplevel::XdgToplevel,
    );

    fn pump(
        display: &mut Display<ServerState>,
        server: &mut ServerState,
        conn: &Connection,
        queue: &mut wayland_client::EventQueue<ClientState>,
        client: &mut ClientState,
    ) {
        conn.flush().unwrap();
        for _ in 0..4 {
            display.dispatch_clients(server).unwrap();
            display.flush_clients().unwrap();
            let _ = conn.prepare_read().and_then(|g| g.read().ok());
            queue.dispatch_pending(client).unwrap();
            conn.flush().unwrap();
        }
    }

    fn make_shm_buffer(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<ClientState>,
        width: i32,
        height: i32,
    ) -> (
        tempfile::NamedTempFile,
        wl_shm_pool::WlShmPool,
        wl_buffer::WlBuffer,
    ) {
        let stride = width * 4;
        let size = (stride * height) as usize;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(&vec![0xffu8; size]).unwrap();
        let pool = shm.create_pool(tmp.as_file().as_fd(), size as i32, qh, ());
        let buffer = pool.create_buffer(0, width, height, stride, wl_shm::Format::Argb8888, qh, ());
        (tmp, pool, buffer)
    }

    /// A grabbed subsurface that moves while the pointer lies outside it receives its live
    /// origin rather than the press-time origin, and unmapping it mid-drag re-anchors the
    /// grab to its owning window.
    #[test]
    fn moving_or_unmapping_a_grabbed_subsurface_keeps_pointer_coordinates_aligned() {
        let mut display: Display<ServerState> = Display::new().unwrap();
        let mut dh = display.handle();
        let compositor = CompositorState::new::<ServerState>(&dh);
        let shm = ShmState::new::<ServerState>(&dh, vec![]);
        let xdg = XdgShellState::new::<ServerState>(&dh);
        let mut server = ServerState {
            compositor,
            shm,
            xdg,
            window: None,
            surfaces: Vec::new(),
        };

        let (server_sock, client_sock) = UnixStream::pair().unwrap();
        server_sock.set_nonblocking(true).unwrap();
        client_sock.set_nonblocking(true).unwrap();
        dh.insert_client(server_sock, Arc::new(TestClientData::default()))
            .unwrap();

        let conn = Connection::from_socket(client_sock).unwrap();
        let (globals, mut queue) = std::thread::scope(|s| {
            let server_handle = s.spawn(|| {
                for _ in 0..20 {
                    let _ = display.dispatch_clients(&mut server);
                    let _ = display.flush_clients();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            let res = registry_queue_init::<ClientState>(&conn).unwrap();
            server_handle.join().unwrap();
            res
        });
        let qh = queue.handle();
        let mut client = ClientState;

        let wl_comp: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ()).unwrap();
        let wl_subcomp: wl_subcompositor::WlSubcompositor = globals.bind(&qh, 1..=1, ()).unwrap();
        let wl_shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
        let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).unwrap();

        let root_c = wl_comp.create_surface(&qh, ());
        let xdg_surf = wm_base.get_xdg_surface(&root_c, &qh, ());
        let _toplevel = xdg_surf.get_toplevel(&qh, ());
        root_c.commit();
        pump(&mut display, &mut server, &conn, &mut queue, &mut client);

        let sub_c = wl_comp.create_surface(&qh, ());
        let subsurface = wl_subcomp.get_subsurface(&sub_c, &root_c, &qh, ());
        subsurface.set_position(100, 100);

        let grandchild_c = wl_comp.create_surface(&qh, ());
        let grandchild_sub = wl_subcomp.get_subsurface(&grandchild_c, &sub_c, &qh, ());
        grandchild_sub.set_position(25, 40);

        let (_f1, _p1, root_buf) = make_shm_buffer(&wl_shm, &qh, 1920, 1080);
        let (_f2, _p2, sub_buf) = make_shm_buffer(&wl_shm, &qh, 400, 200);
        let (_f3, _p3, grand_buf) = make_shm_buffer(&wl_shm, &qh, 50, 50);
        grandchild_c.attach(Some(&grand_buf), 0, 0);
        grandchild_c.commit();
        sub_c.attach(Some(&sub_buf), 0, 0);
        sub_c.commit();
        root_c.attach(Some(&root_buf), 0, 0);
        root_c.commit();

        pump(&mut display, &mut server, &conn, &mut queue, &mut client);

        let window = server.window.clone().expect("toplevel should be created");
        let root_s = window.wl_surface().unwrap().into_owned();
        let root_origin: Point<i32, Logical> = (0, 0).into();
        let others: Vec<WlSurface> = server
            .surfaces
            .iter()
            .filter(|s| s.id() != root_s.id())
            .cloned()
            .collect();
        assert_eq!(others.len(), 2);
        let (sub_s, grand_s) = if surface_origin_in_tree(&root_s, root_origin, &others[0])
            == Some((100, 100).into())
        {
            (others[0].clone(), others[1].clone())
        } else {
            (others[1].clone(), others[0].clone())
        };
        assert_eq!(
            surface_origin_in_tree(&root_s, root_origin, &sub_s),
            Some((100, 100).into())
        );
        assert_eq!(
            surface_origin_in_tree(&root_s, root_origin, &grand_s),
            Some((125, 140).into())
        );

        let owner_target = FocusTarget::Window(window);
        let sub_target = FocusTarget::Subsurface(sub_s.clone(), Box::new(owner_target.clone()));
        let mut grab_focus = Some((sub_target.clone(), (100.0, 100.0).into()));

        subsurface.set_position(0, 2110);
        root_c.commit();
        pump(&mut display, &mut server, &conn, &mut queue, &mut client);

        resolve_click_grab_focus(&mut grab_focus, |target| match target {
            FocusTarget::Window(_) => Some(root_origin.to_f64()),
            FocusTarget::Subsurface(sub, _) => {
                surface_origin_in_tree(&root_s, root_origin, sub).map(Point::to_f64)
            }
            _ => None,
        });

        let (held_target, held_origin) = grab_focus.clone().unwrap();
        assert_eq!(held_target, sub_target);
        assert_eq!(held_origin, (0.0, 2110.0).into());
        let pointer_global: Point<f64, Logical> = (500.0, 400.0).into();
        let sent_local = pointer_global - held_origin;
        assert_eq!(sent_local + Point::from((0.0, 2110.0)), pointer_global);

        sub_c.attach(None, 0, 0);
        sub_c.commit();
        root_c.commit();
        pump(&mut display, &mut server, &conn, &mut queue, &mut client);

        assert_eq!(surface_origin_in_tree(&root_s, root_origin, &sub_s), None);
        assert!(unmapped_under(&sub_s, &sub_s));
        assert!(unmapped_under(&grand_s, &sub_s));
        assert!(!unmapped_under(&grand_s, &root_s));
        assert!(!unmapped_under(&root_s, &sub_s));

        resolve_click_grab_focus(&mut grab_focus, |target| match target {
            FocusTarget::Window(_) => Some(root_origin.to_f64()),
            FocusTarget::Subsurface(sub, _) => {
                surface_origin_in_tree(&root_s, root_origin, sub).map(Point::to_f64)
            }
            _ => None,
        });
        assert_eq!(grab_focus, Some((owner_target, (0.0, 0.0).into())));
    }
}
