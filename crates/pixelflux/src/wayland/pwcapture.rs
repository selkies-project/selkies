/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PipeWire consumer for a portal monitor stream: one `Video/Input` stream per host output on
//! the connection the portal opened, delivering the compositor's frames to the host-capture
//! consumer as [`HostFrame`]s.
//!
//! The compositor allocates and fills the buffers, so a frame is never copied here: a dmabuf
//! buffer becomes a `Dmabuf` the encoder imports in place (built once per buffer from
//! duplicated fds, so the encoder's import cache keeps hitting), a memfd buffer is mapped once
//! and read in place by the CPU path. A buffer stays dequeued from the moment its frame is
//! published until the consumer releases it, which is the same slot discipline the Wayland
//! capture threads follow, so the retained frame an IDR re-encodes is still the compositor's
//! memory. Frames are handed on from the stream's own thread the instant `process` runs, and
//! the format offered to the compositor asks it to send at most the capture's rate, so nothing
//! is captured only to be dropped and nothing waits for a timer.
//!
//! Format negotiation follows the modifier convention consumers and compositors agree on: each
//! importable `(fourcc, modifiers)` pair the encoder's EGL display reported is one format entry
//! with a mandatory, non-fixating modifier choice, followed by plain entries the compositor
//! answers with memfd buffers; the compositor picks, and the fixated format decides whether
//! dmabuf or memfd buffers are requested. Cursor metadata is requested so a metadata-mode
//! session delivers the host's real cursor sprite to the cursor callback, and damage metadata
//! so unchanged stripes are recognized.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::utils::{Physical, Rectangle};

use crate::pipewire::*;
use crate::wayland::cursor::{CursorJob, CursorSender};
use crate::wayland::host::{CursorSprite, FrameSink, HostCpuFrame, HostFrame, trace};

const FOURCC_XR24: u32 = 0x3432_5258;
const FOURCC_AR24: u32 = 0x3432_5241;
const FOURCC_XB24: u32 = 0x3432_4258;
const FOURCC_AB24: u32 = 0x3432_4241;
const MAX_DAMAGE_REGIONS: u32 = 16;
/// The largest cursor sprite edge the cursor meta is asked to hold. A compositor offers that
/// meta at one fixed size (Mutter 384x384, KWin 256x256), and PipeWire leaves it off the
/// buffers, with every sprite, unless the size falls inside the range asked for.
const MAX_CURSOR_EDGE: u32 = 1024;

/// The SPA pixel formats a consumer of BGRA-order pixels takes, best first, with the DRM fourcc
/// each corresponds to (SPA names byte order, DRM names the little-endian word).
const SHM_FORMATS: [(u32, u32); 4] = [
    (SPA_VIDEO_FORMAT_BGRX, FOURCC_XR24),
    (SPA_VIDEO_FORMAT_BGRA, FOURCC_AR24),
    (SPA_VIDEO_FORMAT_RGBX, FOURCC_XB24),
    (SPA_VIDEO_FORMAT_RGBA, FOURCC_AB24),
];

fn spa_to_fourcc(spa: u32) -> Option<u32> {
    SHM_FORMATS.iter().find(|(s, _)| *s == spa).map(|(_, f)| *f)
}

/// The wl_shm-style code `HostCpuFrame` converts by: 0/1 for the ARGB/XRGB words, DRM fourcc
/// for the rest.
fn shm_code(fourcc: u32) -> u32 {
    match fourcc {
        FOURCC_AR24 => 0,
        FOURCC_XR24 => 1,
        other => other,
    }
}

/// One PipeWire connection, shared by every stream of a portal session.
pub struct PwCore {
    api: Api,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
}

unsafe impl Send for PwCore {}
unsafe impl Sync for PwCore {}

impl PwCore {
    /// Connect on the fd the portal handed out (PipeWire owns and closes it).
    pub fn connect(fd: OwnedFd) -> Result<Arc<Self>, String> {
        let api = *api()?;
        unsafe {
            let thread_loop = (api.thread_loop_new)(c"pixelflux-portal-pw".as_ptr(), ptr::null());
            if thread_loop.is_null() {
                return Err("pw_thread_loop_new failed".into());
            }
            let mut this = PwCore {
                api,
                thread_loop,
                context: ptr::null_mut(),
                core: ptr::null_mut(),
            };
            this.context =
                (api.context_new)((api.thread_loop_get_loop)(thread_loop), ptr::null_mut(), 0);
            if this.context.is_null() {
                return Err("pw_context_new failed".into());
            }
            if (api.thread_loop_start)(thread_loop) < 0 {
                return Err("pw_thread_loop_start failed".into());
            }
            (api.thread_loop_lock)(thread_loop);
            this.core = (api.context_connect_fd)(
                this.context,
                std::os::fd::IntoRawFd::into_raw_fd(fd),
                ptr::null_mut(),
                0,
            );
            (api.thread_loop_unlock)(thread_loop);
            if this.core.is_null() {
                return Err("pw_context_connect_fd failed".into());
            }
            Ok(Arc::new(this))
        }
    }

    /// Run `f` with the loop locked, which every stream call from outside the loop needs.
    fn locked<R>(&self, f: impl FnOnce() -> R) -> R {
        unsafe { (self.api.thread_loop_lock)(self.thread_loop) };
        let r = f();
        unsafe { (self.api.thread_loop_unlock)(self.thread_loop) };
        r
    }
}

impl Drop for PwCore {
    fn drop(&mut self) {
        unsafe {
            (self.api.thread_loop_lock)(self.thread_loop);
            if !self.core.is_null() {
                (self.api.core_disconnect)(self.core);
            }
            (self.api.thread_loop_unlock)(self.thread_loop);
            (self.api.thread_loop_stop)(self.thread_loop);
            if !self.context.is_null() {
                (self.api.context_destroy)(self.context);
            }
            (self.api.thread_loop_destroy)(self.thread_loop);
        }
    }
}

/// Whether a PipeWire daemon currently accepts a client connection. A lost portal session waits
/// for this before asking the portal for a new session, so a restore token is not spent while
/// PipeWire is still restarting.
pub fn daemon_reachable() -> bool {
    let Ok(api) = crate::pipewire::api() else {
        return false;
    };
    unsafe {
        let thread_loop = (api.thread_loop_new)(c"pixelflux-portal-probe".as_ptr(), ptr::null());
        if thread_loop.is_null() {
            return false;
        }
        let context =
            (api.context_new)((api.thread_loop_get_loop)(thread_loop), ptr::null_mut(), 0);
        if context.is_null() {
            (api.thread_loop_destroy)(thread_loop);
            return false;
        }
        let started = (api.thread_loop_start)(thread_loop) >= 0;
        if !started {
            (api.context_destroy)(context);
            (api.thread_loop_destroy)(thread_loop);
            return false;
        }
        (api.thread_loop_lock)(thread_loop);
        let core = (api.context_connect)(context, ptr::null_mut(), 0);
        if !core.is_null() {
            (api.core_disconnect)(core);
        }
        (api.thread_loop_unlock)(thread_loop);
        (api.thread_loop_stop)(thread_loop);
        (api.context_destroy)(context);
        (api.thread_loop_destroy)(thread_loop);
        !core.is_null()
    }
}

/// What a stream asks the compositor for.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamConfig {
    /// Offer dmabuf import (with `dma_formats`); off, only memfd frames are offered for.
    pub zero_copy: bool,
    /// `(fourcc, modifiers)` the encoder's display imports.
    pub dma_formats: Vec<(u32, Vec<u64>)>,
    /// Rate cap the compositor is asked to hold, in millihertz.
    pub fps_milli: u32,
    /// The size the consumer expects (the preferred value of the size range).
    pub expect: (i32, i32),
    /// Where the stream's cursor metas land in the union layout (`HOST_POINTER`). Not a
    /// format matter: a change alone never renegotiates.
    pub place: CursorPlace,
    /// Ask for `expect` exactly, renegotiating when it changes: a virtual monitor takes its
    /// size from the format its stream is consumed at.
    pub exact_size: bool,
    /// The scale a directly driven Mutter is to give the virtual monitor (`scale_tag`); None
    /// where the monitor's owner sets it.
    pub scale: Option<f32>,
    /// The consumer paints the cursor of the stream's metas into the frames itself
    /// (`host::HostCursor`), so the sprites go there instead of to the cursor callback, and
    /// the pointer is not reported (`HOST_POINTER`) any more than where the host paints it.
    /// Not a format matter: a change alone never renegotiates.
    pub draw_cursor: bool,
}

/// Where a stream's output sits for its cursor metas: the display's origin in the union layout
/// and its capture size, as Selkies laid it out (`HostSession::set_layout`), and the output's
/// logical size. A zero size is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorPlace {
    pub origin: (i32, i32),
    pub size: (i32, i32),
    pub logical: (i32, i32),
}

/// Host capture's pointer, for `WaylandBackend.pointer_location`: None without a host session;
/// while one is attached, the newest cursor meta's position, or None before the first and
/// where the host paints the cursor into its frames (no metas). The compositor's own
/// `PointerShare` is not read meanwhile: it stops at its last pass before the host attached.
/// Process-wide like the backend slot.
pub static HOST_POINTER: Mutex<Option<Option<crate::wayland::frontend::PointerAt>>> =
    Mutex::new(None);
/// The motion numbers handed to the host session, each with when it was sent (CLOCK_MONOTONIC
/// ns), newest last: a cursor meta claims the moves sent before its buffer was stamped
/// (`motion_at`), so one from a frame captured ahead of the latest move does not claim it.
static HOST_MOTIONS: Mutex<std::collections::VecDeque<(u64, i64)>> =
    Mutex::new(std::collections::VecDeque::new());
/// Sent moves remembered for `motion_at`: well over a frame's worth at any input rate.
const HOST_MOTIONS_KEPT: usize = 256;

/// Note motion number `motion` handed to the host session now.
pub fn note_host_motion(motion: u64) {
    let mut sent = HOST_MOTIONS.lock().unwrap();
    if sent.back().is_some_and(|&(last, _)| last >= motion) {
        return;
    }
    if sent.len() == HOST_MOTIONS_KEPT {
        sent.pop_front();
    }
    sent.push_back((motion, crate::clock::now_ns()));
}

/// The newest motion number of `sent` handed over at or before `stamp`; 0 before any.
fn motion_at(sent: &std::collections::VecDeque<(u64, i64)>, stamp: i64) -> u64 {
    sent.iter()
        .rev()
        .find(|&&(_, at)| at <= stamp)
        .map_or(0, |&(motion, _)| motion)
}

/// When a buffer was captured, for the moves its cursor meta claims: the compositor's stamp
/// where it is plausible (no later than `arrival`, at most four periods older), else `arrival`.
fn meta_stamp(pts: Option<i64>, arrival: i64, period_ns: i64) -> i64 {
    pts.filter(|&pts| pts <= arrival && arrival - pts <= STAMP_MAX_AGE_PERIODS * period_ns)
        .unwrap_or(arrival)
}

/// A monitor of `size` pixels in logical ones at `scale`, which divides it, if it has one.
pub(crate) fn logical_size(size: (i32, i32), scale: Option<f32>) -> (i32, i32) {
    let edge = |px: i32| scale.map_or(px, |s| (px as f32 / s).round() as i32);
    (edge(size.0), edge(size.1))
}

/// The scale a tag param says the stream's monitor has: Mutter (50 and later) tags its virtual
/// streams with `org.gnome.scale`, the scale it gave the monitor, whatever was asked for, and
/// again after every change; one with no tag, or none of a scale, says nothing.
pub(crate) fn reported_scale(pod: &[u8]) -> Option<f32> {
    let (ty, id, props) = object_props(pod)?;
    if (ty, id) != (SPA_TYPE_OBJECT_PARAM_TAG, SPA_PARAM_TAG) {
        return None;
    }
    let info = find_prop(&props, SPA_PARAM_TAG_INFO)?;
    let mut entries = struct_strings(info)?.into_iter();
    while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
        if key == "org.gnome.scale" {
            return value.parse().ok().filter(|s: &f32| (1.0..=4.0).contains(s));
        }
    }
    None
}

/// A cursor meta's position `(x, y)` in a stream negotiated at `stream` pixels as the pointer
/// in the union layout: the display's origin plus the position scaled to its capture size,
/// the inverse of the mapping absolute motion is injected through (`host::stream_point`).
/// The scale is the output's capture pixels per logical pixel, what a relative pixel moves.
pub(crate) fn host_pointer_at(
    place: CursorPlace,
    stream: (i32, i32),
    x: i32,
    y: i32,
    motion: u64,
) -> crate::wayland::frontend::PointerAt {
    let ratio = |to: i32, from: i32| {
        if to > 0 && from > 0 {
            f64::from(to) / f64::from(from)
        } else {
            1.0
        }
    };
    crate::wayland::frontend::PointerAt {
        x: f64::from(place.origin.0) + f64::from(x) * ratio(place.size.0, stream.0),
        y: f64::from(place.origin.1) + f64::from(y) * ratio(place.size.1, stream.1),
        scale: ratio(place.size.0, place.logical.0),
        motion,
    }
}

/// The pointer `WaylandBackend.pointer_location` reports: under host capture (`Some`), host
/// capture's alone, None included; otherwise the compositor's own.
pub fn prefer_host_pointer<T>(
    host: Option<Option<T>>,
    share: impl FnOnce() -> Option<T>,
) -> Option<T> {
    match host {
        Some(at) => at,
        None => share(),
    }
}

/// Publish a cursor meta's stream-pixel position to `HOST_POINTER` while a host session holds it,
/// claiming the moves up to `motion`.
fn publish_host_pointer(shared: &Shared, x: i32, y: i32, motion: u64) {
    let place = shared.cfg.lock().unwrap().place;
    let stream = shared
        .negotiated
        .lock()
        .unwrap()
        .map_or((0, 0), |n| (n.width, n.height));
    let at = host_pointer_at(place, stream, x, y, motion);
    if let Some(slot) = HOST_POINTER.lock().unwrap().as_mut() {
        *slot = Some(at);
    }
}

/// The fixated format of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub width: i32,
    pub height: i32,
    pub fourcc: u32,
    pub modifier: Option<u64>,
}

/// One buffer the compositor handed the stream: its PipeWire handle plus the import built
/// on first use, kept for the buffer's life so the same fds reach the encoder each time.
#[derive(Default)]
struct BufferSlot {
    pw: *mut PwBuffer,
    dmabuf: Option<Dmabuf>,
    cpu: Option<Arc<memmap2::Mmap>>,
    /// Published to the consumer and not yet released: PipeWire does not own it meanwhile.
    held: bool,
}

/// State shared with the stream callbacks (handed to PipeWire as the listener's user data).
struct Shared {
    api: Api,
    stream: AtomicPtr<c_void>,
    sink: FrameSink,
    cursor_tx: CursorSender,
    cfg: Mutex<StreamConfig>,
    negotiated: Mutex<Option<Negotiated>>,
    buffers: Mutex<Vec<BufferSlot>>,
    /// The generation of the buffers, new on every format (`next_generation`); a release naming
    /// another generation is ignored.
    generation: AtomicU64,
    state: AtomicI32,
    errored: AtomicBool,
    /// Whether the compositor may have been left without a buffer since the screen last stood
    /// still: a frame was replaced before the consumer took it, or few were left (`leaves_none`).
    starved: AtomicBool,
    /// Whether the stream is off only to be on again (`PwStream::release`).
    renewing: AtomicBool,
    /// Whether an established connection to the PipeWire server went away.
    lost: AtomicBool,
    frames: AtomicU64,
    stamps: Mutex<Stamps>,
    cursor_pos: AtomicI64,
    cursor_hash: AtomicU64,
    /// The pods handed to `pw_stream_update_params`, alive for the stream's life.
    params: Mutex<Vec<Vec<u8>>>,
}

// The raw PipeWire buffer pointers in the slots are only dereferenced on the stream's own loop
// or under its lock; everything else in the state is atomics and mutexes.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

fn enum_format_pod(spa_format: u32, modifiers: Option<&[u64]>, cfg: &StreamConfig) -> Vec<u8> {
    object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT, |p| {
        prop(p, SPA_FORMAT_MEDIA_TYPE, |v| {
            pod_id(v, SPA_MEDIA_TYPE_VIDEO)
        });
        prop(p, SPA_FORMAT_MEDIA_SUBTYPE, |v| {
            pod_id(v, SPA_MEDIA_SUBTYPE_RAW)
        });
        prop(p, SPA_FORMAT_VIDEO_FORMAT, |v| pod_id(v, spa_format));
        if let Some(mods) = modifiers {
            let mut values: Vec<i64> = Vec::with_capacity(mods.len() + 1);
            values.push(mods[0] as i64);
            values.extend(mods.iter().map(|m| *m as i64));
            prop_flags(
                p,
                SPA_FORMAT_VIDEO_MODIFIER,
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
                |v| pod_choice_long(v, SPA_CHOICE_ENUM, &values),
            );
        }
        let (w, h) = (cfg.expect.0.max(1) as u32, cfg.expect.1.max(1) as u32);
        prop(p, SPA_FORMAT_VIDEO_SIZE, |v| {
            if cfg.exact_size {
                pod_choice_rect(v, SPA_CHOICE_NONE, &[(w, h)])
            } else {
                pod_choice_rect(v, SPA_CHOICE_RANGE, &[(w, h), (1, 1), (16384, 16384)])
            }
        });
        prop(p, SPA_FORMAT_VIDEO_FRAMERATE, |v| pod_frac(v, 0, 1));
        let fps = (asked_milli(cfg), 1000);
        prop(p, SPA_FORMAT_VIDEO_MAX_FRAMERATE, |v| {
            pod_choice_frac(v, SPA_CHOICE_RANGE, &[fps, (1, 1), fps])
        });
    })
}

/// The rate asked for, in millihertz. Mutter holds on to a monitor's configuration, its scale
/// with it, while the mode it names is there, and tells modes of one size apart by their rates,
/// to 0.001 Hz. A rate a hair lower for each scale above 1 makes a mode of every scale, so one
/// that changes alone takes hold too. A capture too slow to leave room for every hair above
/// Mutter's 1 Hz asks for the slowest rate that does.
fn asked_milli(cfg: &StreamConfig) -> u32 {
    const MAX_HAIR: u32 = 72;
    match cfg.scale {
        None => cfg.fps_milli.max(1000),
        Some(s) => {
            let hair = (((s - 1.0) * 24.0).round().max(0.0) as u32).min(MAX_HAIR);
            cfg.fps_milli.max(1000 + MAX_HAIR) - hair
        }
    }
}

/// The tag Mutter (50 and later) takes a virtual monitor's scale from when it next makes the
/// monitor a mode. PipeWire passes a changed tag on ahead of the formats sent with it.
fn scale_tag(scale: f32) -> Vec<u8> {
    object(SPA_TYPE_OBJECT_PARAM_TAG, SPA_PARAM_TAG, |p| {
        prop(p, SPA_PARAM_TAG_DIRECTION, |v| {
            pod_id(v, PW_DIRECTION_INPUT as u32)
        });
        prop_flags(p, SPA_PARAM_TAG_INFO, SPA_POD_PROP_FLAG_HINT_DICT, |v| {
            let mut items = Vec::new();
            pod_int(&mut items, 1);
            pod_string(&mut items, "org.gnome.preferred-scale");
            pod_string(&mut items, &scale.to_string());
            pod_prim(v, SPA_TYPE_STRUCT, &items);
        });
    })
}

/// What a stream offers for `cfg`: its formats, and the scale where it sets one.
fn offer_pods(cfg: &StreamConfig) -> Vec<Vec<u8>> {
    let mut pods = enum_format_pods(cfg);
    pods.extend(cfg.scale.map(scale_tag));
    pods
}

/// The `EnumFormat` list for `cfg`: modifier-bearing entries for every importable fourcc when
/// dmabufs are wanted, then the plain entries every compositor answers with memfd buffers.
fn enum_format_pods(cfg: &StreamConfig) -> Vec<Vec<u8>> {
    let mut pods = Vec::new();
    if cfg.zero_copy {
        for (fourcc, mods) in &cfg.dma_formats {
            let spa = match *fourcc {
                FOURCC_XR24 => SPA_VIDEO_FORMAT_BGRX,
                FOURCC_AR24 => SPA_VIDEO_FORMAT_BGRA,
                _ => continue,
            };
            if !mods.is_empty() {
                pods.push(enum_format_pod(spa, Some(mods), cfg));
            }
        }
    }
    for (spa, _) in SHM_FORMATS {
        pods.push(enum_format_pod(spa, None, cfg));
    }
    pods
}

/// Buffers and metadata asked for once the format is fixated: dmabuf or memfd blocks per the
/// modifier's presence, three to eight buffers so one can be held retained while another is
/// in flight and the compositor still has one to fill, plus header, damage, and cursor metas.
///
/// A dmabuf takes one block a plane of its modifier, one to the four a DRM buffer carries:
/// KWin asks for exactly its buffer's plane count, two or three for AMD's DCC layouts and
/// Intel's CCS ones, and PipeWire fails the stream's buffer allocation when the two sides name
/// no count in common. A memfd frame is one block.
fn negotiated_params(n: &Negotiated, dmabuf: bool) -> Vec<Vec<u8>> {
    let data_type = 1i32
        << if dmabuf {
            SPA_DATA_DMABUF
        } else {
            SPA_DATA_MEMFD
        };
    // A buffer is on show, one being encoded, one waiting, and one given back reaches the
    // compositor two frames later: six leave it one to write to. KWin gives three unless asked
    // for more, and four at most, so fewer are asked for where four are refused.
    let buffers = |least| {
        object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, |p| {
            prop(p, SPA_PARAM_BUFFERS_BUFFERS, |v| {
                pod_choice_int(v, SPA_CHOICE_RANGE, &[6, least, 8])
            });
            prop(p, SPA_PARAM_BUFFERS_BLOCKS, |v| {
                if dmabuf {
                    pod_choice_int(v, SPA_CHOICE_RANGE, &[1, 1, 4])
                } else {
                    pod_int(v, 1)
                }
            });
            prop(p, SPA_PARAM_BUFFERS_SIZE, |v| {
                pod_int(v, n.width * n.height * 4)
            });
            prop(p, SPA_PARAM_BUFFERS_STRIDE, |v| pod_int(v, n.width * 4));
            prop(p, SPA_PARAM_BUFFERS_ALIGN, |v| pod_int(v, 16));
            prop(p, SPA_PARAM_BUFFERS_DATATYPE, |v| pod_int(v, data_type));
        })
    };
    let region = SPA_META_REGION_SIZE as i32;
    vec![
        buffers(4),
        buffers(2),
        meta(SPA_META_HEADER, |v| pod_int(v, SPA_META_HEADER_SIZE as i32)),
        meta(SPA_META_VIDEO_DAMAGE, |v| {
            pod_choice_int(
                v,
                SPA_CHOICE_RANGE,
                &[4 * region, region, MAX_DAMAGE_REGIONS as i32 * region],
            )
        }),
        meta(SPA_META_VIDEO_CROP, |v| pod_int(v, region)),
        meta(SPA_META_CURSOR, |v| {
            pod_choice_int(
                v,
                SPA_CHOICE_RANGE,
                &[
                    cursor_meta_size(64, 64) as i32,
                    cursor_meta_size(1, 1) as i32,
                    cursor_meta_size(MAX_CURSOR_EDGE, MAX_CURSOR_EDGE) as i32,
                ],
            )
        }),
    ]
}

/// Whether moving a stream's ask from `cur` to `new` renegotiates (`reconfigure`): anything but
/// the preferred size does, and that only before a format stands.
fn renegotiates(cur: &StreamConfig, new: &StreamConfig, negotiated: bool) -> bool {
    let size_only = StreamConfig {
        expect: cur.expect,
        place: cur.place,
        draw_cursor: cur.draw_cursor,
        ..new.clone()
    } == *cur;
    !size_only || !negotiated || (new.exact_size && new.expect != cur.expect)
}

/// A `Meta` param asking for one metadata type of the given size (a plain or ranged Int).
fn meta(ty: u32, size: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    object(SPA_TYPE_OBJECT_PARAM_META, SPA_PARAM_META, |p| {
        prop(p, SPA_PARAM_META_TYPE, |v| pod_id(v, ty));
        prop(p, SPA_PARAM_META_SIZE, size);
    })
}

/// The fixated `Format` param: pixel format, size, and whether a modifier (dmabuf) was agreed.
fn parse_format(pod: &[u8]) -> Option<Negotiated> {
    let (ty, _, props) = object_props(pod)?;
    if ty != SPA_TYPE_OBJECT_FORMAT {
        return None;
    }
    let spa = find_prop(&props, SPA_FORMAT_VIDEO_FORMAT)?.as_u32()?;
    let (w, h) = find_prop(&props, SPA_FORMAT_VIDEO_SIZE)?.as_pair()?;
    let modifier = find_prop(&props, SPA_FORMAT_VIDEO_MODIFIER)
        .and_then(|p| p.as_i64())
        .map(|m| m as u64);
    Some(Negotiated {
        width: w as i32,
        height: h as i32,
        fourcc: spa_to_fourcc(spa)?,
        modifier,
    })
}

/// Whether a stream state transition means an established connection to the PipeWire server
/// ended. A stream starts `UNCONNECTED`; returning to it from any other state, or with an
/// error reported, is a lost connection rather than a startup step.
fn lost_connection(old: c_int, new: c_int, has_error: bool) -> bool {
    new == PW_STREAM_STATE_UNCONNECTED && (old != PW_STREAM_STATE_UNCONNECTED || has_error)
}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    old: c_int,
    new: c_int,
    error: *const c_char,
) {
    let shared = unsafe { &*(data as *const Shared) };
    shared.state.store(new, Ordering::Release);
    let name = match new {
        PW_STREAM_STATE_ERROR => "error",
        PW_STREAM_STATE_UNCONNECTED => "unconnected",
        PW_STREAM_STATE_PAUSED => "paused",
        PW_STREAM_STATE_STREAMING => "streaming",
        _ => "connecting",
    };
    let msg = if error.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    let renewed = match new {
        PW_STREAM_STATE_PAUSED => shared.renewing.load(Ordering::Acquire),
        PW_STREAM_STATE_STREAMING => shared.renewing.swap(false, Ordering::AcqRel),
        _ => false,
    };
    if !renewed {
        eprintln!(
            "[HostCapture] output {}: portal stream {name} {msg}",
            shared.sink.index
        );
    }
    if new == PW_STREAM_STATE_ERROR {
        shared.errored.store(true, Ordering::Release);
    }
    if lost_connection(old, new, !error.is_null()) {
        shared.lost.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    let shared = unsafe { &*(data as *const Shared) };
    if id == SPA_PARAM_TAG && !param.is_null() {
        if let Some(scale) = reported_scale(unsafe { pod_bytes(param) })
            && shared.sink.monitor_scale() != Some(scale)
        {
            println!(
                "[HostCapture] output {}: Mutter reports its monitor at scale {scale:.3}",
                shared.sink.index
            );
            shared.sink.set_monitor_scale(Some(scale));
        }
        return;
    }
    if id != SPA_PARAM_FORMAT {
        return;
    }
    next_generation(&shared.generation);
    if param.is_null() {
        *shared.negotiated.lock().unwrap() = None;
        shared.sink.set_stream_size(None);
        return;
    }
    let Some(negotiated) = parse_format(unsafe { pod_bytes(param) }) else {
        eprintln!(
            "[HostCapture] output {}: unusable PipeWire format",
            shared.sink.index
        );
        return;
    };
    eprintln!(
        "[HostCapture] output {} portal stream: {}x{} {} ({})",
        shared.sink.index,
        negotiated.width,
        negotiated.height,
        String::from_utf8_lossy(&negotiated.fourcc.to_le_bytes()),
        match negotiated.modifier {
            Some(m) => format!("dmabuf, modifier {m:#x}"),
            None => "memfd".to_string(),
        }
    );
    let pods = negotiated_params(&negotiated, negotiated.modifier.is_some());
    *shared.negotiated.lock().unwrap() = Some(negotiated);
    shared
        .sink
        .set_stream_size(Some((negotiated.width, negotiated.height)));
    let stream = shared.stream.load(Ordering::Acquire);
    if stream.is_null() {
        return;
    }
    let mut ptrs: Vec<*const c_void> = pods.iter().map(|p| p.as_ptr() as *const c_void).collect();
    unsafe { (shared.api.stream_update_params)(stream, ptrs.as_mut_ptr(), ptrs.len() as u32) };
    *shared.params.lock().unwrap() = pods;
}

/// The type of the first block of `buf` that is neither a memfd nor a dmabuf, the two kinds
/// of memory the stream asks for and can read; `None` when every block is one of them.
///
/// PipeWire can hand the stream buffers whose blocks hold no memory (type `SPA_ID_INVALID`,
/// no fd) and log `invalid memory type`; every frame in them is unreadable, and no
/// renegotiation follows. Seen after a PipeWire restart on Ubuntu 24.04 (PipeWire 1.0.5,
/// Mutter 46).
///
/// # Safety
/// `buf.datas` must point at `buf.n_datas` readable blocks.
unsafe fn unusable_memory(buf: &SpaBuffer) -> Option<u32> {
    (0..buf.n_datas as usize)
        .map(|i| unsafe { (*buf.datas.add(i)).type_ })
        .find(|&t| t != SPA_DATA_MEMFD && t != SPA_DATA_DMABUF)
}

/// Every generation taken so far, by any stream.
static GENERATIONS: AtomicU64 = AtomicU64::new(0);

/// Move a stream to a new generation of its buffers, on each format it negotiates, and return
/// it. A frame carries the generation it was published under, and only a release naming the
/// stream's current one returns a buffer (`release_target`).
///
/// Generations are drawn from one counter for the whole process rather than counted per
/// stream. A stream that replaces another (after a lost PipeWire connection or a stream
/// error) would otherwise start over at the same numbers, and a frame kept from the old
/// stream, released later, would return the new stream's buffer in the same slot while that
/// buffer's frame is still being read. The counter cannot come near `u64::MAX`, the
/// generation a detached copy carries.
fn next_generation(stream: &AtomicU64) -> u64 {
    let generation = GENERATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    stream.store(generation, Ordering::Release);
    generation
}

/// Whether `taken` buffers just dequeued, those held, and one on its way back are all there are:
/// the compositor may have none, and drop its next frame.
fn leaves_none(buffers: &[BufferSlot], taken: usize) -> bool {
    let held = buffers.iter().filter(|s| s.held).count();
    held + taken + 1 >= buffers.iter().filter(|s| !s.pw.is_null()).count()
}

/// The buffer a release of a frame published under `generation` from `slot` hands back: the
/// slot's, marked no longer held, when `generation` is the stream's `current` one and the slot
/// is held; `None` for anything else, which the release then leaves alone.
fn release_target(
    buffers: &mut [BufferSlot],
    current: u64,
    generation: u64,
    slot: usize,
) -> Option<*mut PwBuffer> {
    if generation != current {
        return None;
    }
    let s = buffers
        .get_mut(slot)
        .filter(|s| s.held && !s.pw.is_null())?;
    s.held = false;
    Some(s.pw)
}

/// Keep a buffer the stream was given. A buffer of memory the stream cannot read fails the
/// stream (see `unusable_memory`), so that the session is reopened rather than left without
/// frames.
unsafe extern "C" fn on_add_buffer(data: *mut c_void, b: *mut PwBuffer) {
    let shared = unsafe { &*(data as *const Shared) };
    // SAFETY: PipeWire calls add_buffer with a buffer it has set up, its blocks included.
    if let Some(ty) = unsafe { unusable_memory(&*(*b).buffer) }
        && !shared.errored.swap(true, Ordering::AcqRel)
    {
        eprintln!(
            "[HostCapture] output {}: PipeWire handed the stream a buffer with no memory it can read (data type {ty:#x})",
            shared.sink.index
        );
    }
    let mut buffers = shared.buffers.lock().unwrap();
    let idx = buffers
        .iter()
        .position(|s| s.pw.is_null())
        .unwrap_or_else(|| {
            buffers.push(BufferSlot::default());
            buffers.len() - 1
        });
    buffers[idx] = BufferSlot {
        pw: b,
        ..BufferSlot::default()
    };
    unsafe { (*b).user_data = idx as *mut c_void };
}

unsafe extern "C" fn on_remove_buffer(data: *mut c_void, b: *mut PwBuffer) {
    let shared = unsafe { &*(data as *const Shared) };
    let idx = unsafe { (*b).user_data } as usize;
    if let Some(slot) = shared.buffers.lock().unwrap().get_mut(idx) {
        *slot = BufferSlot::default();
    }
}

/// Read the cursor meta of a buffer: position, and a changed sprite forwarded to the cursor
/// worker (an empty sprite hides it). Where the consumer paints the cursor into the frames
/// itself (`StreamConfig::draw_cursor`), both go to the output's `HostCursor` alone, which
/// keeps them either way; a meta without a cursor (id 0, the pointer off the stream) leaves
/// nothing there to paint.
unsafe fn read_cursor(shared: &Shared, meta: &SpaMeta, motion: u64) {
    if meta.size < std::mem::size_of::<SpaMetaCursor>() as u32 || meta.data.is_null() {
        return;
    }
    let cursor = unsafe { &*(meta.data as *const SpaMetaCursor) };
    if cursor.id == 0 {
        shared.sink.update_cursor(|c| c.at = None);
        return;
    }
    let draw = shared.cfg.lock().unwrap().draw_cursor;
    shared.cursor_pos.store(
        (i64::from(cursor.x) << 32) | i64::from(cursor.y as u32),
        Ordering::Relaxed,
    );
    if !draw {
        publish_host_pointer(shared, cursor.x, cursor.y, motion);
    }
    shared
        .sink
        .update_cursor(|c| c.at = Some((cursor.x, cursor.y)));
    if cursor.bitmap_offset < std::mem::size_of::<SpaMetaCursor>() as u32
        || cursor.bitmap_offset + std::mem::size_of::<SpaMetaBitmap>() as u32 > meta.size
    {
        return;
    }
    let bitmap = unsafe {
        &*((meta.data as *const u8).add(cursor.bitmap_offset as usize) as *const SpaMetaBitmap)
    };
    if bitmap.format == 0 {
        return;
    }
    let (w, h) = (bitmap.width, bitmap.height);
    if w == 0 || h == 0 || bitmap.offset == 0 {
        shared.sink.update_cursor(|c| c.sprite = None);
        if !draw && shared.cursor_hash.swap(0, Ordering::Relaxed) != 0 {
            let _ = shared.cursor_tx.send(CursorJob::Hide);
        }
        return;
    }
    let stride = bitmap.stride.max(0) as usize;
    let end = cursor.bitmap_offset as usize
        + bitmap.offset as usize
        + stride * (h as usize - 1)
        + w as usize * 4;
    if end > meta.size as usize || w > MAX_CURSOR_EDGE || h > MAX_CURSOR_EDGE {
        return;
    }
    let pixels = unsafe {
        (meta.data as *const u8).add(cursor.bitmap_offset as usize + bitmap.offset as usize)
    };
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let row = unsafe { std::slice::from_raw_parts(pixels.add(y * stride), w as usize * 4) };
        for px in row.as_chunks::<4>().0 {
            let (r, g, b, a) = match bitmap.format {
                SPA_VIDEO_FORMAT_BGRA | SPA_VIDEO_FORMAT_BGRX => (
                    px[2],
                    px[1],
                    px[0],
                    if bitmap.format == SPA_VIDEO_FORMAT_BGRX {
                        0xff
                    } else {
                        px[3]
                    },
                ),
                SPA_VIDEO_FORMAT_ARGB => (px[1], px[2], px[3], px[0]),
                SPA_VIDEO_FORMAT_ABGR => (px[3], px[2], px[1], px[0]),
                _ => (
                    px[0],
                    px[1],
                    px[2],
                    if bitmap.format == SPA_VIDEO_FORMAT_RGBX {
                        0xff
                    } else {
                        px[3]
                    },
                ),
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    let hash = cursor_sprite_hash(&rgba, w, h, cursor.hot_x, cursor.hot_y);
    let kept = shared.sink.cursor.lock().unwrap().sprite.clone();
    let sprite = match kept {
        Some(s) if s.hash == hash && s.hot == (cursor.hot_x, cursor.hot_y) => s,
        _ => {
            if kept.is_none() {
                eprintln!(
                    "[HostCapture] output {}: portal cursor sprites arrive ({w}x{h}, hotspot {},{}){}",
                    shared.sink.index,
                    cursor.hot_x,
                    cursor.hot_y,
                    if draw {
                        ", painted into the frames"
                    } else {
                        ""
                    }
                );
            }
            let sprite = Arc::new(CursorSprite {
                width: w as i32,
                height: h as i32,
                hot: (cursor.hot_x, cursor.hot_y),
                rgba,
                hash,
            });
            shared
                .sink
                .update_cursor(|c| c.sprite = Some(sprite.clone()));
            sprite
        }
    };
    if !draw {
        send_sprite(shared, Some(&sprite));
    }
}

/// Identify the whole cursor presented to the client, including the hotspot that positions it.
fn cursor_sprite_hash(rgba: &[u8], width: u32, height: u32, hot_x: i32, hot_y: i32) -> u64 {
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(&width.to_le_bytes());
    hash.update(&height.to_le_bytes());
    hash.update(&hot_x.to_le_bytes());
    hash.update(&hot_y.to_le_bytes());
    hash.update(rgba);
    hash.digest()
}

/// Hand the cursor callback `sprite` (`None` hides the cursor) unless it already has it.
fn send_sprite(shared: &Shared, sprite: Option<&CursorSprite>) {
    let hash = sprite.map_or(0, |s| s.hash);
    let previous = shared.cursor_hash.swap(hash, Ordering::Relaxed);
    if previous == hash {
        return;
    }
    let _ = shared.cursor_tx.send(match sprite {
        None => CursorJob::Hide,
        Some(s) => CursorJob::Gles {
            hash,
            width: s.width,
            height: s.height,
            bytes: s.rgba.clone(),
            hot_x: s.hot.0,
            hot_y: s.hot.1,
        },
    });
}

/// The damage regions of a buffer, or the whole frame when the compositor sent none.
unsafe fn read_damage(buf: &SpaBuffer, width: i32, height: i32) -> Vec<Rectangle<i32, Physical>> {
    let mut damage = Vec::new();
    for i in 0..buf.n_metas as usize {
        let m = unsafe { &*buf.metas.add(i) };
        if m.type_ != SPA_META_VIDEO_DAMAGE || m.data.is_null() {
            continue;
        }
        let n = m.size as usize / std::mem::size_of::<SpaMetaRegion>();
        for j in 0..n {
            let r = unsafe { *(m.data as *const SpaMetaRegion).add(j) };
            if r.width == 0 || r.height == 0 {
                break;
            }
            damage.push(Rectangle::new(
                (r.x, r.y).into(),
                (r.width as i32, r.height as i32).into(),
            ));
        }
    }
    if damage.is_empty() {
        damage.push(Rectangle::new((0, 0).into(), (width, height).into()));
    }
    damage
}

/// How many frame periods before its arrival a compositor's stamp may lie and still be taken
/// as the frame's capture instant (`Stamps`).
const STAMP_MAX_AGE_PERIODS: i64 = 4;

/// Why a portal frame's capture instant is its arrival rather than the compositor's stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StampRefusal {
    Missing,
    Ahead,
    Stale,
    Repeated,
}

impl StampRefusal {
    fn says(self) -> &'static str {
        match self {
            StampRefusal::Missing => "missing",
            StampRefusal::Ahead => "ahead of the frame's arrival",
            StampRefusal::Stale => "older than four frame periods at arrival",
            StampRefusal::Repeated => "no later than the last frame's",
        }
    }
}

/// The capture instant of each portal frame, which the encoded frame carries as `capture_ns`
/// into the RTP timestamp, abs-capture-time and pipeline_ms: the compositor's header stamp
/// where it reads as a `CLOCK_MONOTONIC` instant of this frame, else the frame's arrival. A
/// stamp is taken when it is no later than the arrival, at most `STAMP_MAX_AGE_PERIODS`
/// frame periods before it, and later than the last instant given, so a stamp reused from an
/// earlier frame, one on another clock's scale, or one ahead of now moves neither. Which source
/// each refusal falls back to is logged the first time it happens on a stream.
#[derive(Default)]
struct Stamps {
    last: i64,
    refusals_seen: u8,
}

impl Stamps {
    fn instant(
        &mut self,
        pts: Option<i64>,
        arrival: i64,
        period_ns: i64,
    ) -> (i64, Option<StampRefusal>) {
        let refusal = match pts {
            None => Some(StampRefusal::Missing),
            Some(pts) if pts > arrival => Some(StampRefusal::Ahead),
            Some(pts) if arrival - pts > STAMP_MAX_AGE_PERIODS * period_ns => {
                Some(StampRefusal::Stale)
            }
            Some(pts) if pts <= self.last => Some(StampRefusal::Repeated),
            Some(_) => None,
        };
        let at = match (pts, refusal) {
            (Some(pts), None) => pts,
            _ => arrival.max(self.last + 1),
        };
        self.last = at;
        (at, refusal)
    }

    /// Whether this refusal is the first of its kind on the stream.
    fn first(&mut self, refusal: StampRefusal) -> bool {
        let bit = 1 << refusal as u8;
        let first = self.refusals_seen & bit == 0;
        self.refusals_seen |= bit;
        first
    }
}

/// The compositor's stamp from the buffer's header meta, when it carries one.
fn header_pts(buf: &SpaBuffer) -> Option<i64> {
    (0..buf.n_metas as usize)
        .map(|i| unsafe { &*buf.metas.add(i) })
        .find(|m| m.type_ == SPA_META_HEADER && m.size >= SPA_META_HEADER_SIZE && !m.data.is_null())
        .map(|m| unsafe { (*(m.data as *const SpaMetaHeader)).pts })
        .filter(|pts| *pts > 0)
}

/// A descriptor of our own for `data`'s memory, or none where it carries none or the process has
/// none left.
fn dup_fd(data: &SpaData) -> Option<OwnedFd> {
    let fd = unsafe { libc::dup(data.fd as c_int) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Build the slot's import on its first frame: the dmabuf planes as a `Dmabuf` of duplicated
/// fds, or the memfd mapped whole.
unsafe fn import_slot(slot: &mut BufferSlot, buf: &SpaBuffer, n: &Negotiated) -> bool {
    if slot.dmabuf.is_some() || slot.cpu.is_some() {
        return true;
    }
    let d0 = unsafe { &*buf.datas };
    if d0.type_ == SPA_DATA_DMABUF {
        let mut builder = Dmabuf::builder(
            (n.width, n.height),
            Fourcc::try_from(n.fourcc).unwrap_or(Fourcc::Xrgb8888),
            Modifier::from(n.modifier.unwrap_or(u64::from(Modifier::Invalid))),
            DmabufFlags::empty(),
        );
        for i in 0..buf.n_datas as usize {
            let d = unsafe { &*buf.datas.add(i) };
            let Some(fd) = dup_fd(d) else {
                return false;
            };
            let chunk = unsafe { &*d.chunk };
            builder.add_plane(fd, chunk.offset, chunk.stride as u32);
        }
        slot.dmabuf = builder.build();
        slot.dmabuf.is_some()
    } else if d0.type_ == SPA_DATA_MEMFD {
        let Some(file) = dup_fd(d0).map(std::fs::File::from) else {
            return false;
        };
        let map = unsafe {
            memmap2::MmapOptions::new()
                .offset(u64::from(d0.mapoffset))
                .len(d0.maxsize as usize)
                .map(&file)
        };
        match map {
            Ok(m) => {
                slot.cpu = Some(Arc::new(m));
                true
            }
            Err(e) => {
                eprintln!("[HostCapture] memfd map: {e}");
                false
            }
        }
    } else {
        false
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let shared = unsafe { &*(data as *const Shared) };
    let stream = shared.stream.load(Ordering::Acquire);
    if stream.is_null() {
        return;
    }
    let Some(n) = *shared.negotiated.lock().unwrap() else {
        return;
    };
    // Take everything queued: cursor-only buffers go straight back, and of several frames
    // only the newest is worth publishing, with what the others changed.
    let arrival = crate::clock::now_ns();
    let period_ns = 1_000_000_000_000 / i64::from(shared.cfg.lock().unwrap().fps_milli.max(1000));
    let mut newest: Option<ptr::NonNull<PwBuffer>> = None;
    let mut skipped = Vec::new();
    let mut taken = 0;
    loop {
        let b = unsafe { (shared.api.stream_dequeue_buffer)(stream) };
        if b.is_null() {
            break;
        }
        taken += 1;
        let buf = unsafe { &*(*b).buffer };
        for i in 0..buf.n_metas as usize {
            let m = unsafe { &*buf.metas.add(i) };
            if m.type_ == SPA_META_CURSOR {
                let stamp = meta_stamp(header_pts(buf), arrival, period_ns);
                let motion = motion_at(&HOST_MOTIONS.lock().unwrap(), stamp);
                unsafe { read_cursor(shared, m, motion) };
            }
        }
        let has_video = buf.n_datas > 0 && {
            let d = unsafe { &*buf.datas };
            let chunk = unsafe { &*d.chunk };
            chunk.size > 0 && chunk.flags & SPA_CHUNK_FLAG_CORRUPTED == 0
        };
        if has_video {
            if let Some(previous) = newest {
                let old = unsafe { &*previous.as_ref().buffer };
                skipped.extend(unsafe { read_damage(old, n.width, n.height) });
                unsafe { (shared.api.stream_queue_buffer)(stream, previous.as_ptr()) };
            }
            newest = ptr::NonNull::new(b);
        } else {
            unsafe { (shared.api.stream_queue_buffer)(stream, b) };
        }
    }
    if leaves_none(&shared.buffers.lock().unwrap(), taken) {
        shared.starved.store(true, Ordering::Release);
    }
    let Some(newest) = newest.map(|p| p.as_ptr()) else {
        return;
    };
    let buf = unsafe { &*(*newest).buffer };
    let idx = unsafe { (*newest).user_data } as usize;
    let generation = shared.generation.load(Ordering::Acquire);
    let pts = header_pts(buf);
    let arrival = crate::clock::now_ns();
    let (stamp_ns, refusal) = shared
        .stamps
        .lock()
        .unwrap()
        .instant(pts, arrival, period_ns);
    let mut frame = {
        let mut buffers = shared.buffers.lock().unwrap();
        let Some(slot) = buffers.get_mut(idx).filter(|s| s.pw == newest) else {
            unsafe { (shared.api.stream_queue_buffer)(stream, newest) };
            return;
        };
        if !unsafe { import_slot(slot, buf, &n) } {
            unsafe { (shared.api.stream_queue_buffer)(stream, newest) };
            return;
        }
        let chunk = unsafe { &*(*buf.datas).chunk };
        let cpu = slot.cpu.as_ref().map(|map| HostCpuFrame {
            map: map.clone(),
            offset: chunk.offset as usize,
            stride: if chunk.stride > 0 {
                chunk.stride as usize
            } else {
                n.width as usize * 4
            },
            format: shm_code(n.fourcc),
        });
        slot.held = true;
        HostFrame {
            generation,
            slot: idx,
            dmabuf: slot.dmabuf.clone(),
            cpu,
            width: n.width,
            height: n.height,
            damage: unsafe { read_damage(buf, n.width, n.height) },
            stamp_ns,
        }
    };
    frame.add_damage(&skipped);
    let count = shared.frames.fetch_add(1, Ordering::Relaxed);
    let age_ms = (arrival - stamp_ns) as f64 / 1e6;
    if count == 0 {
        eprintln!(
            "[HostCapture] output {}: first portal frame {}x{}, {} damage rect(s), {}",
            shared.sink.index,
            n.width,
            n.height,
            frame.damage.len(),
            match refusal {
                None => format!("{age_ms:.1} ms after the compositor stamped it"),
                Some(why) => format!(
                    "stamped at arrival: the compositor's stamp is {}",
                    why.says()
                ),
            }
        );
    }
    if let Some(why) = refusal.filter(|why| count > 0 && shared.stamps.lock().unwrap().first(*why))
    {
        eprintln!(
            "[HostCapture] output {}: frame {count} stamped at arrival: the compositor's stamp is {}",
            shared.sink.index,
            why.says()
        );
    }
    if trace() {
        eprintln!(
            "[HostTrace] output {} frame {count} process +{age_ms:.2}ms pts {} arrival {arrival}{}",
            shared.sink.index,
            pts.map_or("none".to_string(), |pts| pts.to_string()),
            refusal.map_or(String::new(), |why| format!(" refused: {}", why.says()))
        );
    }
    // The frame this one replaced, or this one where nobody takes it, returns its buffer.
    let back = match shared.sink.send(frame) {
        Ok(replaced) => replaced.map(|f| (f.generation, f.slot)),
        Err(()) => Some((generation, idx)),
    };
    if back.is_some() {
        shared.starved.store(true, Ordering::Release);
    }
    if let Some((of, slot)) = back
        && let Some(pw) = release_target(&mut shared.buffers.lock().unwrap(), generation, of, slot)
    {
        unsafe { (shared.api.stream_queue_buffer)(stream, pw) };
    }
}

/// One output's stream: the consumer end of a portal monitor stream.
pub struct PwStream {
    core: Arc<PwCore>,
    stream: *mut c_void,
    shared: Arc<Shared>,
    _events: Box<PwStreamEvents>,
    _hook: Box<[u64; 8]>,
}

unsafe impl Send for PwStream {}

impl PwStream {
    /// Connect to the stream node `node_id` and start negotiating `cfg`; frames reach `sink`,
    /// cursor sprites `cursor_tx`.
    pub(crate) fn connect(
        core: &Arc<PwCore>,
        node_id: u32,
        sink: FrameSink,
        cursor_tx: CursorSender,
        cfg: StreamConfig,
    ) -> Result<Self, String> {
        let api = core.api;
        let pods = offer_pods(&cfg);
        // A new stream's metas describe the cursor afresh.
        sink.update_cursor(|c| {
            c.draw = cfg.draw_cursor;
            c.at = None;
            c.sprite = None;
        });
        let shared = Arc::new(Shared {
            api,
            stream: AtomicPtr::new(ptr::null_mut()),
            sink,
            cursor_tx,
            cfg: Mutex::new(cfg),
            negotiated: Mutex::new(None),
            buffers: Mutex::new(Vec::new()),
            generation: AtomicU64::new(0),
            state: AtomicI32::new(0),
            errored: AtomicBool::new(false),
            starved: AtomicBool::new(false),
            renewing: AtomicBool::new(false),
            lost: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            stamps: Mutex::new(Stamps::default()),
            cursor_pos: AtomicI64::new(i64::MIN),
            cursor_hash: AtomicU64::new(0),
            params: Mutex::new(Vec::new()),
        });
        let events = Box::new(PwStreamEvents {
            state_changed: Some(on_state_changed),
            param_changed: Some(on_param_changed),
            add_buffer: Some(on_add_buffer),
            remove_buffer: Some(on_remove_buffer),
            process: Some(on_process),
            ..PwStreamEvents::empty()
        });
        let mut this = PwStream {
            core: core.clone(),
            stream: ptr::null_mut(),
            shared,
            _events: events,
            _hook: Box::new([0u64; 8]),
        };
        let result = core.locked(|| unsafe {
            let props = (api.properties_new)(ptr::null::<c_char>());
            if props.is_null() {
                return Err("pw_properties_new failed".to_string());
            }
            for (k, v) in [
                (c"media.type", c"Video"),
                (c"media.category", c"Capture"),
                (c"media.role", c"Screen"),
            ] {
                (api.properties_set)(props, k.as_ptr(), v.as_ptr());
            }
            this.stream = (api.stream_new)(core.core, c"pixelflux host capture".as_ptr(), props);
            if this.stream.is_null() {
                return Err("pw_stream_new failed".to_string());
            }
            this.shared.stream.store(this.stream, Ordering::Release);
            (api.stream_add_listener)(
                this.stream,
                this._hook.as_mut_ptr() as *mut c_void,
                &*this._events,
                Arc::as_ptr(&this.shared) as *mut c_void,
            );
            let mut ptrs: Vec<*const c_void> =
                pods.iter().map(|p| p.as_ptr() as *const c_void).collect();
            let rc = (api.stream_connect)(
                this.stream,
                PW_DIRECTION_INPUT,
                node_id,
                PW_STREAM_FLAG_AUTOCONNECT,
                ptrs.as_mut_ptr(),
                ptrs.len() as u32,
            );
            if rc < 0 {
                return Err(format!("pw_stream_connect failed ({rc})"));
            }
            Ok(())
        });
        *this.shared.params.lock().unwrap() = pods;
        result?;
        Ok(this)
    }

    /// Offer a new configuration; unchanged asks cost nothing, a change renegotiates. A monitor
    /// stream's size is its monitor's whatever the consumer prefers, so once a format stands, a
    /// new preferred size alone is kept for later offers without renegotiating: a renegotiation
    /// drops the buffers in flight, and with them the cursor bitmap KWin sends once per change.
    pub fn reconfigure(&self, cfg: StreamConfig) {
        let pods = {
            let mut cur = self.shared.cfg.lock().unwrap();
            if *cur == cfg {
                return;
            }
            if cur.draw_cursor != cfg.draw_cursor {
                println!(
                    "[HostCapture] output {}: the host's cursor is {}; the session keeps its cursor mode.",
                    self.shared.sink.index,
                    if cfg.draw_cursor {
                        "painted into the frames"
                    } else {
                        "drawn by the page"
                    }
                );
                self.shared.sink.update_cursor(|c| c.draw = cfg.draw_cursor);
                if !cfg.draw_cursor {
                    // The cursor callback had no sprite while the consumer painted the cursor,
                    // and the host sends one only when it changes: hand over the one it has.
                    let kept = self.shared.sink.cursor.lock().unwrap().sprite.clone();
                    send_sprite(&self.shared, kept.as_deref());
                }
            }
            let renegotiate =
                renegotiates(&cur, &cfg, self.shared.negotiated.lock().unwrap().is_some());
            *cur = cfg;
            if !renegotiate {
                return;
            }
            offer_pods(&cur)
        };
        self.core.locked(|| unsafe {
            let mut ptrs: Vec<*const c_void> =
                pods.iter().map(|p| p.as_ptr() as *const c_void).collect();
            (self.shared.api.stream_update_params)(
                self.stream,
                ptrs.as_mut_ptr(),
                ptrs.len() as u32,
            );
        });
        *self.shared.params.lock().unwrap() = pods;
    }

    /// Return a published frame's buffer to the compositor. Once a screen gone quiet has returned
    /// the last (`HostSession::detach_retained`), a stream that may have left the compositor
    /// without a buffer (`Shared::starved`) is switched off and on: the compositor may have
    /// dropped its last frame for want of one, and Mutter and KWin send the screen as it stands to
    /// a stream that starts. How many buffers it has cannot be told here: one given back reaches
    /// it with a later frame, once it gets to it.
    pub fn release(&self, generation: u64, slot: usize) {
        self.core.locked(|| {
            let shared = &self.shared;
            let at_rest = {
                let mut buffers = shared.buffers.lock().unwrap();
                let current = shared.generation.load(Ordering::Acquire);
                let Some(pw) = release_target(&mut buffers, current, generation, slot) else {
                    return;
                };
                unsafe { (shared.api.stream_queue_buffer)(self.stream, pw) };
                buffers.iter().all(|s| !s.held)
            };
            if at_rest
                && shared.state.load(Ordering::Acquire) == PW_STREAM_STATE_STREAMING
                && shared.starved.swap(false, Ordering::AcqRel)
            {
                shared.renewing.store(true, Ordering::Release);
                for active in [false, true] {
                    unsafe { (shared.api.stream_set_active)(self.stream, active) };
                }
            }
        });
    }

    /// Return every held buffer (an idled output has no consumer for them).
    pub fn release_all(&self) {
        self.core.locked(|| {
            self.shared.starved.store(false, Ordering::Release);
            let mut buffers = self.shared.buffers.lock().unwrap();
            for s in buffers.iter_mut().filter(|s| s.held && !s.pw.is_null()) {
                s.held = false;
                unsafe { (self.shared.api.stream_queue_buffer)(self.stream, s.pw) };
            }
        });
    }

    pub fn set_active(&self, active: bool) {
        self.core
            .locked(|| unsafe { (self.shared.api.stream_set_active)(self.stream, active) });
    }

    pub fn negotiated(&self) -> Option<Negotiated> {
        *self.shared.negotiated.lock().unwrap()
    }

    pub fn errored(&self) -> bool {
        self.shared.errored.load(Ordering::Acquire)
            || self.shared.state.load(Ordering::Acquire) == PW_STREAM_STATE_ERROR
    }

    /// Whether the stream's PipeWire connection went away after it had connected; the portal
    /// session that owns it is no longer usable and has to be reopened.
    pub fn lost(&self) -> bool {
        self.shared.lost.load(Ordering::Acquire)
    }

    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// The host cursor position the last cursor meta carried, in stream pixels.
    pub fn cursor_position(&self) -> Option<(i32, i32)> {
        let v = self.shared.cursor_pos.load(Ordering::Relaxed);
        (v != i64::MIN).then_some(((v >> 32) as i32, v as i32))
    }

    /// Block up to `timeout` for the stream to reach a state where frames may flow.
    pub fn wait_negotiated(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.negotiated().is_some() || self.errored() {
                return self.negotiated().is_some();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

impl Drop for PwStream {
    fn drop(&mut self) {
        self.core.locked(|| unsafe {
            self.shared.stream.store(ptr::null_mut(), Ordering::Release);
            if !self.stream.is_null() {
                (self.shared.api.stream_disconnect)(self.stream);
                (self.shared.api.stream_destroy)(self.stream);
            }
        });
        // After the destroy, so no format callback can publish a size again.
        self.shared.sink.set_stream_size(None);
        self.shared.sink.set_monitor_scale(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hotspot change must be sent even when the cursor's pixels are unchanged.
    #[test]
    fn cursor_sprite_identity_includes_the_hotspot() {
        let pixels = [255, 0, 0, 255];
        let original = cursor_sprite_hash(&pixels, 1, 1, 0, 0);
        assert_eq!(original, cursor_sprite_hash(&pixels, 1, 1, 0, 0));
        assert_ne!(original, cursor_sprite_hash(&pixels, 1, 1, 1, 0));
        assert_ne!(original, cursor_sprite_hash(&pixels, 1, 1, 0, 1));
    }

    const PERIOD: i64 = 16_683_333;
    const NOW: i64 = 5_000_000_000_000;

    /// A buffer whose descriptor cannot be duplicated, the process having none left or the
    /// buffer carrying none, is given back rather than read: this runs in PipeWire's callback,
    /// where a panic ends the process.
    #[test]
    fn a_buffer_with_no_descriptor_is_not_imported() {
        let mut chunk: SpaChunk = unsafe { std::mem::zeroed() };
        let format = Negotiated {
            width: 16,
            height: 16,
            fourcc: FOURCC_XR24,
            modifier: None,
        };
        for kind in [SPA_DATA_MEMFD, SPA_DATA_DMABUF] {
            let mut data: SpaData = unsafe { std::mem::zeroed() };
            data.type_ = kind;
            data.fd = -1;
            data.maxsize = 16 * 16 * 4;
            data.chunk = &mut chunk;
            let mut buf: SpaBuffer = unsafe { std::mem::zeroed() };
            buf.n_datas = 1;
            buf.datas = &mut data;
            let mut slot = BufferSlot::default();
            assert!(!unsafe { import_slot(&mut slot, &buf, &format) }, "{kind}");
        }
    }

    /// A stream starts unconnected and connecting; only a transition back to unconnected from
    /// a connected or connecting state, or an error while unconnected, is a lost connection.
    #[test]
    fn a_return_to_unconnected_is_a_lost_connection() {
        assert!(!lost_connection(
            PW_STREAM_STATE_UNCONNECTED,
            PW_STREAM_STATE_UNCONNECTED,
            false
        ));
        assert!(!lost_connection(
            PW_STREAM_STATE_STREAMING,
            PW_STREAM_STATE_PAUSED,
            false
        ));
        assert!(lost_connection(
            PW_STREAM_STATE_STREAMING,
            PW_STREAM_STATE_UNCONNECTED,
            true
        ));
        assert!(lost_connection(
            PW_STREAM_STATE_PAUSED,
            PW_STREAM_STATE_UNCONNECTED,
            false
        ));
        assert!(lost_connection(
            PW_STREAM_STATE_CONNECTING,
            PW_STREAM_STATE_UNCONNECTED,
            true
        ));
        assert!(lost_connection(
            PW_STREAM_STATE_UNCONNECTED,
            PW_STREAM_STATE_UNCONNECTED,
            true
        ));
    }

    /// A buffer is readable only when every block of it is a memfd or a dmabuf; a block of no
    /// memory (`SPA_ID_INVALID`) makes it unusable.
    #[test]
    fn a_buffer_of_no_readable_memory_is_unusable() {
        let block = |type_| SpaData {
            type_,
            flags: 0,
            fd: -1,
            mapoffset: 0,
            maxsize: 0,
            data: ptr::null_mut(),
            chunk: ptr::null_mut(),
        };
        let buffer = |datas: &mut [SpaData]| SpaBuffer {
            n_metas: 0,
            n_datas: datas.len() as u32,
            metas: ptr::null_mut(),
            datas: datas.as_mut_ptr(),
        };
        let mut memfd = [block(SPA_DATA_MEMFD)];
        assert_eq!(unsafe { unusable_memory(&buffer(&mut memfd)) }, None);
        let mut planes = [block(SPA_DATA_DMABUF), block(SPA_DATA_DMABUF)];
        assert_eq!(unsafe { unusable_memory(&buffer(&mut planes)) }, None);
        let mut none = [block(u32::MAX)];
        assert_eq!(
            unsafe { unusable_memory(&buffer(&mut none)) },
            Some(u32::MAX)
        );
        let mut second = [block(SPA_DATA_DMABUF), block(1)];
        assert_eq!(unsafe { unusable_memory(&buffer(&mut second)) }, Some(1));
    }

    /// A frame kept from a stream that was replaced (a lost PipeWire connection, a stream
    /// error) is released after the new stream has published frames of its own: it must leave
    /// the new stream's buffers alone, while the new stream's own frames are released, and a
    /// frame from before a renegotiation within one stream is still ignored.
    #[test]
    fn a_frame_kept_from_a_replaced_stream_releases_no_buffer_of_its_replacement() {
        let replaced = AtomicU64::new(0);
        let kept = next_generation(&replaced);
        let replacement = AtomicU64::new(0);
        let current = next_generation(&replacement);
        let pw = ptr::NonNull::<PwBuffer>::dangling().as_ptr();
        let mut buffers = vec![BufferSlot {
            pw,
            held: true,
            ..BufferSlot::default()
        }];
        assert_eq!(
            release_target(&mut buffers, current, kept, 0),
            None,
            "the replaced stream's frame names no generation of the new stream"
        );
        assert!(buffers[0].held);
        assert_eq!(release_target(&mut buffers, current, current, 0), Some(pw));
        assert!(!buffers[0].held);
        let renegotiated = next_generation(&replacement);
        buffers[0].held = true;
        assert_eq!(release_target(&mut buffers, renegotiated, current, 0), None);
        assert!(buffers[0].held);
    }

    /// A frame that finds the compositor with no buffer beside it may not be the last it had; a
    /// slot whose buffer the stream took back counts for nothing.
    #[test]
    fn a_compositor_left_without_a_buffer_is_noticed() {
        let slot = |held| BufferSlot {
            pw: ptr::NonNull::<PwBuffer>::dangling().as_ptr(),
            held,
            ..BufferSlot::default()
        };
        let four = [slot(true), slot(false), slot(false), slot(false)];
        assert!(!leaves_none(&four, 1));
        assert!(leaves_none(&four, 2));
        let five = [
            slot(true),
            slot(true),
            slot(false),
            slot(false),
            BufferSlot::default(),
        ];
        assert!(leaves_none(&five, 1));
        assert!(!leaves_none(&five, 0));
    }

    /// A cursor meta lands at the display's union-layout origin plus its stream position
    /// scaled to the capture size, whatever the host's own layout; without known sizes it is
    /// taken at scale one from the origin.
    #[test]
    fn a_cursor_meta_is_placed_in_the_union_layout() {
        let place = CursorPlace {
            origin: (1920, 0),
            size: (4080, 2304),
            logical: (2040, 1152),
        };
        let at = host_pointer_at(place, (4080, 2304), 3000, 1000, 7);
        assert_eq!(
            (at.x, at.y, at.scale, at.motion),
            (1920.0 + 3000.0, 1000.0, 2.0, 7)
        );
        // A stream negotiated at the logical size.
        let at = host_pointer_at(place, (2040, 1152), 1500, 500, 7);
        assert_eq!((at.x, at.y), (1920.0 + 3000.0, 1000.0));
        let at = host_pointer_at(
            CursorPlace {
                origin: (100, 200),
                ..CursorPlace::default()
            },
            (0, 0),
            10,
            20,
            0,
        );
        assert_eq!((at.x, at.y, at.scale), (110.0, 220.0, 1.0));
    }

    /// Under host capture the host pointer answers alone, None before its first cursor meta
    /// included; the compositor's share is read only without a host session.
    #[test]
    fn the_host_pointer_answers_alone_under_host_capture() {
        assert_eq!(
            prefer_host_pointer(Some(Some(1)), || panic!("share read")),
            Some(1)
        );
        assert_eq!(
            prefer_host_pointer::<u8>(Some(None), || panic!("share read")),
            None
        );
        assert_eq!(prefer_host_pointer(None, || Some(2)), Some(2));
        assert_eq!(prefer_host_pointer::<u8>(None, || None), None);
    }

    /// A cursor meta claims the moves handed over by its buffer's stamp: none before the first,
    /// the newest at or before the stamp, never one sent after it.
    #[test]
    fn a_cursor_meta_claims_the_moves_sent_before_its_stamp() {
        let sent: std::collections::VecDeque<(u64, i64)> = [(3, 100), (4, 200), (7, 300)].into();
        assert_eq!(motion_at(&sent, 99), 0);
        assert_eq!(motion_at(&sent, 100), 3);
        assert_eq!(motion_at(&sent, 250), 4);
        assert_eq!(motion_at(&sent, 1000), 7);
    }

    /// The compositor's stamp stands where it is plausible; a stamp ahead of the arrival, or
    /// older than four periods, gives way to the arrival.
    #[test]
    fn a_meta_is_stamped_by_its_buffer_where_plausible() {
        let period = 4_000_000;
        assert_eq!(meta_stamp(Some(9_000_000), 10_000_000, period), 9_000_000);
        assert_eq!(meta_stamp(Some(11_000_000), 10_000_000, period), 10_000_000);
        assert_eq!(meta_stamp(Some(1_000), 20_000_000, period), 20_000_000);
        assert_eq!(meta_stamp(None, 10_000_000, period), 10_000_000);
    }

    /// Moving a display in the union layout re-places its cursor metas without renegotiating
    /// the stream, which would drop the buffers in flight.
    #[test]
    fn a_new_place_alone_does_not_renegotiate() {
        let cur = cfg(true);
        let moved = StreamConfig {
            place: CursorPlace {
                origin: (1920, 0),
                ..cur.place
            },
            ..cur.clone()
        };
        assert!(!renegotiates(&cur, &moved, true));
    }

    /// A stamp a little before its frame's arrival, later than the last, is the capture
    /// instant; each refusal falls back to the arrival, which still advances past the last.
    #[test]
    fn a_compositor_stamp_is_taken_only_where_it_is_plausible() {
        let mut stamps = Stamps::default();
        assert_eq!(
            stamps.instant(Some(NOW - 3_000_000), NOW, PERIOD),
            (NOW - 3_000_000, None)
        );
        let next = NOW + PERIOD;
        assert_eq!(
            stamps.instant(Some(NOW - 3_000_000), next, PERIOD),
            (next, Some(StampRefusal::Repeated)),
            "a stamp reused from the previous frame"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(Some(next + 1), next, PERIOD),
            (next, Some(StampRefusal::Ahead)),
            "a stamp ahead of the arrival"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(Some(next - 5 * PERIOD), next, PERIOD),
            (next, Some(StampRefusal::Stale)),
            "a stamp five frame periods old"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(Some(1_759_000_000_000_000_000), next, PERIOD),
            (next, Some(StampRefusal::Ahead)),
            "a CLOCK_REALTIME stamp"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(Some(40_000_000), next, PERIOD),
            (next, Some(StampRefusal::Stale)),
            "a stamp counted from the stream's start"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(None, next, PERIOD),
            (next, Some(StampRefusal::Missing)),
            "no stamp (the header meta absent, or zero)"
        );
        let next = next + PERIOD;
        assert_eq!(
            stamps.instant(Some(next - 2_000_000), next, PERIOD),
            (next - 2_000_000, None)
        );
    }

    /// A stamp that is plausible on its own but earlier than an arrival given to the frame
    /// before is refused too, so the instants never go back.
    #[test]
    fn the_instants_never_go_back() {
        let mut stamps = Stamps::default();
        let (first, why) = stamps.instant(None, NOW, PERIOD);
        assert_eq!((first, why), (NOW, Some(StampRefusal::Missing)));
        let (second, why) = stamps.instant(Some(NOW - 1_000_000), NOW + 1_000_000, PERIOD);
        assert_eq!(why, Some(StampRefusal::Repeated));
        assert!(second > first);
        let mut seen = Stamps::default();
        assert!(seen.first(StampRefusal::Repeated));
        assert!(!seen.first(StampRefusal::Repeated));
        assert!(seen.first(StampRefusal::Stale));
    }

    /// A tag as Mutter sends one on its virtual stream, carrying `entries`.
    fn mutter_tag(entries: &[(&str, &str)]) -> Vec<u8> {
        object(SPA_TYPE_OBJECT_PARAM_TAG, SPA_PARAM_TAG, |p| {
            prop(p, SPA_PARAM_TAG_DIRECTION, |v| {
                pod_id(v, PW_DIRECTION_OUTPUT as u32)
            });
            prop_flags(p, SPA_PARAM_TAG_INFO, SPA_POD_PROP_FLAG_HINT_DICT, |v| {
                let mut items = Vec::new();
                pod_int(&mut items, entries.len() as i32);
                for (key, value) in entries {
                    pod_string(&mut items, key);
                    pod_string(&mut items, value);
                }
                pod_prim(v, SPA_TYPE_STRUCT, &items);
            });
        })
    }

    /// Only the scale Mutter says the monitor took counts: one asked for is not one taken, and a
    /// Mutter that reads no requested scale sends no tag at all.
    #[test]
    fn the_scale_mutter_reports_is_the_one_taken() {
        let tag = mutter_tag(&[("org.gnome.mapping-id", "7"), ("org.gnome.scale", "1.5")]);
        assert_eq!(reported_scale(&tag), Some(1.5));
        assert_eq!(
            reported_scale(&mutter_tag(&[("org.gnome.scale", "2")])),
            Some(2.0)
        );
        assert_eq!(
            reported_scale(&mutter_tag(&[("org.gnome.mapping-id", "7")])),
            None
        );
        assert_eq!(reported_scale(&scale_tag(1.25)), None);
        assert_eq!(
            reported_scale(&mutter_tag(&[("org.gnome.scale", "0")])),
            None
        );
        for out_of_range in ["inf", "NaN", "5"] {
            assert_eq!(
                reported_scale(&mutter_tag(&[("org.gnome.scale", out_of_range)])),
                None
            );
        }
        assert_eq!(reported_scale(&enum_format_pods(&cfg(false))[0]), None);
    }

    /// A monitor Mutter scaled is smaller in logical pixels by the scale it reports, and the
    /// capture's own size where it reported none.
    #[test]
    fn a_scaled_monitor_is_smaller_in_logical_pixels() {
        assert_eq!(logical_size((2560, 1312), None), (2560, 1312));
        assert_eq!(logical_size((2560, 1312), Some(2.0)), (1280, 656));
        assert_eq!(logical_size((2560, 1312), Some(4.0 / 3.0)), (1920, 984));
    }

    /// The tag as Mutter reads it: a dictionary of strings, the number as C writes it.
    #[test]
    fn a_scale_goes_out_as_a_tag_after_the_formats() {
        assert_eq!(offer_pods(&cfg(false)).len(), SHM_FORMATS.len());
        let pods = offer_pods(&StreamConfig {
            scale: Some(1.25),
            ..cfg(false)
        });
        assert_eq!(pods.len(), SHM_FORMATS.len() + 1);
        let (ty, id, props) = object_props(pods.last().unwrap()).unwrap();
        assert_eq!((ty, id), (SPA_TYPE_OBJECT_PARAM_TAG, SPA_PARAM_TAG));
        let direction = find_prop(&props, SPA_PARAM_TAG_DIRECTION).unwrap();
        assert_eq!(direction.as_u32(), Some(0));
        let info = find_prop(&props, SPA_PARAM_TAG_INFO).unwrap();
        assert_eq!(info.ty, SPA_TYPE_STRUCT);
        let mut want = Vec::new();
        for (ty, payload) in [
            (SPA_TYPE_INT, &1i32.to_ne_bytes()[..]),
            (SPA_TYPE_STRING, b"org.gnome.preferred-scale\0"),
            (SPA_TYPE_STRING, b"1.25\0"),
        ] {
            want.extend((payload.len() as u32).to_ne_bytes());
            want.extend(ty.to_ne_bytes());
            want.extend(payload);
            want.resize(want.len().next_multiple_of(8), 0);
        }
        assert_eq!(info.payload, want);
    }

    /// Mutter would keep the old scale for a mode it takes for the same one, so no two scales
    /// may ask for rates within its 0.001 Hz, and none for more than a capture's that leaves room.
    #[test]
    fn a_new_scale_alone_is_a_new_mode() {
        let at = |scale| StreamConfig {
            scale,
            exact_size: true,
            ..cfg(false)
        };
        let (one, two) = (at(Some(1.0)), at(Some(2.0)));
        assert!(renegotiates(&one, &two, true));
        assert!(!renegotiates(&two, &two.clone(), true));
        assert_eq!(asked_milli(&one), one.fps_milli);
        assert_eq!(asked_milli(&at(None)), one.fps_milli);
        let scales = [
            1.0,
            1.25,
            4.0 / 3.0,
            1.5,
            5.0 / 3.0,
            1.75,
            2.0,
            2.25,
            7.0 / 3.0,
            2.5,
            8.0 / 3.0,
            2.75,
            3.0,
            3.25,
            10.0 / 3.0,
            3.5,
            11.0 / 3.0,
            3.75,
            4.0f32,
        ];
        let asked: Vec<u32> = scales.iter().map(|s| asked_milli(&at(Some(*s)))).collect();
        assert!(asked.windows(2).all(|w| w[0] >= w[1] + 2), "{asked:?}");
        assert!(asked[18] > one.fps_milli - 100);
    }

    /// At the slowest capture, 1 Hz, every scale still asks for a rate of its own, and none
    /// below Mutter's 1 Hz.
    #[test]
    fn a_new_scale_is_a_new_mode_at_one_frame_a_second() {
        let at = |scale| StreamConfig {
            scale: Some(scale),
            fps_milli: 1000,
            ..cfg(false)
        };
        let asked: Vec<u32> = [1.0, 1.25, 1.5, 2.0, 3.0, 4.0f32]
            .iter()
            .map(|s| asked_milli(&at(*s)))
            .collect();
        assert!(asked.windows(2).all(|w| w[0] >= w[1] + 2), "{asked:?}");
        assert!(asked.iter().all(|r| *r >= 1000), "{asked:?}");
    }

    #[test]
    fn exact_size_renegotiates_on_a_size_change() {
        let cur = StreamConfig {
            exact_size: true,
            ..cfg(false)
        };
        let resized = StreamConfig {
            expect: (2544, 1318),
            ..cur.clone()
        };
        assert!(renegotiates(&cur, &resized, true));
        let host_sized = StreamConfig {
            exact_size: false,
            ..resized
        };
        let cur_host = StreamConfig {
            exact_size: false,
            ..cur
        };
        assert!(!renegotiates(&cur_host, &host_sized, true));
    }

    fn cfg(zero_copy: bool) -> StreamConfig {
        StreamConfig {
            zero_copy,
            dma_formats: vec![
                (FOURCC_XR24, vec![0x0300_0000_0000_0001, 0]),
                (FOURCC_AR24, vec![0]),
            ],
            fps_milli: 59_940,
            expect: (1920, 1080),
            place: CursorPlace {
                origin: (0, 0),
                size: (1920, 1080),
                logical: (1920, 1080),
            },
            scale: None,
            exact_size: false,
            draw_cursor: false,
        }
    }

    /// A zero-copy ask lists one modifier-bearing entry per importable fourcc ahead of the
    /// plain entries, each holding the rate cap and the expected size; a CPU ask lists only
    /// the plain entries.
    #[test]
    fn enum_formats_lead_with_modifiers_when_zero_copy() {
        let pods = enum_format_pods(&cfg(true));
        assert_eq!(pods.len(), 2 + SHM_FORMATS.len());
        let (_, _, first) = object_props(&pods[0]).unwrap();
        let modifier = find_prop(&first, SPA_FORMAT_VIDEO_MODIFIER).unwrap();
        assert_eq!(
            modifier.flags,
            SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE
        );
        assert_eq!(modifier.as_i64(), Some(0x0300_0000_0000_0001));
        assert_eq!(
            find_prop(&first, SPA_FORMAT_VIDEO_FORMAT).unwrap().as_u32(),
            Some(SPA_VIDEO_FORMAT_BGRX)
        );
        assert_eq!(
            find_prop(&first, SPA_FORMAT_VIDEO_SIZE).unwrap().as_pair(),
            Some((1920, 1080))
        );
        assert_eq!(
            find_prop(&first, SPA_FORMAT_VIDEO_MAX_FRAMERATE)
                .unwrap()
                .as_pair(),
            Some((59_940, 1000))
        );
        let (_, _, plain) = object_props(&pods[2]).unwrap();
        assert!(find_prop(&plain, SPA_FORMAT_VIDEO_MODIFIER).is_none());
        let cpu = enum_format_pods(&cfg(false));
        assert_eq!(cpu.len(), SHM_FORMATS.len());
        for pod in &cpu {
            let (_, _, props) = object_props(pod).unwrap();
            assert!(find_prop(&props, SPA_FORMAT_VIDEO_MODIFIER).is_none());
        }
    }

    /// A fixated format the compositor sends back parses into geometry, fourcc, and the
    /// dmabuf decision, and the buffer params answer with the matching data type.
    #[test]
    fn fixated_format_parses_and_selects_buffer_type() {
        let fixated = object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, |p| {
            prop(p, SPA_FORMAT_MEDIA_TYPE, |v| {
                pod_id(v, SPA_MEDIA_TYPE_VIDEO)
            });
            prop(p, SPA_FORMAT_MEDIA_SUBTYPE, |v| {
                pod_id(v, SPA_MEDIA_SUBTYPE_RAW)
            });
            prop(p, SPA_FORMAT_VIDEO_FORMAT, |v| {
                pod_id(v, SPA_VIDEO_FORMAT_BGRA)
            });
            prop(p, SPA_FORMAT_VIDEO_MODIFIER, |v| {
                pod_choice_long(v, SPA_CHOICE_NONE, &[0x0300_0000_0000_0007])
            });
            prop(p, SPA_FORMAT_VIDEO_SIZE, |v| pod_rect(v, 1280, 720));
            prop(p, SPA_FORMAT_VIDEO_FRAMERATE, |v| pod_frac(v, 0, 1));
        });
        let n = parse_format(&fixated).unwrap();
        assert_eq!(
            n,
            Negotiated {
                width: 1280,
                height: 720,
                fourcc: FOURCC_AR24,
                modifier: Some(0x0300_0000_0000_0007)
            }
        );
        let params = negotiated_params(&n, true);
        let (_, _, buffers) = object_props(&params[0]).unwrap();
        assert_eq!(
            find_prop(&buffers, SPA_PARAM_BUFFERS_DATATYPE)
                .unwrap()
                .as_u32(),
            Some(1 << SPA_DATA_DMABUF)
        );
        assert_eq!(
            find_prop(&buffers, SPA_PARAM_BUFFERS_BUFFERS)
                .unwrap()
                .as_u32(),
            Some(6)
        );
        let blocks = find_prop(&buffers, SPA_PARAM_BUFFERS_BLOCKS).unwrap();
        let at = |off: usize| u32::from_ne_bytes(blocks.payload[off..off + 4].try_into().unwrap());
        // A choice of one to four blocks, past the choice and child headers: a multi-plane
        // layout's buffers are taken whole.
        assert_eq!((blocks.ty, at(0)), (SPA_TYPE_CHOICE, SPA_CHOICE_RANGE));
        assert_eq!((at(20), at(24)), (1, 4));
        let memfd = object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, |p| {
            prop(p, SPA_FORMAT_VIDEO_FORMAT, |v| {
                pod_id(v, SPA_VIDEO_FORMAT_RGBX)
            });
            prop(p, SPA_FORMAT_VIDEO_SIZE, |v| pod_rect(v, 640, 480));
        });
        let n = parse_format(&memfd).unwrap();
        assert_eq!((n.fourcc, n.modifier), (FOURCC_XB24, None));
        let params = negotiated_params(&n, false);
        let (_, _, buffers) = object_props(&params[0]).unwrap();
        assert_eq!(
            find_prop(&buffers, SPA_PARAM_BUFFERS_DATATYPE)
                .unwrap()
                .as_u32(),
            Some(1 << SPA_DATA_MEMFD)
        );
        assert_eq!(
            find_prop(&buffers, SPA_PARAM_BUFFERS_BLOCKS)
                .unwrap()
                .as_u32(),
            Some(1)
        );
        assert_eq!(shm_code(FOURCC_XR24), 1);
        assert_eq!(shm_code(FOURCC_AR24), 0);
        assert_eq!(shm_code(FOURCC_XB24), FOURCC_XB24);
    }

    /// A new preferred size alone keeps a negotiated format, but renegotiates before one stands;
    /// a new rate cap or buffer type always renegotiates.
    #[test]
    fn a_preferred_size_alone_keeps_a_negotiated_format() {
        let cur = cfg(false);
        let resized = StreamConfig {
            expect: (1280, 720),
            ..cur.clone()
        };
        assert!(!renegotiates(&cur, &resized, true));
        assert!(renegotiates(&cur, &resized, false));
        let capped = StreamConfig {
            fps_milli: 30_000,
            ..resized
        };
        assert!(renegotiates(&cur, &capped, true));
        assert!(renegotiates(&cur, &cfg(true), true));
    }

    /// The cursor meta's size range takes the fixed sizes compositors offer it at, Mutter's
    /// 384x384 and KWin's 256x256; PipeWire leaves off a meta whose offered size falls outside.
    #[test]
    fn cursor_meta_range_takes_the_compositors_sizes() {
        let n = Negotiated {
            width: 1280,
            height: 720,
            fourcc: FOURCC_XR24,
            modifier: None,
        };
        let range = negotiated_params(&n, false)
            .iter()
            .find_map(|pod| {
                let (_, _, props) = object_props(pod)?;
                if find_prop(&props, SPA_PARAM_META_TYPE)?.as_u32()? != SPA_META_CURSOR {
                    return None;
                }
                let size = find_prop(&props, SPA_PARAM_META_SIZE)?;
                let at =
                    |off: usize| u32::from_ne_bytes(size.payload[off..off + 4].try_into().unwrap());
                assert_eq!((size.ty, at(0)), (SPA_TYPE_CHOICE, SPA_CHOICE_RANGE));
                // Default, minimum, maximum, after the choice and child headers.
                Some((at(20), at(24)))
            })
            .unwrap();
        for edge in [256, 384] {
            let size = cursor_meta_size(edge, edge);
            assert!(
                range.0 <= size && size <= range.1,
                "{edge}x{edge} outside {range:?}"
            );
        }
    }
}
