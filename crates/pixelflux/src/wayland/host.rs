//! Host-capture mode: pixelflux as a CLIENT of an external Wayland compositor
//! (e.g. labwc running `WLR_BACKENDS=headless`), inverting the nested topology.
//!
//! The host compositor owns the session — one seat, one selection, one screen
//! model — and pixelflux captures and injects as a privileged-protocol client:
//! frames via `ext_image_copy_capture_v1` where the host offers it (wlroots
//! 0.19+, KWin 6.2+, cosmic) and `zwlr_screencopy_v1` (v3 `copy_with_damage`)
//! everywhere else — both damage-gated, so idle screens cost nothing
//! (`PIXELFLUX_HOST_CAPTURE=zwlr` forces the fallback); input over libei where
//! the backend grants an EIS socket, else a persistent `zwp_virtual_keyboard_v1`
//! device carrying selkies' own keymap text with `zwlr_virtual_pointer_v1`, else
//! kernel uinput devices where `/dev/uinput` is writable. Zero-copy is preserved by
//! allocating the capture buffers from pixelflux's OWN GBM device (render node —
//! no privileges): the compositor blits straight into the dmabufs the encoder
//! imports, so no CPU ever touches a frame. A host that cannot import our
//! dmabufs (other GPU, software renderer) and any run without a GPU degrade to
//! wl_shm buffers feeding the CPU encode pool.
//!
//! Every host `wl_output` maps to one selkies display id, in registry order: a
//! control thread on the primary connection owns wlr-output-management and
//! applies the whole layout (per-output custom modes plus row positions) as one
//! atomic configuration, while each output gets its own capture connection and
//! thread. Input proxies are called from the calloop thread directly
//! (wayland-client proxies are thread-safe); pointer coordinates arrive in the
//! same union-layout space selkies uses, so the virtual-pointer extent is the
//! layout's bounding box. All capture-side waits poll a wake pipe next to the
//! Wayland socket, so a resize or teardown lands immediately even while the
//! thread is parked in a `copy_with_damage` wait on a static screen.
//!
//! A host without those protocols (GNOME, KDE before ext-image-copy-capture) is captured
//! through xdg-desktop-portal instead: one RemoteDesktop session hands out a PipeWire stream per
//! monitor and takes the input the seat lacks a virtual device for (`portal`, `pwcapture`).
//! Where that portal also serves virtual sources, Mutter's DisplayConfig can place a new
//! monitor (`mutterclient`), and the host is unscaled, one display more than the host has
//! outputs grows on a virtual monitor: its own ScreenCast session opens on the display's first
//! Start, its stream is consumed at exactly the display's size (which sizes the monitor), and
//! the session closes when the display goes idle or the host session ends, removing the
//! monitor. While that display captures, the host's monitors are arranged as selkies laid the
//! displays out; otherwise they stay where the host's owner put them.
//! Each rung is chosen per capability, ordered by measured delivery cost: a socket write to the
//! compositor (libei, then the virtual-input protocols) runs about 4 us, a uinput write reaching
//! evdev about 12 us, and a portal `Notify*` D-Bus call about 2 ms, so the kernel serves as the
//! universal fallback rather than the first choice, and the portal comes last. A uinput pointer
//! declares a normalized absolute axis, since the layout extent changes while a device's range
//! cannot. Frames take the Wayland protocol where the host offers it and the portal where it does
//! not — so a
//! KWin that serves ext-image-copy-capture but no virtual pointer still gets its pointer from
//! the portal. Portal keys go by keysym, resolved from selkies' own keymap, so the host applies
//! its layout to the symbol rather than to a keycode from another layout. The compositor owns
//! the portal buffers: a dmabuf frame is imported where it lies and a memfd frame is read in
//! place, and the portal stream is asked for at most the capture's rate so no frame is
//! produced only to be dropped.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use gbm::{Device as GbmDevice, Format as GbmFormat};
use smithay::backend::allocator::Buffer as _;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::input::keyboard::xkb;
use smithay::utils::{Physical, Rectangle};
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::ZwlrOutputModeV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::encoders::vaapi::DmabufReader;
use crate::wayland::cursor::CursorSender;
use crate::wayland::eiclient::{EiInjector, KeymapSetter};
use crate::wayland::mutterclip::{self, ClipboardLink};
use crate::wayland::portal::{self, PortalSession, PortalStream};
use crate::wayland::pwcapture::{PwCore, PwStream, StreamConfig};
use crate::wayland::wlclient::{
    SyncState, bounded_roundtrip, drain_pipe, impl_sync_callback, memfd_with, socket_path,
    wait_readable2, wake_pipe, wake_write,
};

const KEYMAP_FORMAT_XKB_V1: u32 = 1;
/// Frames in flight between a capture thread and the encode tick. Two slots:
/// one being blitted by the compositor while the previous one is encoded.
const SLOTS: usize = 2;
/// How long a portal session lost while capturing is retried before giving up, and how long
/// to wait between failed attempts for a restarted PipeWire and portal backend to return.
const PORTAL_REOPEN_TIMEOUT: Duration = Duration::from_secs(5);
const PORTAL_REOPEN_RETRY: Duration = Duration::from_millis(500);

/// The generation of a retained frame the session copied out of its buffer
/// (`HostSession::detach_retained`): no capture's, so releasing it reaches no slot.
const DETACHED: u64 = u64::MAX;

/// A frame the compositor finished blitting, ready for the encoder.
pub struct HostFrame {
    pub(crate) generation: u64,
    pub(crate) slot: usize,
    /// GPU path: the filled dmabuf (Arc-backed; the buffer itself stays owned by
    /// the capture thread and is reused once the slot is released).
    pub dmabuf: Option<Dmabuf>,
    /// Software path: the shm mapping itself — the consumer converts straight
    /// out of it (one copy total); the slot is not reused until release.
    pub cpu: Option<HostCpuFrame>,
    pub width: i32,
    pub height: i32,
    pub damage: Vec<Rectangle<i32, Physical>>,
    /// The compositor's CLOCK_MONOTONIC stamp for the frame, or its arrival when the host gives none.
    pub stamp_ns: i64,
}

/// The damage rectangles kept of the frames one frame stands for; more of them count as the
/// whole frame.
const MAX_MERGED_DAMAGE: usize = 64;

impl HostFrame {
    /// Count what an outdated frame, dropped for this one, had changed as changed in this one.
    pub(crate) fn add_damage(&mut self, dropped: &[Rectangle<i32, Physical>]) {
        self.damage.extend_from_slice(dropped);
        if self.damage.len() > MAX_MERGED_DAMAGE {
            self.damage = vec![Rectangle::from_size((self.width, self.height).into())];
        }
    }

    /// Whether a consumer that imports dmabufs (`zero_copy`), or one that reads shm frames, can
    /// take this frame.
    fn suits(&self, zero_copy: Option<DmabufReader>) -> bool {
        match zero_copy {
            Some(_) => self.dmabuf.is_some(),
            None => self.cpu.is_some(),
        }
    }

    /// This frame as copied into `dmabuf`, a buffer of the capture's own: retained in its place,
    /// it holds none of the stream's buffers (`HostSession::detach_retained`).
    pub fn detached_into(&self, dmabuf: Dmabuf) -> HostFrame {
        HostFrame {
            generation: DETACHED,
            slot: 0,
            dmabuf: Some(dmabuf),
            cpu: None,
            width: self.width,
            height: self.height,
            damage: self.damage.clone(),
            stamp_ns: self.stamp_ns,
        }
    }

    /// Whether this is a copy that holds none of the stream's buffers.
    pub fn is_detached(&self) -> bool {
        self.generation == DETACHED
    }
}

/// `PIXELFLUX_HOST_TRACE` set: log every host frame's age on arrival and once encoded.
pub(crate) fn trace() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("PIXELFLUX_HOST_TRACE").is_some());
    *ON
}

/// Borrow-by-Arc view of a software frame still sitting in its shm mapping.
pub struct HostCpuFrame {
    pub(crate) map: Arc<dyn AsRef<[u8]> + Send + Sync>,
    /// First byte of the frame within the mapping.
    pub(crate) offset: usize,
    pub(crate) stride: usize,
    pub(crate) format: u32,
}

/// Source bytes-per-pixel and whether R and B swap to reach BGRA, for one announced wl_shm
/// format. The consumers downstream all read BGRA (byte order B,G,R,A), so a format is mapped by
/// where its red and blue land in memory under the little-endian byte order wayland.xml specifies:
///
/// - `Xrgb8888` / `Argb8888` (`[31:0] x:R:G:B` LE) are B,G,R,x in memory: already BGRA, no swap.
/// - `Xbgr8888` / `Abgr8888` (`[31:0] x:B:G:R` LE) are R,G,B,x in memory: swap R/B.
/// - `Bgr888` (`[23:0] B:G:R` LE) is R,G,B in memory: swap R/B (the 24-bit NVIDIA-GLES read path).
/// - `Rgb888` (`[23:0] R:G:B` LE) is B,G,R in memory: already BGR order, no swap.
///
/// The empirical NVIDIA-GLES host could not be exercised here, so `Bgr888` follows the wl_shm
/// definition literally: `[23:0] B:G:R little endian` places R in the low byte, so byte 0 is red and
/// reaching BGRA swaps R and B — the opposite of a straight copy.
fn shm_src_layout(format: u32) -> (usize, bool) {
    match format {
        f if f == wl_shm::Format::Xbgr8888 as u32 || f == wl_shm::Format::Abgr8888 as u32 => {
            (4, true)
        }
        f if f == wl_shm::Format::Bgr888 as u32 => (3, true),
        f if f == wl_shm::Format::Rgb888 as u32 => (3, false),
        _ => (4, false),
    }
}

/// Convert one source row to a BGRA destination row per `(src_bpp, swap_rb)` from
/// `shm_src_layout`: a 4-byte source either copies straight or swaps R/B keeping alpha, a 3-byte
/// source fills opaque alpha and swaps R/B only when the layout calls for it.
fn convert_shm_row(src: &[u8], dst: &mut [u8], src_bpp: usize, swap_rb: bool) {
    match (src_bpp, swap_rb) {
        (4, false) => {
            let n = dst.len().min(src.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
        (4, true) => {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
        // One 4-byte store per pixel rather than four byte stores: measured ~1.7x on a
        // 3-byte source. The 4-byte arms above vectorize better as they stand.
        (_, true) => {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                d.copy_from_slice(&[s[2], s[1], s[0], 0xff]);
            }
        }
        (_, false) => {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0)
            {
                d.copy_from_slice(&[s[0], s[1], s[2], 0xff]);
            }
        }
    }
}

impl HostCpuFrame {
    /// Convert the frame into tight BGRA rows in `dst` (sized `w*4*h`); the announced shm
    /// format decides the per-pixel conversion (compositors pick their renderer's preferred read
    /// format, e.g. 24-bit BGR on NVIDIA GLES).
    pub fn write_bgra(&self, w: i32, h: i32, dst: &mut [u8]) {
        let row = (w * 4) as usize;
        let (src_bpp, swap_rb) = shm_src_layout(self.format);
        let bytes: &[u8] = (*self.map).as_ref();
        let bytes = &bytes[self.offset.min(bytes.len())..];
        for y in 0..h as usize {
            let src_start = y * self.stride;
            let src_end = (src_start + src_bpp * w as usize).min(bytes.len());
            if src_start >= src_end || (y + 1) * row > dst.len() {
                break;
            }
            let src_row = &bytes[src_start..src_end];
            let dst_row = &mut dst[y * row..(y + 1) * row];
            convert_shm_row(src_row, dst_row, src_bpp, swap_rb);
        }
    }
}

/// One display's slice of the union layout, as selkies configured it. Slots are
/// keyed by selkies display id ('display2' is id 2 — ids are sparse); active ids
/// map onto host outputs by ascending rank.
#[derive(Clone, Copy, Default)]
struct LayoutSlot {
    want: (i32, i32),
    pos: (i32, i32),
    active: bool,
    /// The consumer imports dmabufs directly, of the layouts it reads, so the compositor
    /// blits into GPU buffers of one of them. A CPU encode path clears this and takes shm
    /// frames instead.
    zero_copy: Option<DmabufReader>,
    /// The host paints its cursor into the frames (the consumer's native cursor
    /// rendering); off, the consumer draws the cursor itself from the sprite callback.
    paint_cursor: bool,
    /// The capture's rate in millihertz, the most a portal stream is asked to deliver.
    fps_milli: u32,
    /// The scale a directly driven Mutter gives the display's monitor; None on other hosts.
    scale: Option<f32>,
}

/// What a capture thread is currently aiming at: the encoder's dimensions, the buffer
/// type its consumer can take, and whether the host paints the cursor in. A size or
/// buffer-type change forces a slot renegotiation; a cursor change reopens the ext
/// session, whose option is fixed at creation.
#[derive(Clone, Copy, PartialEq)]
struct Want {
    size: (i32, i32),
    zero_copy: Option<DmabufReader>,
    paint_cursor: bool,
    fps_milli: u32,
    scale: Option<f32>,
}

enum ToHost {
    Start {
        width: i32,
        height: i32,
        /// The display's origin in the union layout, where its cursor metas are placed.
        origin: (i32, i32),
        zero_copy: Option<DmabufReader>,
        paint_cursor: bool,
        fps_milli: u32,
        scale: Option<f32>,
    },
    /// Slot return; `generation` guards against slots recycled by a renegotiation
    /// while the consumer still held the frame.
    Release { generation: u64, slot: usize },
    /// Park the capture (display stopped) without ending the thread.
    Idle,
}

enum CtrlMsg {
    Apply { epoch: u64, slots: Vec<LayoutSlot> },
}

/// The capture thread's end of one output's frame queue: the frames not yet taken (so a wake
/// that the timer has already served is recognized as such), and the calloop wake that follows
/// every frame.
#[derive(Clone)]
pub(crate) struct FrameSink {
    pub(crate) waiting: Weak<Waiting>,
    pub(crate) wake: smithay::reexports::calloop::channel::Sender<usize>,
    pub(crate) index: usize,
    /// The output's cursor as its stream's metas describe it, for the consumer to draw.
    pub(crate) cursor: Arc<Mutex<HostCursor>>,
    /// The pixel size the output's PipeWire stream negotiated, published by its format
    /// callback (`pwcapture::Shared`) while the stream lives; the host-mode check reports it as
    /// the current output size so a capture fed by another rank's stream does not restart at
    /// the wrong mode.
    pub(crate) stream_size: Arc<Mutex<Option<(i32, i32)>>>,
    /// The scale a directly driven Mutter reports its virtual monitor took, from the
    /// `org.gnome.scale` tag on the stream (`pwcapture::reported_scale`); None until it reports
    /// one, as a Mutter that reads no requested scale never does. Injection divides by this,
    /// never by the scale asked for, which a stored configuration may override.
    pub(crate) monitor_scale: Arc<Mutex<Option<f32>>>,
}

impl FrameSink {
    /// Leave `frame` for the consumer and wake it. The frame it finds waiting is outdated and
    /// comes back, its damage added to `frame`'s, for its buffer to be returned at once: a
    /// consumer busy for a while (an encoder opening takes seconds) would otherwise pile up
    /// every buffer, and a compositor left with none drops the frame it has, for good where
    /// nothing moves after it (Mutter before 50, KWin). `Err` once the consumer is gone.
    pub(crate) fn send(&self, mut frame: HostFrame) -> Result<Option<HostFrame>, ()> {
        let waiting = self.waiting.upgrade().ok_or(())?;
        let mut waiting = waiting.lock().unwrap();
        // A frame of another kind may be the one the consumer can read (`drop_buffered`).
        let outdated = waiting.back().is_some_and(|old| {
            old.generation == frame.generation && old.dmabuf.is_some() == frame.dmabuf.is_some()
        });
        let replaced = outdated.then(|| waiting.pop_back()).flatten();
        if let Some(old) = &replaced {
            frame.add_damage(&old.damage);
        }
        waiting.push_back(frame);
        drop(waiting);
        let _ = self.wake.send(self.index);
        Ok(replaced)
    }

    /// Record the pixel size this output's PipeWire stream negotiated, `None` when it withdrew
    /// the format or ended.
    pub(crate) fn set_stream_size(&self, size: Option<(i32, i32)>) {
        *self.stream_size.lock().unwrap() = size;
    }

    /// Record the scale Mutter reports this output's virtual monitor took, `None` once the
    /// stream ended.
    pub(crate) fn set_monitor_scale(&self, scale: Option<f32>) {
        *self.monitor_scale.lock().unwrap() = scale;
    }

    /// The scale Mutter last reported for this output's virtual monitor.
    pub(crate) fn monitor_scale(&self) -> Option<f32> {
        *self.monitor_scale.lock().unwrap()
    }

    /// Apply `change` to the output's cursor, waking the consumer when what it draws changed:
    /// a move on a screen that sends no frame meanwhile must still reach the frames.
    pub(crate) fn update_cursor(&self, change: impl FnOnce(&mut HostCursor)) {
        let changed = {
            let mut cursor = self.cursor.lock().unwrap();
            let before = cursor.look();
            change(&mut cursor);
            let changed = cursor.look() != before;
            if changed {
                cursor.serial += 1;
            }
            changed
        };
        if changed {
            let _ = self.wake.send(self.index);
        }
    }
}

/// A cursor sprite from a portal stream's metas: RGBA rows of `width` pixels, premultiplied as
/// Mutter hands them (the cursor callback gets the same bytes), with the hotspot inside it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CursorSprite {
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) hot: (i32, i32),
    pub(crate) rgba: Vec<u8>,
    pub(crate) hash: u64,
}

/// One output's cursor as its portal stream's metas last described it. The consumer draws it
/// into the frames itself (`draw`) when it wants the cursor painted on a session that streams
/// it as metadata: a grown display's session asks for metadata whatever the consumer wants
/// (`session_cursor_request`), since the session cannot change its cursor mode without being
/// reopened, and reopening it would remove its virtual monitor and make another.
#[derive(Debug, Default)]
pub(crate) struct HostCursor {
    /// The consumer draws the cursor into this output's frames.
    pub(crate) draw: bool,
    /// The hotspot in the stream's pixels while the pointer is over the stream.
    pub(crate) at: Option<(i32, i32)>,
    /// The sprite, none while the host hides the cursor.
    pub(crate) sprite: Option<Arc<CursorSprite>>,
    /// Bumped by every change the consumer draws differently.
    serial: u64,
    /// The serial of the last state the consumer drew.
    seen: u64,
    /// Where the consumer last drew the sprite (frame pixels) and which one it was, for the
    /// damage the cursor leaves behind when it moves, changes, or goes.
    drawn: Option<(Rectangle<i32, Physical>, u64)>,
}

impl HostCursor {
    /// What the consumer draws: the sprite and its top-left corner, while it draws one.
    fn look(&self) -> Option<(Rectangle<i32, Physical>, u64)> {
        if !self.draw {
            return None;
        }
        let (at, sprite) = self.at.zip(self.sprite.as_ref())?;
        Some((
            Rectangle::new(
                (at.0 - sprite.hot.0, at.1 - sprite.hot.1).into(),
                (sprite.width, sprite.height).into(),
            ),
            sprite.hash,
        ))
    }

    /// The cursor a frame of `size` pixels draws now, and the damage since the frame that was
    /// drawn last: the old and new places of a cursor that moved, changed sprite, or went.
    pub(crate) fn frame(&self, size: (i32, i32)) -> CursorFrame {
        let look = self.look();
        let full = Rectangle::<i32, Physical>::from_size(size.into());
        let damage = if look == self.drawn {
            Vec::new()
        } else {
            [self.drawn, look]
                .into_iter()
                .flatten()
                .filter_map(|(r, _)| r.intersection(full))
                .collect()
        };
        CursorFrame {
            sprite: look
                .and(self.sprite.clone())
                .zip(look.map(|(r, _)| (r.loc.x, r.loc.y))),
            damage,
            look,
            serial: self.serial,
        }
    }

    /// Record that the consumer drew `frame` (or found nothing to draw again).
    pub(crate) fn drew(&mut self, frame: &CursorFrame) {
        self.drawn = frame.look;
        self.seen = self.seen.max(frame.serial);
    }

    /// Whether a change the consumer has not drawn yet is waiting.
    fn pending(&self) -> bool {
        self.serial != self.seen
    }
}

/// The cursor one host frame draws (`HostCursor::frame`).
#[derive(Debug, Default)]
pub struct CursorFrame {
    /// The sprite and the frame pixel its top-left corner lands on, while one is drawn.
    pub(crate) sprite: Option<(Arc<CursorSprite>, (i32, i32))>,
    /// The frame's rectangles the cursor changed since the frame drawn before, clipped to it.
    pub damage: Vec<Rectangle<i32, Physical>>,
    look: Option<(Rectangle<i32, Physical>, u64)>,
    serial: u64,
}

impl CursorFrame {
    /// Blend the sprite into a BGRA frame of `size` pixels with `stride` bytes per row,
    /// clipped to the frame.
    pub fn blend_bgra(&self, frame: &mut [u8], stride: usize, size: (i32, i32)) {
        let Some((sprite, (x0, y0))) = self.sprite.as_ref() else {
            return;
        };
        for y in 0..sprite.height {
            let ty = y0 + y;
            if ty < 0 || ty >= size.1 {
                continue;
            }
            for x in 0..sprite.width {
                let tx = x0 + x;
                if tx < 0 || tx >= size.0 {
                    continue;
                }
                let src = ((y * sprite.width + x) * 4) as usize;
                let off = ty as usize * stride + tx as usize * 4;
                let (Some(px), Some(dst)) =
                    (sprite.rgba.get(src..src + 4), frame.get_mut(off..off + 4))
                else {
                    continue;
                };
                crate::encoders::overlay::blend_pixel_premultiplied(
                    dst, px[0], px[1], px[2], px[3],
                );
            }
        }
    }

    /// The sprite and its top-left corner in the frame, for a GPU composite.
    pub(crate) fn sprite(&self) -> Option<(&CursorSprite, (i32, i32))> {
        self.sprite.as_ref().map(|(s, at)| (&**s, *at))
    }
}

/// Outcome ledger for layout requests: every Apply carries an epoch, and the
/// control thread records whether the newest one it processed was realized by
/// the host. A request is answered once `decided` has caught up to its epoch;
/// a newer request subsumes an older one (the layout map is cumulative), so
/// the newest verdict stands for every epoch at or below it. Polled, never
/// waited on: the session side reads it from its own loop.
#[derive(Default)]
struct LayoutLedger {
    epoch: u64,
    decided: u64,
    realized: bool,
}

impl LayoutLedger {
    /// Number the next request.
    fn issue(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch
    }

    /// Record the host's verdict on `epoch` (ignored if a newer one is already in).
    fn decide(&mut self, epoch: u64, realized: bool) {
        if epoch > self.decided {
            self.decided = epoch;
            self.realized = realized;
        }
    }

    /// The verdict covering `epoch`: `None` while the host has not answered it yet.
    fn outcome(&self, epoch: u64) -> Option<bool> {
        (self.decided >= epoch).then_some(self.realized)
    }
}

/// Bound for one layout application on the control thread: a host that has not answered by
/// then is settled without it, and the session follows whatever mode the host announces.
pub const LAYOUT_DEADLINE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Control connection: seat + virtual input devices + wlr-output-management.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CtrlState {
    seat: Option<wl_seat::WlSeat>,
    vk_mgr: Option<ZwpVirtualKeyboardManagerV1>,
    vptr_mgr: Option<ZwlrVirtualPointerManagerV1>,
    has_screencopy: bool,
    has_ext_capture: bool,
    has_ext_source: bool,
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
    /// The registry global of each entry of `outputs`, to forget a removed one.
    output_globals: Vec<u32>,
    /// Current mode per output, registry-indexed and shared with the session:
    /// when the host keeps its own size (refused or unmanageable layout), the
    /// capture follows this instead of gating on the size it asked for.
    sizes: Arc<Mutex<Vec<(i32, i32)>>>,
    /// Layout position per output, registry-indexed and shared with the session: an
    /// arranged host moves its outputs, and the pointer aims by where they are now.
    positions: Arc<Mutex<Vec<(i32, i32)>>>,
    /// Integer scale per output, registry-indexed.
    scales: Vec<i32>,
    /// Registry indices in display order (natural name sort — registry
    /// announcement order is not guaranteed to match output creation order).
    order: Vec<usize>,
    output_mgr: Option<ZwlrOutputManagerV1>,
    /// The session grows a display on a virtual monitor, which only Mutter's DisplayConfig
    /// places: the host's monitors are arranged there while that display captures, and
    /// otherwise left where the host's owner put them.
    arrange_grown: bool,
    heads: Vec<(ZwlrOutputHeadV1, Option<String>)>,
    om_serial: Option<u32>,
    cfg_result: Option<bool>,
    cfg_canceled: bool,
    sync_done: bool,
}

/// Natural sort key for an output name: text prefix plus trailing number, so
/// HEADLESS-2 orders before HEADLESS-10. Unnamed outputs keep registry order
/// after every named one.
fn output_order_key(name: Option<&String>, registry_idx: usize) -> (bool, String, u64, usize) {
    match name {
        Some(n) => {
            let digits_at = n
                .rfind(|c: char| !c.is_ascii_digit())
                .map(|i| i + 1)
                .unwrap_or(0);
            let num = n[digits_at..].parse::<u64>().unwrap_or(0);
            (false, n[..digits_at].to_string(), num, registry_idx)
        }
        None => (true, String::new(), 0, registry_idx),
    }
}

impl SyncState for CtrlState {
    fn sync_done_mut(&mut self) -> &mut bool {
        &mut self.sync_done
    }
}
impl_sync_callback!(CtrlState);

impl Dispatch<wl_registry::WlRegistry, ()> for CtrlState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            forget_output(&state.output_globals, &mut state.outputs, name);
            return;
        }
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()))
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.vk_mgr = Some(registry.bind(name, 1, qh, ()))
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.vptr_mgr = Some(registry.bind(name, version.min(2), qh, ()))
                }
                "zwlr_screencopy_manager_v1" if version >= 3 => state.has_screencopy = true,
                "ext_image_copy_capture_manager_v1" => state.has_ext_capture = true,
                "ext_output_image_capture_source_manager_v1" => state.has_ext_source = true,
                "wl_output" => {
                    let idx = state.outputs.len();
                    let out = registry.bind(name, version.min(4), qh, idx);
                    state.outputs.push((out, None));
                    state.output_globals.push(name);
                }
                "zwlr_output_manager_v1" => state.output_mgr = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! impl_output_name {
    ($t:ty) => {
        impl Dispatch<wl_output::WlOutput, usize> for $t {
            fn event(
                state: &mut Self,
                _: &wl_output::WlOutput,
                event: wl_output::Event,
                idx: &usize,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let wl_output::Event::Name { name } = event {
                    if let Some(o) = state.outputs.get_mut(*idx) {
                        o.1 = Some(name);
                    }
                }
            }
        }
    };
}
impl Dispatch<wl_output::WlOutput, usize> for CtrlState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => {
                if let Some(o) = state.outputs.get_mut(*idx) {
                    o.1 = Some(name);
                }
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags
                .into_result()
                .is_ok_and(|f| f.contains(wl_output::Mode::Current)) =>
            {
                let mut sizes = state.sizes.lock().unwrap();
                if sizes.len() <= *idx {
                    sizes.resize(*idx + 1, (0, 0));
                }
                sizes[*idx] = (width, height);
            }
            wl_output::Event::Geometry { x, y, .. } => {
                let mut positions = state.positions.lock().unwrap();
                if positions.len() <= *idx {
                    positions.resize(*idx + 1, (0, 0));
                }
                positions[*idx] = (x, y);
            }
            wl_output::Event::Scale { factor } => {
                if state.scales.len() <= *idx {
                    state.scales.resize(*idx + 1, 1);
                }
                state.scales[*idx] = factor.max(1);
            }
            _ => {}
        }
    }
}

delegate_noop!(CtrlState: ignore wl_seat::WlSeat);
delegate_noop!(CtrlState: ZwpVirtualKeyboardManagerV1);
delegate_noop!(CtrlState: ZwpVirtualKeyboardV1);
delegate_noop!(CtrlState: ZwlrVirtualPointerManagerV1);
delegate_noop!(CtrlState: ZwlrVirtualPointerV1);
delegate_noop!(CtrlState: ignore ZwlrOutputModeV1);
delegate_noop!(CtrlState: ZwlrOutputConfigurationHeadV1);

impl Dispatch<ZwlrOutputManagerV1, ()> for CtrlState {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => state.heads.push((head, None)),
            zwlr_output_manager_v1::Event::Done { serial } => state.om_serial = Some(serial),
            _ => {}
        }
    }

    wayland_client::event_created_child!(CtrlState, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for CtrlState {
    fn event(
        state: &mut Self,
        head: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_head_v1::Event::Name { name } => {
                if let Some(h) = state.heads.iter_mut().find(|(h, _)| h.id() == head.id()) {
                    h.1 = Some(name);
                }
            }
            zwlr_output_head_v1::Event::Finished => {
                state.heads.retain(|(h, _)| h.id() != head.id());
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(CtrlState, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for CtrlState {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_configuration_v1::Event::Succeeded => state.cfg_result = Some(true),
            zwlr_output_configuration_v1::Event::Failed => state.cfg_result = Some(false),
            zwlr_output_configuration_v1::Event::Cancelled => state.cfg_canceled = true,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Capture connections: one per host output (screencopy + buffer allocation).
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CaptureState {
    shm: Option<wl_shm::WlShm>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    screencopy: Option<ZwlrScreencopyManagerV1>,
    ext_capture: Option<ExtImageCopyCaptureManagerV1>,
    ext_source_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
    // Per-frame capture negotiation/results: the buffer types screencopy offered, as
    // (fourcc, width, height) for dmabuf and (format, width, height, stride) for shm.
    announce_dmabuf: Option<(u32, i32, i32)>,
    announce_shm: Option<(u32, i32, i32, i32)>,
    buffer_done: bool,
    damage: Vec<Rectangle<i32, Physical>>,
    ready: bool,
    failed: bool,
    sync_done: bool,
    // Non-immed zwp_linux_buffer_params result: the host either delivered a
    // wl_buffer for our dmabuf or refused the import.
    params_created: Option<wayland_client::protocol::wl_buffer::WlBuffer>,
    params_failed: bool,
    // ext session constraints stream in flight; `done` seals it into the committed
    // set and bumps the serial (a new set arrives whenever the output changes).
    ext_pending_size: Option<(i32, i32)>,
    ext_pending_shm: Vec<u32>,
    ext_pending_dma: Vec<(u32, Vec<u64>)>,
    ext_size: Option<(i32, i32)>,
    ext_shm_formats: Vec<u32>,
    ext_dma_formats: Vec<(u32, Vec<u64>)>,
    ext_serial: u64,
    ext_stopped: bool,
    ext_fail_reason: Option<ext_image_copy_capture_frame_v1::FailureReason>,
}

impl CaptureState {
    fn reset_frame(&mut self) {
        self.announce_dmabuf = None;
        self.announce_shm = None;
        self.buffer_done = false;
        self.damage.clear();
        self.ready = false;
        self.failed = false;
        self.ext_fail_reason = None;
    }
}

impl SyncState for CaptureState {
    fn sync_done_mut(&mut self) -> &mut bool {
        &mut self.sync_done
    }
}
impl_sync_callback!(CaptureState);
impl_output_name!(CaptureState);

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "zwp_linux_dmabuf_v1" if version >= 3 => {
                    state.dmabuf = Some(registry.bind(name, 3, qh, ()))
                }
                "zwlr_screencopy_manager_v1" if version >= 3 => {
                    state.screencopy = Some(registry.bind(name, 3, qh, ()))
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.ext_capture = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.ext_source_mgr = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_output" => {
                    let idx = state.outputs.len();
                    let out = registry.bind(name, version.min(4), qh, idx);
                    state.outputs.push((out, None));
                }
                _ => {}
            }
        }
    }
}

delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wayland_client::protocol::wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ZwlrScreencopyManagerV1);
delegate_noop!(CaptureState: ExtImageCopyCaptureManagerV1);
delegate_noop!(CaptureState: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(CaptureState: ExtImageCaptureSourceV1);

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => {
                state.ext_pending_size = Some((width as i32, height as i32));
            }
            Event::ShmFormat { format } => {
                let raw = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(u) => u,
                };
                state.ext_pending_shm.push(raw);
            }
            Event::DmabufDevice { .. } => {
                // Buffers are allocated from pixelflux's own render node, like the
                // wlr-screencopy path; a cross-device host fails the dmabuf import
                // and the shm formats below still apply.
            }
            Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_ne_bytes(*c))
                    .collect();
                state.ext_pending_dma.push((format, mods));
            }
            Event::Done => {
                state.ext_size = state.ext_pending_size.take();
                state.ext_shm_formats = std::mem::take(&mut state.ext_pending_shm);
                state.ext_dma_formats = std::mem::take(&mut state.ext_pending_dma);
                state.ext_serial += 1;
            }
            Event::Stopped => state.ext_stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                state
                    .damage
                    .push(Rectangle::new((x, y).into(), (width, height).into()));
            }
            Event::Ready => state.ready = true,
            Event::Failed { reason } => {
                state.failed = true;
                if let WEnum::Value(r) = reason {
                    state.ext_fail_reason = Some(r);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: <ZwpLinuxDmabufV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // format/modifier advertisements: the allocation follows the screencopy
        // frame's announcement instead.
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.params_created = Some(buffer);
            }
            zwp_linux_buffer_params_v1::Event::Failed => state.params_failed = true,
            _ => {}
        }
    }

    fn event_created_child(
        _opcode: u16,
        qhandle: &QueueHandle<Self>,
    ) -> std::sync::Arc<dyn wayland_client::backend::ObjectData> {
        qhandle.make_data::<wayland_client::protocol::wl_buffer::WlBuffer, _>(())
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(f),
                width,
                height,
                stride,
            } => {
                state.announce_shm = Some((f as u32, width as i32, height as i32, stride as i32));
            }
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state.announce_dmabuf = Some((format, width as i32, height as i32));
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => state.buffer_done = true,
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                state.damage.push(Rectangle::new(
                    (x as i32, y as i32).into(),
                    (width as i32, height as i32).into(),
                ));
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => state.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

enum SlotBuffer {
    Gpu {
        _bo: gbm::BufferObject<()>,
        dmabuf: Dmabuf,
        wl: wayland_client::protocol::wl_buffer::WlBuffer,
    },
    Cpu {
        _pool: wl_shm_pool::WlShmPool,
        map: Arc<memmap2::MmapMut>,
        stride: i32,
        format: u32,
        wl: wayland_client::protocol::wl_buffer::WlBuffer,
    },
}

/// Release the host proxies a slot created. Dropping a wayland-client proxy sends no request,
/// so without this every resize or buffer-type switch strands the slot's `wl_buffer` — and, on the
/// shm path, its `wl_shm_pool` — in the host compositor for the connection's lifetime. The buffer is
/// destroyed before the pool it was created from.
impl Drop for SlotBuffer {
    fn drop(&mut self) {
        match self {
            SlotBuffer::Gpu { wl, .. } => wl.destroy(),
            SlotBuffer::Cpu { _pool, wl, .. } => {
                wl.destroy();
                _pool.destroy();
            }
        }
    }
}

/// The frames of an output the consumer has yet to take: the newest of each stream generation
/// and buffer kind (`FrameSink::send`).
pub(crate) type Waiting = Mutex<std::collections::VecDeque<HostFrame>>;

/// One host output's calloop-side handle: control channel, wake pipe, frames.
struct OutputHandle {
    to_thread: Sender<ToHost>,
    wake: OwnedFd,
    waiting: Arc<Waiting>,
    /// Newest frame, kept (slot and all) until replaced so an IDR request on a
    /// static screen can re-encode current content like compositor mode does.
    retained: Mutex<Option<HostFrame>>,
    name: Option<String>,
    /// The output's cursor, which its portal stream updates (`FrameSink::cursor`).
    cursor: Arc<Mutex<HostCursor>>,
    /// The output's stream-buffer pixel size, which its portal stream updates
    /// (`FrameSink::stream_size`).
    stream_size: Arc<Mutex<Option<(i32, i32)>>>,
    /// The scale Mutter reports its virtual monitor took (`FrameSink::monitor_scale`).
    monitor_scale: Arc<Mutex<Option<f32>>>,
    /// Whether this host monitor's frames come through the session's portal stream, whose
    /// negotiated size is the only current mode it can report. A grown display's monitor takes
    /// its size from the display instead.
    portal_capture: bool,
}

impl OutputHandle {
    fn send(&self, msg: ToHost) {
        let _ = self.to_thread.send(msg);
        wake_write(self.wake.as_raw_fd());
    }

    /// Hand every buffered frame back to the pool but the newest that `keep` takes, which stays
    /// retained; dropping one silently would wedge its slot until the next renegotiation.
    fn drop_buffered(&self, keep: impl Fn(&HostFrame) -> bool) {
        let mut retained = self.retained.lock().unwrap();
        let queued = std::mem::take(&mut *self.waiting.lock().unwrap());
        let mut newest = None;
        for frame in retained.take().into_iter().chain(queued) {
            let stale = if keep(&frame) {
                newest.replace(frame)
            } else {
                Some(frame)
            };
            if let Some(HostFrame {
                generation, slot, ..
            }) = stale
            {
                self.send(ToHost::Release { generation, slot });
            }
        }
        *retained = newest;
    }
}

#[derive(Clone, Copy)]
struct SerializedMods {
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
}

#[derive(Default)]
struct HostKeyboardState {
    state: Option<xkb::State>,
    pressed: std::collections::HashSet<u32>,
}

impl HostKeyboardState {
    fn set_keymap(&mut self, text: &str) -> Option<SerializedMods> {
        let keymap = crate::wayland::keymap::compile_keymap(text)?;
        // Latched, locked, and the locked layout live in the xkb state rather than the
        // pressed set, so they are read off the outgoing state and seeded back once the
        // held keys are replayed; without this a keymap swap drops CapsLock and a locked
        // group, and the modifiers() that follows clears them on the host.
        let carried = self.state.as_ref().map(|s| {
            (
                s.serialize_mods(xkb::STATE_MODS_LATCHED),
                s.serialize_mods(xkb::STATE_MODS_LOCKED),
                s.serialize_layout(xkb::STATE_LAYOUT_LOCKED),
            )
        });
        let mut state = xkb::State::new(&keymap);
        for &keycode in &self.pressed {
            state.update_key(xkb::Keycode::new(keycode), xkb::KeyDirection::Down);
        }
        if let Some((latched, locked, layout)) = carried {
            let depressed = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
            state.update_mask(depressed, latched, locked, 0, 0, layout);
        }
        let mods = Self::serialize(&state);
        self.state = Some(state);
        Some(mods)
    }

    fn update_key(&mut self, xkb_keycode: u32, pressed: bool) -> Option<SerializedMods> {
        // A key can only move a state that exists; with no keymap the caller sends no key
        // event, so the pressed set must not record the transition either.
        self.state.as_ref()?;
        let changed = if pressed {
            self.pressed.insert(xkb_keycode)
        } else {
            self.pressed.remove(&xkb_keycode)
        };
        if !changed {
            return None;
        }
        let state = self.state.as_mut()?;
        state.update_key(
            xkb::Keycode::new(xkb_keycode),
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        );
        Some(Self::serialize(state))
    }

    /// The keysym `xkb_keycode` carries at the base level of the effective layout, if any.
    fn base_keysym(&self, xkb_keycode: u32) -> Option<u32> {
        let state = self.state.as_ref()?;
        let layout = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        let sym = state
            .get_keymap()
            .key_get_syms_by_level(xkb::Keycode::new(xkb_keycode), layout, 0)
            .first()?
            .raw();
        (sym != 0).then_some(sym)
    }

    fn serialize(state: &xkb::State) -> SerializedMods {
        SerializedMods {
            depressed: state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        }
    }
}

/// The calloop-side session: input proxies plus one capture handle per output.
pub struct HostSession {
    conn: Connection,
    vk: Option<ZwpVirtualKeyboardV1>,
    keyboard: Mutex<HostKeyboardState>,
    vptr: Option<ZwlrVirtualPointerV1>,
    /// Kernel input devices, taken where `/dev/uinput` can serve them and the
    /// compositor offers neither libei nor a virtual keyboard or pointer, ahead
    /// of the portal's own methods.
    uinput: Option<crate::uinput::Pair>,
    /// The kernel tablet browsers' pens reach the host by, where `/dev/uinput` serves one: no
    /// compositor protocol, libei or portal carries a tablet.
    pen: Option<Mutex<crate::uinput::Pen>>,
    /// The portal session when frames or an input device come through xdg-desktop-portal.
    portal: Option<Arc<PortalCtl>>,
    /// The grown display's own portal session, on the virtual monitor it exists by.
    grown: Option<Arc<PortalCtl>>,
    /// Whether that monitor takes its scale from its stream (`portal::mutter_session_offered`).
    scales_monitor: bool,
    /// The host's socket, as the app compositor's clipboard calls are matched against it.
    socket: String,
    /// The clipboard Mutter's own sessions carry in turn, where they offer one
    /// (`portal::MutterOffers::carries_clipboard`). It is the host's rather than a session's:
    /// sessions open and close with the pages, and a write or a watch outlives them.
    clipboard: Option<Arc<mutterclip::Hub>>,
    /// Output geometry by rank, pairing portal streams with outputs.
    geoms: Vec<OutputGeom>,
    ctrl_tx: Sender<CtrlMsg>,
    ctrl_wake: OwnedFd,
    outputs: Vec<OutputHandle>,
    layout: Mutex<std::collections::BTreeMap<u32, LayoutSlot>>,
    /// Rank -> registry index, for looking a display's host output up in `sizes`.
    order: Vec<usize>,
    sizes: Arc<Mutex<Vec<(i32, i32)>>>,
    /// Each host output's layout position as the host last announced it, registry-indexed.
    positions: Arc<Mutex<Vec<(i32, i32)>>>,
    layouts: Arc<Mutex<LayoutLedger>>,
    alive: Arc<AtomicBool>,
    /// A finger's scroll the uinput wheels have not taken yet, in pixels (`pointer_scroll`).
    scroll_carry: Mutex<(f64, f64)>,
    /// Fractional uinput wheel turns in axis units, horizontal and vertical, retained for this session.
    wheel_carry: Mutex<(f64, f64)>,
    /// The union-layout point the last absolute motion went to, whose output's scale a
    /// finger's scroll is taken by (`pointer_scroll`).
    pointer_at: Mutex<(f64, f64)>,
}

impl HostSession {
    /// Connect to `display`, bring up input devices, enumerate the host's
    /// outputs, and spawn one capture thread per output, and one more for a
    /// display grown on a portal virtual monitor where the host allows it (each
    /// idle until [`start_capture`]), plus the layout-control thread. A host with no
    /// `wl_output` is captured only where Mutter's own session is offered
    /// ([`portal::mutter_session_offered`]): its grown display is then the only output, paired
    /// with input as rank 0. `gbm_path` (this
    /// process's render node) enables the zero-copy path; `frame_wake` is told the
    /// output index every time a capture thread queues a frame.
    pub fn connect(
        display: &str,
        gbm_path: Option<std::path::PathBuf>,
        frame_wake: smithay::reexports::calloop::channel::Sender<usize>,
        dma_formats: Vec<(u32, Vec<u64>)>,
        cursor_tx: CursorSender,
    ) -> Result<Self, String> {
        let path = socket_path(display).ok_or("XDG_RUNTIME_DIR is unset")?;
        let stream = UnixStream::connect(&path).map_err(|e| format!("connect {path}: {e}"))?;
        let conn = Connection::from_socket(stream).map_err(|e| format!("wayland setup: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = CtrlState::default();
        bounded_roundtrip(&conn, &mut queue, &mut state)?;

        let seat = state
            .seat
            .clone()
            .ok_or("host compositor advertises no wl_seat")?;
        let native_capture =
            state.has_screencopy || (state.has_ext_capture && state.has_ext_source);
        let direct_only = state.outputs.is_empty();
        let mut offers = portal::MutterOffers::default();
        if direct_only {
            if native_capture {
                return Err("host compositor has no wl_output".into());
            }
            offers = crate::wayland::mutterclient::available()
                .then_some(())
                .ok_or_else(|| "org.gnome.Mutter.DisplayConfig does not answer".to_string())
                .and_then(|()| portal::mutter_session_offered())
                .map_err(|why| format!("host compositor has no wl_output ({why})"))?;
        }
        let clipboard = offers
            .carries_clipboard
            .then(Arc::<mutterclip::Hub>::default);
        let portal_devices = if state.vk_mgr.is_none() {
            portal::DEVICE_KEYBOARD
        } else {
            0
        } | if state.vptr_mgr.is_none() {
            portal::DEVICE_POINTER
        } else {
            0
        };
        let portal = if direct_only {
            None
        } else if !native_capture || portal_devices != 0 {
            match PortalSession::probe() {
                Ok(()) => Some(PortalCtl::spawn(!native_capture, portal_devices)),
                Err(_) if native_capture => None,
                Err(why) => {
                    return Err(format!(
                        "host compositor offers neither ext-image-copy-capture nor zwlr_screencopy_manager_v1 (v3), and no xdg-desktop-portal answers on the session bus ({why})"
                    ));
                }
            }
        } else {
            None
        };
        if direct_only {
            println!(
                "[HostCapture] host has no monitor; one display grows on a virtual monitor through Mutter's own ScreenCast and RemoteDesktop API."
            );
        } else if !native_capture {
            println!(
                "[HostCapture] host offers no capture protocol; frames come through the xdg-desktop-portal ScreenCast."
            );
        }

        let base_keymap = crate::wayland::vkclient::us_base_text();
        let vk = match &state.vk_mgr {
            Some(mgr) => {
                let vk = mgr.create_virtual_keyboard(&seat, &qh, ());
                // A keymap must precede any key event; selkies replaces this with
                // its managed keymap through the ABI as soon as it starts.
                if let Some(text) = base_keymap {
                    let mut data = text.as_bytes().to_vec();
                    data.push(0);
                    let fd = memfd_with(&data)?;
                    vk.keymap(KEYMAP_FORMAT_XKB_V1, fd.as_fd(), data.len() as u32);
                }
                Some(vk)
            }
            None => {
                eprintln!(
                    "[HostCapture] no zwp_virtual_keyboard_manager_v1: keyboard {}.",
                    if direct_only {
                        "goes through Mutter's remote-desktop session"
                    } else if portal.is_some() {
                        "goes through the portal by keysym"
                    } else {
                        "injection disabled"
                    }
                );
                None
            }
        };
        let vptr = match &state.vptr_mgr {
            Some(mgr) => Some(mgr.create_virtual_pointer(Some(&seat), &qh, ())),
            None => {
                eprintln!(
                    "[HostCapture] no zwlr_virtual_pointer_manager_v1: pointer {}.",
                    if direct_only {
                        "goes through Mutter's remote-desktop session"
                    } else if portal.is_some() {
                        "goes through the portal"
                    } else {
                        "injection disabled"
                    }
                );
                None
            }
        };
        // Second round-trip: wl_output v4 name events and output-management heads.
        bounded_roundtrip(&conn, &mut queue, &mut state)?;

        let alive = Arc::new(AtomicBool::new(true));
        let mut order: Vec<usize> = (0..state.outputs.len()).collect();
        order.sort_by_key(|&i| output_order_key(state.outputs[i].1.as_ref(), i));
        let names: Vec<Option<String>> =
            order.iter().map(|&i| state.outputs[i].1.clone()).collect();
        let geoms: Vec<OutputGeom> = {
            let sizes = state.sizes.lock().unwrap();
            let positions = state.positions.lock().unwrap();
            order
                .iter()
                .map(|&i| {
                    let scale = state.scales.get(i).copied().unwrap_or(1).max(1);
                    let size = sizes.get(i).copied().unwrap_or((0, 0));
                    OutputGeom {
                        mode: size,
                        pos: positions.get(i).copied().unwrap_or((0, 0)),
                        logical: (size.0 / scale, size.1 / scale),
                    }
                })
                .collect()
        };
        state.order = order;
        println!(
            "[HostCapture] host outputs: {}.",
            names
                .iter()
                .enumerate()
                .map(|(i, n)| format!("{i}={}", n.as_deref().unwrap_or("?")))
                .collect::<Vec<_>>()
                .join(", ")
        );

        let grow = (portal.is_some() || direct_only)
            && !native_capture
            && host_capacity(
                names.len(),
                direct_only || PortalSession::virtual_available(),
                crate::wayland::mutterclient::available(),
                state.scales.iter().all(|s| *s <= 1),
            ) > names.len();
        if grow {
            println!("[HostCapture] one more display can grow on a portal virtual monitor.");
        }
        state.arrange_grown = grow;
        let mut outputs = Vec::new();
        let mut grown_ctl = None;
        for i in 0..names.len() + usize::from(grow) {
            let name = names.get(i).cloned().flatten();
            let grown = i >= names.len();
            let (wake_rd, wake_wr) = wake_pipe()?;
            let (to_thread, from_main) = std::sync::mpsc::channel::<ToHost>();
            let waiting = Arc::new(Waiting::default());
            let cursor = Arc::new(Mutex::new(HostCursor::default()));
            let stream_size = Arc::new(Mutex::new(None));
            let monitor_scale = Arc::new(Mutex::new(None));
            let sink = FrameSink {
                waiting: Arc::downgrade(&waiting),
                wake: frame_wake.clone(),
                index: i,
                cursor: cursor.clone(),
                stream_size: stream_size.clone(),
                monitor_scale: monitor_scale.clone(),
            };
            let display = display.to_string();
            let expect = name.clone();
            let gbm_path = gbm_path.clone();
            let alive = alive.clone();
            let portal_ctl = if grown {
                let ctl = if direct_only {
                    PortalCtl::spawn_mutter(portal_devices, clipboard.clone())
                } else {
                    PortalCtl::spawn_virtual()
                };
                grown_ctl = Some(ctl.clone());
                Some(ctl)
            } else {
                portal.clone().filter(|_| !native_capture)
            };
            let portal_capture = portal_ctl.is_some() && !grown;
            let (dma_formats, cursor_tx, geoms) = (
                dma_formats.clone(),
                cursor_tx.clone(),
                if grown {
                    vec![OutputGeom::default()]
                } else {
                    geoms.clone()
                },
            );
            std::thread::Builder::new()
                .name(format!("pf-host-cap{i}"))
                .spawn(move || {
                    crate::boost_thread_priority(-10);
                    let outcome = match portal_ctl {
                        Some(ctl) => portal_capture_loop(
                            i,
                            ctl,
                            from_main,
                            sink,
                            cursor_tx,
                            dma_formats,
                            geoms,
                        ),
                        None => {
                            capture_loop(&display, i, expect, gbm_path, from_main, wake_rd, sink)
                        }
                    };
                    if let Err(e) = outcome {
                        eprintln!("[HostCapture] output {i} capture ended: {e}");
                    }
                    if i == 0 {
                        alive.store(false, Ordering::Relaxed);
                    }
                })
                .map_err(|e| format!("spawn: {e}"))?;
            outputs.push(OutputHandle {
                to_thread,
                wake: wake_wr,
                waiting,
                retained: Mutex::new(None),
                name,
                cursor,
                stream_size,
                monitor_scale,
                portal_capture,
            });
        }

        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<CtrlMsg>();
        let (ctrl_wake_rd, ctrl_wake) = wake_pipe()?;
        let order_for_session = state.order.clone();
        let sizes = state.sizes.clone();
        let positions = state.positions.clone();
        let layouts = Arc::new(Mutex::new(LayoutLedger::default()));
        {
            let conn = conn.clone();
            let ledger = layouts.clone();
            let alive = alive.clone();
            std::thread::Builder::new()
                .name("pf-host-ctrl".into())
                .spawn(move || {
                    control_loop(conn, queue, state, ctrl_rx, ctrl_wake_rd, ledger);
                    // The primary connection carries the virtual keyboard and pointer: its
                    // end is the session's end, whatever the capture threads still do.
                    alive.store(false, Ordering::Relaxed);
                })
                .map_err(|e| format!("spawn: {e}"))?;
        }

        let (portal, geoms) = if direct_only {
            (grown_ctl.clone(), vec![OutputGeom::default()])
        } else {
            (portal, geoms)
        };
        let layout = Mutex::new(std::collections::BTreeMap::new());
        let mut keyboard = HostKeyboardState::default();
        let has_keyboard =
            vk.is_some() || portal_devices & portal::DEVICE_KEYBOARD != 0 && portal.is_some();
        if has_keyboard
            && base_keymap
                .and_then(|text| keyboard.set_keymap(text))
                .is_none()
        {
            eprintln!(
                "[HostCapture] base keymap unavailable: keys are dropped until selkies uploads its keymap."
            );
        }
        let uinput = crate::uinput::Pair::open();
        if uinput.is_some() {
            println!("[HostCapture] input goes through kernel uinput devices.");
        }
        let pen = crate::uinput::Pen::open().map(Mutex::new);
        Ok(Self {
            conn,
            vk,
            keyboard: Mutex::new(keyboard),
            vptr,
            uinput,
            pen,
            portal,
            grown: grown_ctl,
            scales_monitor: offers.scales_monitor,
            socket: path,
            clipboard,
            geoms,
            ctrl_tx,
            ctrl_wake,
            outputs,
            layout,
            order: order_for_session,
            sizes,
            positions,
            layouts,
            alive,
            scroll_carry: Mutex::new((0.0, 0.0)),
            wheel_carry: Mutex::default(),
            pointer_at: Mutex::new((0.0, 0.0)),
        })
    }

    pub fn output_count(&self) -> usize {
        self.outputs.len()
    }

    /// The host output backing `display_id`: active display ids map onto host
    /// outputs by ascending rank (selkies ids are sparse — 'display2' is id 2).
    fn output_index_for(&self, display_id: u32) -> Option<usize> {
        let layout = self.layout.lock().unwrap();
        let rank = layout
            .iter()
            .filter(|(_, s)| s.active)
            .position(|(id, _)| *id == display_id)?;
        (rank < self.outputs.len()).then_some(rank)
    }

    /// True when an active capture on `display_id` has a host output behind it.
    pub fn has_output_for(&self, display_id: u32) -> bool {
        self.output_index_for(display_id).is_some()
    }

    /// The display captured from host output `index`, if an active capture sits on it.
    pub fn display_for_output(&self, index: usize) -> Option<u32> {
        let layout = self.layout.lock().unwrap();
        layout
            .iter()
            .filter(|(_, s)| s.active)
            .nth(index)
            .map(|(id, _)| *id)
    }

    /// Whether host output `index` has queued a frame no render has taken yet.
    pub fn has_queued_frame(&self, index: usize) -> bool {
        self.outputs
            .get(index)
            .is_some_and(|h| !h.waiting.lock().unwrap().is_empty())
    }

    /// Whether host output `index` has a change of the cursor drawn into its frames that no
    /// render has drawn yet.
    pub fn cursor_pending(&self, index: usize) -> bool {
        self.outputs
            .get(index)
            .is_some_and(|h| h.cursor.lock().unwrap().pending())
    }

    /// The cursor `display_id`'s next frame of `size` pixels draws, where the consumer draws
    /// the host's cursor itself (`HostCursor`); nothing to draw otherwise.
    pub fn cursor_frame(&self, display_id: u32, size: (i32, i32)) -> CursorFrame {
        self.output_index_for(display_id)
            .map(|i| self.outputs[i].cursor.lock().unwrap().frame(size))
            .unwrap_or_default()
    }

    /// Record that `display_id`'s frame went out with `frame`'s cursor.
    pub fn cursor_drawn(&self, display_id: u32, frame: &CursorFrame) {
        if let Some(i) = self.output_index_for(display_id) {
            self.outputs[i].cursor.lock().unwrap().drew(frame);
        }
    }

    /// Record where selkies laid out `display_id` (union coordinates); pushed
    /// to the host with the next capture (re)start.
    pub fn set_layout(&self, display_id: u32, x: i32, y: i32) {
        let mut layout = self.layout.lock().unwrap();
        layout.entry(display_id).or_default().pos = (x, y);
    }

    /// The current mode of the host output backing `display_id` (physical
    /// pixels), as the host last announced it — what a capture follows when the
    /// host keeps its own mode instead of taking the requested one. A monitor fed by a
    /// portal stream reports the size that stream negotiated, while it has one.
    pub fn current_output_size(&self, display_id: u32) -> Option<(i32, i32)> {
        let rank = self.output_index_for(display_id)?;
        let output = self.outputs.get(rank)?;
        // A portal session can share a single monitor that is not the output this
        // display ranks at (the consent dialog offers a subset). The capture is then
        // fed by that stream, and the size its frames actually arrive in is the only
        // mode it can run at; reporting the rank's own wl_output mode restarts the
        // capture at a size no frame ever arrives in.
        if output.portal_capture
            && let Some(size) = *output.stream_size.lock().unwrap()
            && size.0 > 0
            && size.1 > 0
        {
            return Some(size);
        }
        let registry_idx = *self.order.get(rank)?;
        let size = *self.sizes.lock().unwrap().get(registry_idx)?;
        (size.0 > 0 && size.1 > 0).then_some(size)
    }

    /// True while a portal-fed host monitor has no negotiated stream size to report yet: its
    /// session is still opening, or assigns it a stream that has not negotiated. The caller
    /// then waits for that size, up to the host's own deadline, rather than settling at once on
    /// the output's `wl_output` mode, which may belong to another monitor than the one the
    /// portal shares; an output the live session shares no stream for, or a dead session,
    /// settles on that mode at once.
    pub fn output_size_pending(&self, display_id: u32) -> bool {
        let Some(rank) = self.output_index_for(display_id) else {
            return false;
        };
        let output = &self.outputs[rank];
        if !output.portal_capture
            || output
                .stream_size
                .lock()
                .unwrap()
                .is_some_and(|size| size.0 > 0 && size.1 > 0)
        {
            return false;
        }
        let Some(ctl) = &self.portal else {
            return false;
        };
        match ctl.live() {
            Some(live) => assign_streams(&live.session.streams, &self.geoms)
                .stream_for_rank(rank)
                .is_some(),
            None => !ctl.dead(),
        }
    }

    /// Number a layout request and hand it to the control thread.
    fn send_apply(&self, slots: Vec<LayoutSlot>) -> u64 {
        let epoch = self.layouts.lock().unwrap().issue();
        let _ = self.ctrl_tx.send(CtrlMsg::Apply { epoch, slots });
        wake_write(self.ctrl_wake.as_raw_fd());
        epoch
    }

    /// The host's answer to the layout request `epoch` (as returned by [`start_capture`]):
    /// `Some(true)` once the host said it applied the request, `Some(false)` once it said it
    /// did not (refusal, no layout management at all — KWin —, or no answer within
    /// `LAYOUT_DEADLINE`), `None` while still unanswered. Never blocks. Which of the two it
    /// is settles nothing on its own, since a host may acknowledge a mode it did not take:
    /// the caller polls for either answer, then compares [`current_output_size`] with what
    /// it asked for.
    pub fn layout_outcome(&self, epoch: u64) -> Option<bool> {
        self.layouts.lock().unwrap().outcome(epoch)
    }

    /// Aim `display_id` at `size`: assigns every active display its
    /// host output (by rank), asks the host for all modes and positions in one
    /// atomic configuration, and points the capture threads at their sizes and
    /// buffer types; frames gate until the host applies them. `zero_copy` names the
    /// layouts this display's encoder reads where it imports dmabufs, and the host is
    /// offered only those; `None`, a CPU consumer, needs shm frames it can read, and gets
    /// them even on a GPU-capable host. `scale` is the monitor's on a directly driven Mutter,
    /// one it offers for that size (`mutterclient::fit_scale`). Returns the layout request's
    /// epoch for [`layout_outcome`]; nothing here waits on the host.
    pub fn start_capture(
        &self,
        display_id: u32,
        size: (i32, i32),
        zero_copy: Option<DmabufReader>,
        paint_cursor: bool,
        fps: f64,
        scale: Option<f32>,
    ) -> u64 {
        if let Some(ctl) = &self.portal {
            ctl.set_paint(paint_cursor);
        }
        let assignments = {
            let mut layout = self.layout.lock().unwrap();
            let slot = layout.entry(display_id).or_default();
            slot.want = size;
            slot.zero_copy = zero_copy;
            slot.paint_cursor = paint_cursor;
            slot.fps_milli = fps_milli(fps);
            slot.scale = scale;
            slot.active = true;
            let active: Vec<(u32, LayoutSlot)> = layout
                .iter()
                .filter(|(_, s)| s.active)
                .map(|(id, s)| (*id, *s))
                .collect();
            if active
                .iter()
                .position(|(id, _)| *id == display_id)
                .unwrap_or(usize::MAX)
                >= self.outputs.len()
            {
                eprintln!(
                    "[HostCapture] display {display_id} has no host output (host has {}); not captured.",
                    self.outputs.len()
                );
            }
            active
        };
        // Ranks may have shifted (a lower id joined): repoint every assigned
        // capture thread; a same-size Start is a no-op for an unaffected one.
        let mut by_output: Vec<LayoutSlot> = Vec::new();
        for (rank, (id, slot)) in assignments.iter().enumerate() {
            if rank >= self.outputs.len() {
                break;
            }
            // Frames buffered at another size stay: the capture consumes only frames of its own
            // size, and a host that keeps its own mode brings the capture back to theirs. The ones
            // the last encoder read and this one cannot go back: a software frame would tell a
            // zero-copy encoder that the host has no dmabufs to give.
            if *id == display_id {
                self.outputs[rank].drop_buffered(|frame| frame.suits(zero_copy));
            }
            self.outputs[rank].send(slot.start());
            by_output.push(*slot);
        }
        self.send_apply(by_output)
    }

    /// Point `display_id`'s capture at dmabufs (`zero_copy`) or shm frames without touching its
    /// mode or position, which is what an encoder demoted or rebuilt mid-capture needs: the
    /// layout is already what the host applied, and re-running it would mode-set the host
    /// display again. Idempotent, so a consumer that keeps seeing the wrong buffer type until
    /// the capture thread reallocates can call this on every frame.
    pub fn set_buffer_type(&self, display_id: u32, zero_copy: Option<DmabufReader>) {
        let target = {
            let mut layout = self.layout.lock().unwrap();
            let slot = layout.entry(display_id).or_default();
            if slot.zero_copy == zero_copy {
                return;
            }
            slot.zero_copy = zero_copy;
            let (start, active) = (slot.start(), slot.active);
            let rank = layout
                .iter()
                .filter(|(_, s)| s.active)
                .position(|(id, _)| *id == display_id);
            match rank {
                Some(r) if active && r < self.outputs.len() => (r, start),
                _ => return,
            }
        };
        let (idx, start) = target;
        // Same geometry, new buffer type: a retained dmabuf cannot be consumed by the shm path
        // (nor vice versa) and goes back. A frame of the new type stays: a host that delivers
        // software frames whatever it is asked for has sent the screen as it stands, and owes
        // its session no other until something on it changes.
        self.outputs[idx].drop_buffered(|frame| frame.suits(zero_copy));
        self.outputs[idx].send(start);
    }

    /// Point `display_id`'s capture at a new rate: what a portal stream asks the compositor
    /// to hold; the Wayland capture protocols are demand-driven and ignore it.
    pub fn set_fps(&self, display_id: u32, fps: f64) {
        let target = {
            let mut layout = self.layout.lock().unwrap();
            let slot = layout.entry(display_id).or_default();
            let milli = fps_milli(fps);
            if slot.fps_milli == milli {
                return;
            }
            slot.fps_milli = milli;
            let (start, active) = (slot.start(), slot.active);
            let rank = layout
                .iter()
                .filter(|(_, s)| s.active)
                .position(|(id, _)| *id == display_id);
            match rank {
                Some(r) if active && r < self.outputs.len() => (r, start),
                _ => return,
            }
        };
        self.outputs[target.0].send(target.1);
    }

    /// Switch every active capture between host-painted and consumer-drawn cursors
    /// (the consumer's native cursor rendering toggle), keeping geometry and buffer type.
    /// Frames already buffered stay valid either way. Idempotent.
    pub fn set_cursor_painting(&self, paint_cursor: bool) {
        if let Some(ctl) = &self.portal {
            ctl.set_paint(paint_cursor);
        }
        let targets: Vec<(usize, LayoutSlot)> = {
            let mut layout = self.layout.lock().unwrap();
            let mut out = Vec::new();
            for (rank, (_, slot)) in layout.iter_mut().filter(|(_, s)| s.active).enumerate() {
                if rank >= self.outputs.len() {
                    break;
                }
                if slot.paint_cursor != paint_cursor {
                    slot.paint_cursor = paint_cursor;
                    out.push((rank, *slot));
                }
            }
            out
        };
        for (idx, slot) in targets {
            self.outputs[idx].send(slot.start());
        }
    }

    /// Park `display_id`'s capture (its slot leaves the pointer extent). The
    /// retained frame and anything still queued go back to the capture pool —
    /// an idle output has no consumer for them, and dropping them silently
    /// would wedge slots until the next renegotiation.
    pub fn idle_output(&self, display_id: u32) {
        let Some(idx) = self.output_index_for(display_id) else {
            self.layout
                .lock()
                .unwrap()
                .entry(display_id)
                .or_default()
                .active = false;
            return;
        };
        self.layout
            .lock()
            .unwrap()
            .entry(display_id)
            .or_default()
            .active = false;
        self.outputs[idx].send(ToHost::Idle);
        self.outputs[idx].drop_buffered(|_| false);
    }

    /// Whether the grown display is a virtual monitor of a Mutter that takes its scale from the
    /// stream that consumes it (`pwcapture::scale_tag`). Known once the host is connected:
    /// connecting is what finds the Mutter it drives.
    pub fn scales_monitor(&self) -> bool {
        self.scales_monitor
    }

    /// The host's socket, and the clipboard its Mutter session carries where it carries one.
    pub(crate) fn clipboard(&self) -> mutterclip::HostClipboard {
        mutterclip::HostClipboard::new(&self.socket, self.clipboard.clone())
    }

    /// Whether the frames come from a portal's stream, whose compositor drives it on buffers of
    /// its own.
    pub fn is_portal(&self) -> bool {
        self.portal.is_some()
    }

    /// False once the host connection is gone (the primary connection or the first
    /// output's capture ended): the owner drops the session and reports its captures as
    /// stopped, so they are rebuilt against a new connection instead of feeding a dead one.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && !self.portal.as_ref().is_some_and(|c| c.dead())
    }

    /// Hand one frame back to the pool (same path the drain/idle releases take).
    pub fn release_frame(&self, display_id: u32, frame: HostFrame) {
        if let Some(idx) = self.output_index_for(display_id) {
            self.outputs[idx].send(ToHost::Release {
                generation: frame.generation,
                slot: frame.slot,
            });
        }
    }

    /// Newest ready frame for `display_id`, releasing any staler ones straight
    /// back to the pool.
    pub fn try_take_frame(&self, display_id: u32) -> Option<HostFrame> {
        let handle = self.outputs.get(self.output_index_for(display_id)?)?;
        let mut newest: Option<HostFrame> = None;
        let waiting = std::mem::take(&mut *handle.waiting.lock().unwrap());
        for frame in waiting {
            if let Some(stale) = newest.replace(frame) {
                handle.send(ToHost::Release {
                    generation: stale.generation,
                    slot: stale.slot,
                });
            }
        }
        newest
    }

    /// Keep `frame` as `display_id`'s current content (releasing the one it
    /// replaces).
    pub fn retain_frame(&self, display_id: u32, frame: HostFrame) {
        if let Some(old) = self.swap_retained(display_id, frame) {
            self.release_frame(display_id, old);
        }
    }

    /// Under portal capture, swap the software frame retained for `display_id` for a copy of its
    /// pixels and give the stream its buffer back: a compositor driving its stream (KWin) sends
    /// no cursor update while short of buffers, and a still screen would hold one for as long
    /// as it stands. A GPU frame is copied on the GPU (`detach_retained_gpu`).
    pub fn detach_retained(&self, display_id: u32) {
        if self.portal.is_none() {
            return;
        }
        let Some(handle) = self
            .output_index_for(display_id)
            .and_then(|i| self.outputs.get(i))
        else {
            return;
        };
        let mut retained = handle.retained.lock().unwrap();
        let Some(f) = retained.as_ref() else {
            return;
        };
        let Some(cpu) = f.cpu.as_ref().filter(|_| f.generation != DETACHED) else {
            return;
        };
        let mut bgra = vec![0u8; f.width.max(0) as usize * f.height.max(0) as usize * 4];
        cpu.write_bgra(f.width, f.height, &mut bgra);
        let copy = HostFrame {
            generation: DETACHED,
            slot: 0,
            dmabuf: None,
            cpu: Some(HostCpuFrame {
                map: Arc::new(bgra),
                offset: 0,
                stride: f.width.max(0) as usize * 4,
                format: wl_shm::Format::Argb8888 as u32,
            }),
            width: f.width,
            height: f.height,
            damage: f.damage.clone(),
            stamp_ns: f.stamp_ns,
        };
        if let Some(old) = retained.replace(copy) {
            handle.send(ToHost::Release {
                generation: old.generation,
                slot: old.slot,
            });
        }
    }

    /// `retain_frame`, handing the frame it replaces to the caller instead of the host:
    /// an encode in flight may still read it.
    pub fn swap_retained(&self, display_id: u32, frame: HostFrame) -> Option<HostFrame> {
        let handle = self
            .output_index_for(display_id)
            .and_then(|i| self.outputs.get(i))?;
        handle.retained.lock().unwrap().replace(frame)
    }

    /// Run `f` with `display_id`'s retained (current-content) frame, if any.
    pub fn with_retained<R>(&self, display_id: u32, f: impl FnOnce(Option<&HostFrame>) -> R) -> R {
        match self
            .output_index_for(display_id)
            .and_then(|i| self.outputs.get(i))
        {
            Some(handle) => f(handle.retained.lock().unwrap().as_ref()),
            None => f(None),
        }
    }

    /// Take selkies' managed keymap: uploaded verbatim to the virtual keyboard, and the
    /// table portal keys resolve their keysyms from.
    pub fn set_keymap(&self, text: &str) {
        let mut keyboard = self.keyboard.lock().unwrap();
        let Some(mods) = keyboard.set_keymap(text) else {
            eprintln!("[HostCapture] keymap state update failed");
            return;
        };
        let Some(vk) = &self.vk else { return };
        let mut data = text.as_bytes().to_vec();
        data.push(0);
        let fd = match memfd_with(&data) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("[HostCapture] keymap upload failed: {e}");
                return;
            }
        };
        vk.keymap(KEYMAP_FORMAT_XKB_V1, fd.as_fd(), data.len() as u32);
        vk.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
        let _ = self.conn.flush();
    }

    /// Key event in xkb numbering (evdev + 8), matching the seat injectors. A live EIS keyboard
    /// takes the keycode as it is: the caller placed it in the host's own keymap
    /// ([`Self::key_keymap`]). The virtual keyboard takes the keycode under selkies' keymap; the
    /// portal takes the keysym that keycode carries at its base level, which the host resolves
    /// in its own layout, and the evdev code only for a key without one.
    pub fn key(&self, xkb_keycode: u32, pressed: bool) {
        if xkb_keycode < 8 {
            return;
        }
        if let Some(live) = self.portal_ei() {
            live.ei().unwrap().key(xkb_keycode, pressed);
            return;
        }
        let mut keyboard = self.keyboard.lock().unwrap();
        let Some(mods) = keyboard.update_key(xkb_keycode, pressed) else {
            return;
        };
        let sym = keyboard.base_keysym(xkb_keycode);
        drop(keyboard);
        if let Some(vk) = &self.vk {
            vk.key(0, xkb_keycode - 8, if pressed { 1 } else { 0 });
            vk.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
            let _ = self.conn.flush();
            return;
        }
        if let Some(u) = &self.uinput {
            let _ = u.keyboard.emit(
                crate::uinput::EV_KEY,
                (xkb_keycode - 8) as u16,
                if pressed { 1 } else { 0 },
            );
            return;
        }
        self.with_portal(|p| match sym {
            Some(sym) => p.keysym(sym as i32, pressed),
            None => p.keycode(xkb_keycode as i32 - 8, pressed),
        });
    }

    /// Type `text` as keys over the live EIS keyboard, binding what the host's layout lacks;
    /// false where the host cannot have its keymap set or the EIS session has just ended, so
    /// the caller types it another way. A Mutter without `SetKeymap` says so once a session,
    /// as a warning; an empty text asks whether it has one, and says nothing.
    pub fn type_text(&self, text: &str) -> bool {
        let Some(live) = self.portal_ei() else {
            return false;
        };
        let ei = live.ei().unwrap();
        if ei.types_text() {
            return ei.type_text(text);
        }
        if live.session.on_mutter() && !text.is_empty() {
            ei.note_unbindable(text.chars().count());
        }
        false
    }

    /// The host's keymap and active layout while keys reach it over a live EIS keyboard, which
    /// reads them through that keymap; `None` otherwise, where keys go through the seat's.
    pub fn key_keymap(&self) -> Option<crate::wayland::keymap::SeatKeymap> {
        let live = self.portal_ei()?;
        let (text, layout) = live.ei()?.keymap()?;
        Some(crate::wayland::keymap::SeatKeymap {
            text,
            layout,
            host: true,
        })
    }

    /// The keycode and level (bit 0 Shift, bit 1 AltGr) of each keysym in the keymap a live EIS
    /// keyboard reads keys through, `(0, 0)` for one it lacks; `None` where keys go through the
    /// seat's.
    pub(crate) fn place_keysyms(&self, keysyms: &[u32]) -> Option<Vec<(u32, u32)>> {
        let at = self.key_keymap()?;
        Some(place_keysyms(&at.text, at.layout, keysyms))
    }

    /// Run `f` with the portal session while one is live, once it is known to have no EIS.
    fn with_portal(&self, f: impl FnOnce(&PortalSession)) {
        if let Some(live) = self.portal.as_ref().and_then(|c| c.live())
            && live.ei.get().is_some()
        {
            f(&live.session);
        }
    }

    /// The live portal session's libei injector, while one is up: input takes it over the
    /// portal's `Notify*` methods where the backend granted an EIS socket.
    fn portal_ei(&self) -> Option<Arc<PortalLive>> {
        self.portal
            .as_ref()
            .and_then(|c| c.live())
            .filter(|l| l.ei().is_some_and(|e| e.alive()))
    }

    /// Union-layout bounding box of every active, output-backed display (the
    /// virtual-pointer extent, matching the space selkies injects in).
    fn extent(&self) -> (i32, i32) {
        let layout = self.layout.lock().unwrap();
        let mut w = 0;
        let mut h = 0;
        for (rank, (_, slot)) in layout.iter().filter(|(_, s)| s.active).enumerate() {
            if rank >= self.outputs.len() {
                break;
            }
            w = w.max(slot.pos.0 + slot.want.0);
            h = h.max(slot.pos.1 + slot.want.1);
        }
        (w, h)
    }

    /// The portal stream under a union-layout point and where the point lands on it: the active
    /// display whose slot holds the point (else the nearest slot), paired with its stream by
    /// rank.
    fn portal_target(&self, x: f64, y: f64) -> Option<PortalPoint> {
        let live = self.portal.as_ref()?.live()?;
        let slots = self.active_slots();
        let rank = nearest_slot(&slots, x, y)?;
        let assignment = assign_streams(&live.session.streams, &self.geoms);
        let stream_idx = assignment.stream_for_rank(rank)?;
        let stream = &live.session.streams[stream_idx];
        let slot = &slots[rank];
        // A lone portal stream can fill a rank that is not the host output it came from;
        // pointer motion must be offset by the stream's own output position, not the rank's.
        let owner_rank = assignment.owner_rank(stream_idx).unwrap_or(rank);
        Some(PortalPoint {
            node: stream.node_id,
            logical: stream_point(
                slot,
                portal_size(stream.size, slot.want, self.reported_scale(&slots, rank)),
                x,
                y,
            ),
            position: region_origin(
                &self.order,
                &self.positions.lock().unwrap(),
                owner_rank,
                stream.position,
            ),
            output_fraction: output_fraction(slot, self.geoms.len(), rank, x, y),
        })
    }

    /// The scale Mutter reports for the monitor of the display at `rank`, where that display asked
    /// for one: None where it asked for none, or before Mutter reports any.
    fn reported_scale(&self, slots: &[LayoutSlot], rank: usize) -> Option<f32> {
        slots.get(rank)?.scale?;
        *self.outputs.get(rank)?.monitor_scale.lock().unwrap()
    }

    /// The active, output-backed displays' slots, by rank.
    fn active_slots(&self) -> Vec<LayoutSlot> {
        let layout = self.layout.lock().unwrap();
        layout
            .values()
            .filter(|s| s.active)
            .copied()
            .take(self.outputs.len())
            .collect()
    }

    /// The scale of the host output under a union-layout point: where its display asked a
    /// directly driven Mutter for one, the scale Mutter reports the monitor took, 1 until it
    /// reports any; else its display's capture size over the logical size
    /// the portal's stream announces for it, else the output's mode over its integer scale.
    fn scale_at(&self, x: f64, y: f64) -> f64 {
        let slots = self.active_slots();
        let Some(rank) = nearest_slot(&slots, x, y) else {
            return 1.0;
        };
        if slots[rank].scale.is_some() {
            return self.reported_scale(&slots, rank).map_or(1.0, f64::from);
        }
        let logical = self
            .portal
            .as_ref()
            .and_then(|c| c.live())
            .and_then(|live| {
                let assignment = assign_streams(&live.session.streams, &self.geoms);
                live.session
                    .streams
                    .get(assignment.stream_for_rank(rank)?)?
                    .size
            })
            .or_else(|| self.geoms.get(rank).map(|g| g.logical));
        match logical {
            Some((w, _)) if w > 0 && slots[rank].want.0 > 0 => {
                f64::from(slots[rank].want.0) / f64::from(w)
            }
            _ => 1.0,
        }
    }

    /// Absolute motion to a union-layout point, the physical space selkies injects in. libei
    /// takes it in the compositor's logical space, where EIS regions lie: the output's position,
    /// as the host announces it now (`region_origin`), plus the point in its stream's logical
    /// size. A union layout with no position to place it by goes as it is, which is that space
    /// on an unscaled host.
    ///
    /// The portal announces a stream's size once, at Start, so after the host changes the
    /// output's mode that logical point is off by the ratio of the two sizes. Where the
    /// display sits on the host's only output, the motion also carries the point as a fraction
    /// of the display (`output_fraction`), and the injector places it in the region of the
    /// EIS device the logical point chose, which the compositor keeps at the output's current
    /// mode, wherever that device has exactly one region.
    pub fn pointer_motion_abs(&self, x: f64, y: f64) {
        *self.pointer_at.lock().unwrap() = (x, y);
        if let Some(live) = self.portal_ei() {
            let ei = live.ei().unwrap();
            let target = self.portal_target(x, y);
            let output_fraction = target.as_ref().and_then(|point| point.output_fraction);
            if let Some(PortalPoint {
                logical,
                position: Some(pos),
                ..
            }) = target
            {
                ei.pointer_motion_abs(
                    f64::from(pos.0) + logical.0,
                    f64::from(pos.1) + logical.1,
                    output_fraction,
                );
                return;
            }
            let (w, h) = self.extent();
            if w > 0 && h > 0 {
                ei.pointer_motion_abs(
                    x.clamp(0.0, f64::from(w - 1)),
                    y.clamp(0.0, f64::from(h - 1)),
                    output_fraction,
                );
            }
            return;
        }
        let Some(vp) = &self.vptr else {
            if let Some(u) = &self.uinput {
                let (w, h) = self.extent();
                if w > 1 && h > 1 {
                    let scale = crate::uinput::abs_position;
                    let _ = u.pointer.emit_report(&[
                        (crate::uinput::EV_ABS, crate::uinput::ABS_X, scale(x, w)),
                        (crate::uinput::EV_ABS, crate::uinput::ABS_Y, scale(y, h)),
                    ]);
                }
            } else if let Some(t) = self.portal_target(x, y) {
                self.with_portal(|p| p.pointer_motion_abs(t.node, t.logical.0, t.logical.1));
            }
            return;
        };
        let (w, h) = self.extent();
        if w <= 0 || h <= 0 {
            return;
        }
        let cx = x.clamp(0.0, f64::from(w - 1)) as u32;
        let cy = y.clamp(0.0, f64::from(h - 1)) as u32;
        vp.motion_absolute(
            crate::wayland::frontend::wayland_time().millis(),
            cx,
            cy,
            w as u32,
            h as u32,
        );
        vp.frame();
        let _ = self.conn.flush();
    }

    /// Whether browsers' pens reach the host as a tablet ([`Self::pen`]).
    pub fn has_tablet(&self) -> bool {
        self.pen.is_some()
    }

    /// A pen's sample on the host's uinput tablet, placed over the union layout as the uinput
    /// pointer places its position.
    pub fn pen(&self, s: &crate::PenSample) {
        let (Some(pen), (w, h)) = (&self.pen, self.extent()) else {
            return;
        };
        if w <= 1 || h <= 1 {
            return;
        }
        if !s.out {
            *self.pointer_at.lock().unwrap() = (s.x, s.y);
        }
        let (x, y) = (
            crate::uinput::abs_position(s.x, w),
            crate::uinput::abs_position(s.y, h),
        );
        if let Err(e) = pen.lock().unwrap().sample(s, x, y) {
            eprintln!("[HostCapture] pen sample dropped: {e}");
        }
    }

    /// Relative motion in union-layout units, sent as the host's own relative motion: the
    /// host moves its pointer by the delta and clamps it to its outputs, or, for a
    /// pointer-locked client, passes the delta on without moving it. An absolute warp
    /// against a position tracked here could not do the second: the locked host pointer
    /// stays put, so every warp would read as the whole distance from the lock point.
    pub fn pointer_motion_rel(&self, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let (px, py) = *self.pointer_at.lock().unwrap();
        let slots = self.active_slots();
        let reported =
            nearest_slot(&slots, px, py).and_then(|rank| self.reported_scale(&slots, rank));
        let (dx, dy) = host_delta((dx, dy), reported);
        if let Some(live) = self.portal_ei() {
            live.ei().unwrap().pointer_motion(dx, dy);
            return;
        }
        let Some(vp) = &self.vptr else {
            if let Some(u) = &self.uinput {
                let _ = u.pointer.emit_report(&[
                    (
                        crate::uinput::EV_REL,
                        crate::uinput::REL_X,
                        dx.round() as i32,
                    ),
                    (
                        crate::uinput::EV_REL,
                        crate::uinput::REL_Y,
                        dy.round() as i32,
                    ),
                ]);
            } else {
                self.with_portal(|p| p.pointer_motion(dx, dy));
            }
            return;
        };
        vp.motion(crate::wayland::frontend::wayland_time().millis(), dx, dy);
        vp.frame();
        let _ = self.conn.flush();
    }

    pub fn pointer_button(&self, btn: u32, pressed: bool) {
        if let Some(live) = self.portal_ei() {
            live.ei().unwrap().pointer_button(btn as i32, pressed);
            return;
        }
        let Some(vp) = &self.vptr else {
            if let Some(u) = &self.uinput {
                let _ = u.pointer.emit(
                    crate::uinput::EV_KEY,
                    btn as u16,
                    if pressed { 1 } else { 0 },
                );
            } else {
                self.with_portal(|p| p.pointer_button(btn as i32, pressed));
            }
            return;
        };
        vp.button(
            crate::wayland::frontend::wayland_time().millis(),
            btn,
            if pressed {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            },
        );
        vp.frame();
        let _ = self.conn.flush();
    }

    /// Wheel scroll: the continuous value plus the discrete step count the seat path reports
    /// as v120, so host clients that scroll by notches (terminals, games, GTK list views)
    /// see the same steps as in nested mode; a value below one notch stays continuous. The
    /// source follows each axis request, which is the axis it applies to on wlroots.
    pub fn pointer_axis(&self, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let steps = |value: f64| {
            (value * crate::wayland::thread::SCROLL_V120_PER_UNIT / 120.0).round() as i32
        };
        let scroll =
            |axis: u32, value: f64, cont: &dyn Fn(f64, f64, bool), disc: &dyn Fn(u32, i32)| {
                match steps(value) {
                    0 => cont(
                        if axis == 1 { value } else { 0.0 },
                        if axis == 0 { value } else { 0.0 },
                        true,
                    ),
                    n => disc(axis, n),
                }
            };
        if let Some(live) = self.portal_ei() {
            let ei = live.ei().unwrap();
            for (axis, value) in [(0u32, dy), (1u32, dx)] {
                if value != 0.0 {
                    scroll(axis, value, &|x, y, f| ei.pointer_axis(x, y, f), &|a, n| {
                        ei.pointer_axis_discrete(a, n)
                    });
                }
            }
            return;
        }
        let Some(vp) = &self.vptr else {
            if let Some(u) = &self.uinput {
                let mut carry = self.wheel_carry.lock().unwrap();
                // A wheel counts up where the axis counts down, so the vertical step is negated.
                let vertical = wheel_notches(&mut carry.1, dy);
                let horizontal = wheel_notches(&mut carry.0, dx);
                for (code, n) in [
                    (crate::uinput::REL_WHEEL, -vertical),
                    (crate::uinput::REL_HWHEEL, horizontal),
                ] {
                    match n {
                        0 => {}
                        n => {
                            let _ = u.pointer.emit(crate::uinput::EV_REL, code, n);
                        }
                    }
                }
            } else {
                self.with_portal(|p| {
                    for (axis, value) in [(0u32, dy), (1u32, dx)] {
                        if value != 0.0 {
                            scroll(axis, value, &|x, y, f| p.pointer_axis(x, y, f), &|a, n| {
                                p.pointer_axis_discrete(a, n)
                            });
                        }
                    }
                });
            }
            return;
        };
        let time = crate::wayland::frontend::wayland_time().millis();
        for (axis, value) in [
            (wl_pointer::Axis::VerticalScroll, dy),
            (wl_pointer::Axis::HorizontalScroll, dx),
        ] {
            if value == 0.0 {
                continue;
            }
            let steps = steps(value);
            if steps != 0 {
                vp.axis_discrete(time, axis, value, steps);
            } else {
                vp.axis(time, axis, value);
            }
            vp.axis_source(wl_pointer::AxisSource::Wheel);
        }
        vp.frame();
        let _ = self.conn.flush();
    }
}

/// Whole wheel notches, retaining the signed fraction so a reverse turn cancels it. Partial
/// turns wait for a whole notch, rather than each rounding separately. Non-finite inputs are
/// ignored and large turns bounded so the carry and the vertical sign inversion stay valid.
fn wheel_notches(carry: &mut f64, value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    let units_per_notch = 120.0 / crate::wayland::thread::SCROLL_V120_PER_UNIT;
    let limit = f64::from(i32::MAX) * units_per_notch;
    *carry = (*carry + value).clamp(-limit, limit);
    let whole = (*carry / units_per_notch).trunc();
    *carry -= whole * units_per_notch;
    whole as i32
}

/// Pixels of a finger's scroll per wheel notch where only notches exist (the uinput wheels):
/// the size Selkies' page takes for a touchpad's notch.
const SCROLL_PX_PER_NOTCH: f64 = 100.0;

/// The whole notches in `carry + delta` pixels, the fraction left in `carry`.
fn scroll_notches(carry: &mut f64, delta: f64) -> i32 {
    *carry += delta;
    let notches = (*carry / SCROLL_PX_PER_NOTCH).trunc();
    *carry -= notches * SCROLL_PX_PER_NOTCH;
    notches as i32
}

impl HostSession {
    /// A finger's scroll by (dx, dy) pixels of the stream on the host, in the logical pixels of
    /// the output under the pointer as the nested compositor takes it: smooth, as a finger
    /// source ended by `pointer_scroll_end`, through libei or the portal in those pixels or the
    /// virtual pointer in axis units (`FINGER_PX_PER_AXIS`), and in whole wheel notches with the
    /// remainder carried on uinput, whose wheels have no other.
    pub fn pointer_scroll(&self, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let (px, py) = *self.pointer_at.lock().unwrap();
        let scale = self.scale_at(px, py);
        let (dx, dy) = (dx / scale, dy / scale);
        if let Some(live) = self.portal_ei() {
            live.ei().unwrap().pointer_axis(dx, dy, false);
            return;
        }
        let Some(vp) = &self.vptr else {
            if let Some(u) = &self.uinput {
                let mut carry = self.scroll_carry.lock().unwrap();
                // A wheel counts up where the axis counts down, so the vertical step is negated.
                let (wheel, hwheel) = (
                    scroll_notches(&mut carry.1, dy),
                    scroll_notches(&mut carry.0, dx),
                );
                if wheel != 0 {
                    let _ = u
                        .pointer
                        .emit(crate::uinput::EV_REL, crate::uinput::REL_WHEEL, -wheel);
                }
                if hwheel != 0 {
                    let _ =
                        u.pointer
                            .emit(crate::uinput::EV_REL, crate::uinput::REL_HWHEEL, hwheel);
                }
            } else {
                self.with_portal(|p| p.pointer_axis(dx, dy, false));
            }
            return;
        };
        vp.axis_source(wl_pointer::AxisSource::Finger);
        let time = crate::wayland::frontend::wayland_time().millis();
        for (axis, value) in [
            (wl_pointer::Axis::VerticalScroll, dy),
            (wl_pointer::Axis::HorizontalScroll, dx),
        ] {
            if value != 0.0 {
                vp.axis(time, axis, value / crate::wayland::FINGER_PX_PER_AXIS);
            }
        }
        vp.frame();
        let _ = self.conn.flush();
    }

    /// The finger lifted: the stop each smooth rung takes; uinput drops what it carried.
    pub fn pointer_scroll_end(&self) {
        if let Some(live) = self.portal_ei() {
            live.ei().unwrap().pointer_axis(0.0, 0.0, true);
            return;
        }
        let Some(vp) = &self.vptr else {
            if self.uinput.is_some() {
                *self.scroll_carry.lock().unwrap() = (0.0, 0.0);
            } else {
                self.with_portal(|p| p.pointer_axis(0.0, 0.0, true));
            }
            return;
        };
        vp.axis_source(wl_pointer::AxisSource::Finger);
        let time = crate::wayland::frontend::wayland_time().millis();
        vp.axis_stop(time, wl_pointer::Axis::VerticalScroll);
        vp.axis_stop(time, wl_pointer::Axis::HorizontalScroll);
        vp.frame();
        let _ = self.conn.flush();
    }
}

impl Drop for HostSession {
    /// Close the portal sessions: their threads wait on the controllers, which the capture
    /// threads keep alive, so only closing them here ends the sessions (and the grown
    /// display's virtual monitor) with the host session.
    fn drop(&mut self) {
        for ctl in self.portal.iter().chain(&self.grown) {
            ctl.close();
        }
    }
}

/// A capture rate as the millihertz a portal stream is asked to hold.
fn fps_milli(fps: f64) -> u32 {
    (fps.max(1.0) * 1000.0).round() as u32
}

impl LayoutSlot {
    /// The Start message aiming a capture thread at this slot.
    fn start(&self) -> ToHost {
        ToHost::Start {
            width: self.want.0,
            height: self.want.1,
            origin: self.pos,
            zero_copy: self.zero_copy,
            paint_cursor: self.paint_cursor,
            fps_milli: self.fps_milli,
            scale: self.scale,
        }
    }
}

/// The active slot holding `(x, y)`, else the one nearest to it, by rank.
fn nearest_slot(slots: &[LayoutSlot], x: f64, y: f64) -> Option<usize> {
    slots
        .iter()
        .enumerate()
        .map(|(rank, s)| {
            let cx = x.clamp(
                f64::from(s.pos.0),
                f64::from((s.pos.0 + s.want.0).max(s.pos.0)),
            );
            let cy = y.clamp(
                f64::from(s.pos.1),
                f64::from((s.pos.1 + s.want.1).max(s.pos.1)),
            );
            (rank, (cx - x).powi(2) + (cy - y).powi(2))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(rank, _)| rank)
}

/// Where a union-layout point lands on the portal stream under it (`HostSession::portal_target`).
struct PortalPoint {
    node: u32,
    /// In the stream's logical space, the size the portal announced for it.
    logical: (f64, f64),
    /// The stream's position in the compositor's logical space, where the portal gave one.
    position: Option<(i32, i32)>,
    /// The point as a fraction of its display (`output_fraction`), where that display is the
    /// host's only output.
    output_fraction: Option<(f64, f64)>,
}

/// A union-layout point as a fraction of the display under it (`slot`, at `rank`), where that
/// display is the host's only output (`host_outputs` of them): only there is the display the
/// whole of the one region an EIS device covers. A host with more outputs may cover them with
/// one region, so it keeps to the logical point, as does a display grown beside the host's
/// outputs, which `host_outputs` does not count. `None` for a display with no size yet.
fn output_fraction(
    slot: &LayoutSlot,
    host_outputs: usize,
    rank: usize,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    (host_outputs == 1 && rank == 0 && slot.want.0 > 0 && slot.want.1 > 0).then(|| {
        (
            (x - f64::from(slot.pos.0)) / f64::from(slot.want.0),
            (y - f64::from(slot.pos.1)) / f64::from(slot.want.1),
        )
    })
}

/// Where the output at `rank` lies in the compositor's logical space, which is where its EIS
/// region lies: as the host announces it now, else as the portal announced its stream. An
/// arranged host (Mutter places a grown monitor) moves outputs after the streams started.
fn region_origin(
    order: &[usize],
    positions: &[(i32, i32)],
    rank: usize,
    announced: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    order
        .get(rank)
        .and_then(|&i| positions.get(i).copied())
        .or(announced)
}

/// A relative move of `d` stream pixels in the units the host moves its pointer by: a monitor
/// Mutter reports at a scale moves one logical pixel per unit.
fn host_delta(d: (f64, f64), reported: Option<f32>) -> (f64, f64) {
    reported.map_or(d, |s| (d.0 / f64::from(s), d.1 / f64::from(s)))
}

/// The size the portal addresses the stream of a display captured at `want` in: the one it
/// announced, else the logical size of a monitor Mutter reports at a scale, else `want`.
fn portal_size(
    announced: Option<(i32, i32)>,
    want: (i32, i32),
    reported: Option<f32>,
) -> (i32, i32) {
    announced.unwrap_or_else(|| crate::wayland::pwcapture::logical_size(want, reported))
}

/// A union-layout point in the logical space of the stream behind `slot`: the slot captures
/// its output at physical size `want`, the portal addresses it at logical size `logical`.
fn stream_point(slot: &LayoutSlot, logical: (i32, i32), x: f64, y: f64) -> (f64, f64) {
    let scale = |v: f64, from: i32, to: i32| {
        let mapped = if from > 0 {
            v * f64::from(to) / f64::from(from)
        } else {
            v
        };
        mapped.clamp(0.0, f64::from(to.max(1) - 1))
    };
    (
        scale(x - f64::from(slot.pos.0), slot.want.0, logical.0),
        scale(y - f64::from(slot.pos.1), slot.want.1, logical.1),
    )
}

/// Wait, bounded, until the GPU work the compositor queued on a host dmabuf has finished:
/// the CUDA import reads the buffer without honoring its implicit fences, so a frame
/// encoded the instant it was announced could otherwise carry a half-blitted image. Drivers
/// that attach no fence return at once.
pub fn wait_gpu_done(dmabuf: &Dmabuf) {
    for fd in dmabuf.handles() {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 50) };
    }
}

// ---------------------------------------------------------------------------
// Portal rung: the session-wide portal, and the stream consumer per output.
// ---------------------------------------------------------------------------

/// One host output's placement, for pairing portal streams with outputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OutputGeom {
    /// Layout position in the compositor's logical space.
    pos: (i32, i32),
    /// Mode divided by the integer scale.
    logical: (i32, i32),
    /// Current mode, physical pixels, as the host announced it at connect.
    mode: (i32, i32),
}

/// The size a portal stream is read at, and whether exactly: a grown display's stream at the
/// display's size; a stream of a host virtual monitor at the output's current mode, since a
/// virtual monitor takes the size its readers ask for and the host's owner sizes it; any
/// other stream offers the display's size within what the producer allows.
fn consume_size(
    grown: bool,
    host_virtual: bool,
    want: (i32, i32),
    mode: Option<(i32, i32)>,
) -> ((i32, i32), bool) {
    match (grown, host_virtual, mode) {
        (true, _, _) => (want, true),
        (false, true, Some(m)) if m.0 > 0 && m.1 > 0 => (m, true),
        _ => (want, false),
    }
}

/// Which portal stream backs each output rank, and which host output rank owns each stream.
/// The two are the same while the portal shares one stream per output; a lone stream fills
/// every unmatched rank, so its owner is still the output whose geometry matched it.
struct StreamAssignment {
    /// Per output rank, the portal stream backing it.
    per_rank: Vec<Option<usize>>,
    /// Per portal stream, the host output rank it belongs to.
    owners: Vec<Option<usize>>,
}

impl StreamAssignment {
    fn stream_for_rank(&self, rank: usize) -> Option<usize> {
        self.per_rank.get(rank).copied().flatten()
    }

    fn owner_rank(&self, stream: usize) -> Option<usize> {
        self.owners.get(stream).copied().flatten()
    }
}

/// Which portal stream backs each output rank: the stream announcing the output's position,
/// else the one announcing its logical size when that is unambiguous, else the stream at the
/// same index (a backend that sends no geometry lists monitors in its output order), then an
/// unassigned stream without a position. With a
/// single stream, every unmatched rank shares it: the portal can share fewer monitors than
/// the host has, and the consent dialog's one stream is the display the client asked for, so
/// without this the captured output reports "the portal shares no stream for it" even though
/// its monitor's stream is bound elsewhere. Only the captured output consumes the binding.
fn assign_streams(streams: &[PortalStream], geoms: &[OutputGeom]) -> StreamAssignment {
    let mut taken = vec![false; streams.len()];
    let mut per_rank = vec![None; geoms.len()];
    let mut owners = vec![None; streams.len()];
    for (rank, g) in geoms.iter().enumerate() {
        if let Some(i) = streams.iter().position(|s| s.position == Some(g.pos))
            && !taken[i]
        {
            per_rank[rank] = Some(i);
            owners[i] = Some(rank);
            taken[i] = true;
        }
    }
    for (rank, g) in geoms.iter().enumerate() {
        if per_rank[rank].is_some() {
            continue;
        }
        let mut same_size = streams
            .iter()
            .enumerate()
            .filter(|(i, s)| !taken[*i] && s.position.is_none() && s.size == Some(g.logical));
        if let (Some((i, _)), None) = (same_size.next(), same_size.next()) {
            per_rank[rank] = Some(i);
            owners[i] = Some(rank);
            taken[i] = true;
        }
    }
    for (rank, slot) in per_rank.iter_mut().enumerate() {
        if slot.is_none() && rank < streams.len() && !taken[rank] {
            *slot = Some(rank);
            owners[rank] = Some(rank);
            taken[rank] = true;
        }
    }
    for (rank, slot) in per_rank.iter_mut().enumerate() {
        if slot.is_none()
            && let Some(i) = streams
                .iter()
                .enumerate()
                .position(|(i, stream)| !taken[i] && stream.position.is_none())
        {
            *slot = Some(i);
            owners[i] = Some(rank);
            taken[i] = true;
        }
    }
    if streams.len() == 1 {
        for slot in per_rank.iter_mut() {
            if slot.is_none() {
                *slot = Some(0);
            }
        }
        owners[0].get_or_insert(0);
    }
    StreamAssignment { per_rank, owners }
}

/// A live portal session: the D-Bus session, and the PipeWire connection its streams live on
/// when frames come through it.
pub(crate) struct PortalLive {
    /// The clipboard the session carries where it is Mutter's own. Declared first, so it is let
    /// go of before the session closes.
    _clipboard: Option<ClipboardLink>,
    pub(crate) session: PortalSession,
    pub(crate) core: Option<Arc<PwCore>>,
    /// Numbers the session so an output thread notices a reopened one.
    pub(crate) epoch: u64,
    /// The libei injector when the portal handed out an EIS socket; input then rides it
    /// instead of the portal's `Notify*` methods, which the session refuses once EIS is on.
    /// Unset until it was asked for ([`PortalLive::connect_eis`]).
    ei: OnceLock<Option<EiInjector>>,
}

impl PortalLive {
    fn ei(&self) -> Option<&EiInjector> {
        self.ei.get()?.as_ref()
    }

    /// Bring the injector up, once, where the backend offers EIS. Mutter's own session waits for
    /// its first frame: the virtual monitor exists only from the stream's start, and a Mutter
    /// before 50 dies of a client that binds the absolute pointer sooner, reading the position
    /// of a monitor that is not there. Input is dropped until then, as before the session opened:
    /// a key pressed through `Notify*` could not be released through EIS.
    fn connect_eis(&self) {
        self.ei.get_or_init(|| {
            (self.session.devices != 0 && self.session.eis_capable())
                .then(|| open_eis(&self.session))
                .flatten()
        });
    }
}

impl Drop for PortalLive {
    /// End the injector first, so it gives the user's keymap back before the session stops.
    fn drop(&mut self) {
        drop(self.ei.take());
    }
}

#[derive(Default)]
struct PortalInner {
    /// Whether the consumer wants the cursor painted into the frames; none until the first
    /// Start decides, which is when the session opens.
    paint: Option<bool>,
    live: Option<Arc<PortalLive>>,
    epoch: u64,
    dead: Option<String>,
    closed: bool,
    /// Whether a session should be open: always for a host's monitors, only while its
    /// display captures for a virtual monitor.
    wanted: bool,
    /// Whether a session was lost and should be reopened, the instant its recovery budget
    /// ends (kept until the replacement stream delivers a frame), and whether a failed reopen
    /// has been logged.
    reopen: bool,
    reopen_deadline: Option<Instant>,
    reopen_logged: bool,
    /// Whether this process reached a PipeWire daemon of its own while the last session was
    /// open (`pwcapture::daemon_reachable`). The portal hands out its own PipeWire connection,
    /// which a process in another runtime directory cannot probe; a reopen waits on the probe
    /// only where it saw that daemon.
    probes_pipewire: bool,
    /// Whether the last session opened is the capture-only one a refusal of the input devices
    /// left; only its reopen falls back to capture alone again.
    capture_only: bool,
}

impl PortalInner {
    /// A fresh session is open; keep any recovery deadline until its capture stream delivers a
    /// frame, so a stream setup failure retries within the same budget.
    fn session_opened(&mut self) {
        self.reopen = false;
        self.reopen_logged = false;
    }

    /// Stop reopening a lost session and clear its recovery budget.
    fn clear_recovery(&mut self) {
        self.reopen = false;
        self.reopen_deadline = None;
        self.reopen_logged = false;
    }
}

/// Session-wide portal state: the session thread opens (and, when the host's monitors are to
/// stream another cursor mode, reopens) the portal session; the outputs and the input methods
/// read the live one.
pub(crate) struct PortalCtl {
    inner: Mutex<PortalInner>,
    changed: Condvar,
    capture: bool,
    devices: u32,
    /// The session selects one virtual monitor, which exists only while the session does.
    virtual_src: bool,
    /// The session is Mutter's own, not the portal's (`PortalSession::open_mutter`): it takes
    /// no restore token and every device it is asked for.
    direct: bool,
    /// The host's clipboard, which each of Mutter's own sessions carries while it is open.
    clipboard: Option<Arc<mutterclip::Hub>>,
}

impl PortalCtl {
    fn spawn(capture: bool, devices: u32) -> Arc<Self> {
        Self::spawn_with(capture, devices, false, false, None)
    }

    /// A controller for a grown display: its session opens on the display's first Start and
    /// closes when the display goes idle, taking its virtual monitor with it.
    fn spawn_virtual() -> Arc<Self> {
        Self::spawn_with(true, 0, true, false, None)
    }

    /// A grown display's controller on a host with no monitor, where Mutter's own session is
    /// the only one: it carries `devices` as well as the picture, and `clipboard` where given.
    fn spawn_mutter(devices: u32, clipboard: Option<Arc<mutterclip::Hub>>) -> Arc<Self> {
        Self::spawn_with(true, devices, true, true, clipboard)
    }

    fn spawn_with(
        capture: bool,
        devices: u32,
        virtual_src: bool,
        direct: bool,
        clipboard: Option<Arc<mutterclip::Hub>>,
    ) -> Arc<Self> {
        let ctl = Arc::new(PortalCtl {
            inner: Mutex::new(PortalInner {
                wanted: !virtual_src,
                ..PortalInner::default()
            }),
            changed: Condvar::new(),
            capture,
            devices,
            virtual_src,
            direct,
            clipboard,
        });
        let worker = ctl.clone();
        let _ = std::thread::Builder::new()
            .name("pf-host-portal".into())
            .spawn(move || portal_thread(worker));
        ctl
    }

    /// Whether the consumer wants the cursor painted into the frames. The session is reopened
    /// only where that changes the cursor mode it asks for (`reopens_for_cursor`).
    fn set_paint(&self, paint: bool) {
        let mut inner = self.inner.lock().unwrap();
        if inner.paint != Some(paint) {
            inner.paint = Some(paint);
            self.changed.notify_all();
        }
    }

    /// Open (`true`) or close the session; closing drops the live one at once.
    fn set_wanted(&self, on: bool) {
        let old = {
            let mut inner = self.inner.lock().unwrap();
            if inner.wanted == on {
                return;
            }
            inner.wanted = on;
            if !on {
                inner.clear_recovery();
            }
            self.changed.notify_all();
            if on { None } else { inner.live.take() }
        };
        drop(old);
    }

    pub(crate) fn live(&self) -> Option<Arc<PortalLive>> {
        self.inner.lock().unwrap().live.clone()
    }

    fn dead(&self) -> bool {
        self.inner.lock().unwrap().dead.is_some()
    }

    /// Drop the live session named by `epoch` and tell the portal thread to open a fresh one
    /// with the restore token. A loss during a recovery budget keeps that deadline; the first
    /// loss of a healthy session starts a new one. Returns false when the budget has ended,
    /// leaving the caller to fail the session. A report for a session that is no longer live
    /// is stale and ignored, so one output's late failure cannot close a session opened for
    /// another.
    fn session_lost(&self, epoch: u64, why: String) -> bool {
        let old = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.live.as_ref().is_some_and(|l| l.epoch == epoch) {
                return true;
            }
            let Some(deadline) = next_recovery_deadline(inner.reopen_deadline, Instant::now())
            else {
                return false;
            };
            inner.reopen = true;
            inner.reopen_deadline = Some(deadline);
            inner.reopen_logged = false;
            inner.live.take()
        };
        eprintln!("[HostCapture] {why}; reopening the portal session.");
        drop(old);
        self.changed.notify_all();
        true
    }

    /// Note that `epoch`'s output stream is delivering frames again, ending the recovery budget
    /// of the loss that reopened it. A stale epoch's report is ignored.
    fn stream_recovered(&self, epoch: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.live.as_ref().is_some_and(|l| l.epoch == epoch) {
            inner.reopen_deadline = None;
        }
    }

    /// Give up on a session whose recovery budget has ended. A host session is fatal, while a
    /// grown virtual monitor goes idle so its capture thread keeps listening for the next Start.
    /// Returns whether capture should keep its thread running.
    fn recovery_ended(&self, why: String) -> bool {
        if !self.virtual_src {
            self.mark_dead(why);
            return false;
        }
        let old = {
            let mut inner = self.inner.lock().unwrap();
            eprintln!("[HostCapture] virtual monitor session failed: {why}");
            inner.wanted = false;
            inner.clear_recovery();
            inner.live.take()
        };
        drop(old);
        self.changed.notify_all();
        true
    }

    /// Report `epoch`'s session lost (`session_lost`), giving it up once its recovery budget
    /// has ended (`recovery_ended`). Returns whether the capture thread keeps running.
    fn lose_session(&self, epoch: u64, why: String) -> bool {
        self.session_lost(epoch, why.clone()) || self.recovery_ended(why)
    }

    fn mark_dead(&self, why: String) {
        let mut inner = self.inner.lock().unwrap();
        if inner.dead.is_none() {
            eprintln!("[HostCapture] portal session lost: {why}");
            inner.dead = Some(why);
        }
        inner.live = None;
        self.changed.notify_all();
    }

    fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        inner.live = None;
        self.changed.notify_all();
    }
}

/// The cursor mode a portal session asks for (`CURSOR_*`). The host's monitors outlive their
/// session, so theirs asks for the cursor painted in (embedded) or for the metadata the page
/// draws from, as the consumer wants. A grown display's virtual monitor lives only as long as
/// its session, and a session's cursor mode is fixed when it selects its sources, so that
/// session asks for the metadata whatever the consumer wants and the consumer paints the
/// cursor into the frames itself (`HostCursor`): a cursor toggle then leaves the session, and
/// the monitor, as they are. A session that captures nothing has no cursor to stream.
fn session_cursor_request(capture: bool, virtual_src: bool, paint: bool) -> u32 {
    if capture && (virtual_src || !paint) {
        portal::CURSOR_METADATA
    } else {
        portal::CURSOR_EMBEDDED
    }
}

/// Whether a live session streaming `live_mode`, on a portal that offered `available`, is
/// reopened for a consumer that now wants `paint`: only when the mode it would ask for comes
/// out other than the one it has. A grown display's session never is, and on a portal without
/// metadata neither is the host's, whose cursor stays what the portal offers (embedded, or
/// hidden where it offers only that) whatever the consumer wants.
fn reopens_for_cursor(
    capture: bool,
    virtual_src: bool,
    paint: bool,
    live_mode: u32,
    available: u32,
) -> bool {
    portal::resolve_cursor_mode(
        session_cursor_request(capture, virtual_src, paint),
        available,
    ) != live_mode
}

/// Whether the consumer paints the cursor into a stream's frames itself: it wants the cursor
/// painted, and the session streams it as metadata.
fn consumer_paints_cursor(paint: bool, live_mode: u32) -> bool {
    paint && live_mode == portal::CURSOR_METADATA
}

/// Whether a failed reopen may have spent the restore token it submitted without receiving a
/// fresh one. Restore tokens are single-use, so a retry must not submit the same one again.
fn restore_token_lost(submitted: Option<&str>, available: Option<&str>) -> bool {
    submitted.is_some() && available.is_none()
}

/// The recovery deadline for a lost session: keep a running budget across a stream setup
/// failure, start one for a healthy session's first loss, and return `None` once it has ended.
fn next_recovery_deadline(existing: Option<Instant>, now: Instant) -> Option<Instant> {
    match existing {
        Some(deadline) if now < deadline => Some(deadline),
        Some(_) => None,
        None => Some(now + PORTAL_REOPEN_TIMEOUT),
    }
}

/// Why opening a portal session failed. A portal refusal can fall back to a capture-only
/// session; a PipeWire failure happens after the portal opened, so it goes through the reopen
/// retry path instead of silently dropping input.
enum OpenFailure {
    Portal(String),
    PipeWire(String),
}

impl std::fmt::Display for OpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Portal(e) | Self::PipeWire(e) => f.write_str(e),
        }
    }
}

/// The portal thread: opens the session once the first Start has decided the cursor mode,
/// reopens it (restoring with the token the backend gave) whenever the mode it asks for
/// changes (`reopens_for_cursor`) or a live session was lost (`PortalCtl::session_lost`), and
/// ends with the host session. A lost session waits for PipeWire to return, where this process
/// can see the daemon (`PortalInner::probes_pipewire`), and retries for a few seconds while the
/// portal backend restarts; it stops retrying once a failed attempt has spent the restore token
/// without a replacement, and a fresh open that fails still ends the host session. A grown
/// display's session is open only while the display wants it (`PortalCtl::set_wanted`), so one
/// the portal finishes opening after that ended is closed rather than kept.
fn portal_thread(ctl: Arc<PortalCtl>) {
    loop {
        let (paint, mut token) = {
            let mut inner = ctl.inner.lock().unwrap();
            loop {
                if inner.closed || inner.dead.is_some() {
                    return;
                }
                if inner.wanted
                    && let Some(p) = inner.paint
                    && (inner.reopen
                        || inner.live.as_ref().is_none_or(|l| {
                            reopens_for_cursor(
                                ctl.capture,
                                ctl.virtual_src,
                                p,
                                l.session.cursor_mode,
                                l.session.cursor_modes,
                            )
                        }))
                {
                    break (
                        p,
                        (!ctl.direct)
                            .then(|| portal::saved_restore_token(ctl.virtual_src))
                            .flatten(),
                    );
                }
                inner = ctl.changed.wait(inner).unwrap();
            }
        };
        // The outgoing session closes outside the lock; its Close is what stops the backend's
        // streams before the new session asks for them again.
        let old = ctl.inner.lock().unwrap().live.take();
        drop(old);
        let cursor_mode = session_cursor_request(ctl.capture, ctl.virtual_src, paint);
        let open = |devices: u32,
                    token: Option<&str>|
         -> Result<(PortalSession, Option<Arc<PwCore>>), OpenFailure> {
            let session = if ctl.virtual_src {
                if ctl.direct {
                    PortalSession::open_mutter(devices, cursor_mode)
                } else {
                    PortalSession::open_virtual(cursor_mode, token)
                }
            } else {
                PortalSession::open(ctl.capture, devices, cursor_mode, token)
            }
            .map_err(OpenFailure::Portal)?;
            let core = if ctl.capture {
                Some(
                    PwCore::connect(
                        session
                            .open_pipewire_remote()
                            .map_err(OpenFailure::PipeWire)?,
                    )
                    .map_err(OpenFailure::PipeWire)?,
                )
            } else {
                None
            };
            Ok((session, core))
        };
        // A host that grants the screen but refuses the input devices answers the whole request as
        // a refusal, so asking again for capture alone is what turns that into a session with
        // video and no injection, rather than no session at all. A lost session waits for
        // PipeWire itself, so a restart does not spend the restore token on a portal session
        // that cannot deliver frames yet.
        let (reopening, probes, capture_only) = {
            let inner = ctl.inner.lock().unwrap();
            (inner.reopen, inner.probes_pipewire, inner.capture_only)
        };
        let mut token_spent = false;
        let mut fell_back = false;
        let opened = if ctl.capture
            && reopening
            && probes
            && !crate::wayland::pwcapture::daemon_reachable()
        {
            Err(OpenFailure::PipeWire(
                "PipeWire daemon is not reachable".to_string(),
            ))
        } else {
            let mut opened = open(ctl.devices, token.as_deref());
            // A refusal while PipeWire and the portal backend restart is transient, so a lost
            // session with input is retried whole rather than replaced by one without it.
            if ctl.capture
                && ctl.devices != 0
                && !ctl.direct
                && (!reopening || capture_only)
                && let Err(OpenFailure::Portal(e)) = &opened
            {
                let e = e.clone();
                eprintln!(
                    "[HostCapture] portal refused keyboard and pointer ({e}); capturing without them."
                );
                let available = portal::saved_restore_token(ctl.virtual_src);
                token_spent = restore_token_lost(token.as_deref(), available.as_deref());
                token = available;
                fell_back = true;
                opened = open(0, token.as_deref());
            }
            opened
        };
        let probes = ctl.capture && opened.is_ok() && crate::wayland::pwcapture::daemon_reachable();
        let mut inner = ctl.inner.lock().unwrap();
        if !inner.wanted || inner.closed {
            // The display went idle, or the host session ended, while the portal answered:
            // the session closes outside the lock, taking a virtual monitor nothing reads.
            inner.clear_recovery();
            drop(inner);
            drop(opened);
            continue;
        }
        match opened {
            Ok((session, core)) => {
                inner.session_opened();
                inner.probes_pipewire = probes;
                inner.capture_only = fell_back;
                inner.epoch += 1;
                // Prefer libei where the backend offers it: the injector is kept only once its
                // handshake binds a device, and a successful ConnectToEIS makes the session
                // refuse the Notify* methods, so the choice stands for the session's life.
                let live = PortalLive {
                    _clipboard: ctl.clipboard.as_ref().and_then(|hub| hub.attach(&session)),
                    session,
                    core,
                    epoch: inner.epoch,
                    ei: OnceLock::new(),
                };
                if !ctl.direct {
                    live.connect_eis();
                }
                let session = &live.session;
                println!(
                    "[HostCapture] portal session open: {} stream(s), devices {}{}, cursor {}, input via {}.",
                    session.streams.len(),
                    if session.devices & portal::DEVICE_KEYBOARD != 0 {
                        "keyboard "
                    } else {
                        ""
                    },
                    if session.devices & portal::DEVICE_POINTER != 0 {
                        "pointer"
                    } else {
                        ""
                    },
                    match session.cursor_mode {
                        portal::CURSOR_METADATA => "metadata",
                        portal::CURSOR_EMBEDDED => "embedded",
                        _ => "hidden",
                    },
                    if live.ei().is_some() {
                        "libei"
                    } else if ctl.direct && session.eis_capable() {
                        "libei from the first frame on"
                    } else {
                        "portal notify"
                    }
                );
                // Mutter divides the spec's logical point by the monitor's scale, and the frontend
                // refuses one past the logical size, so only the backend can convert it.
                if live.ei.get().is_some_and(Option::is_none)
                    && session.mutter
                    && session.devices & portal::DEVICE_POINTER != 0
                {
                    eprintln!(
                        "[HostCapture] Mutter takes the portal's absolute pointer motion in the stream's pixels: on a scaled monitor the pointer lands at 1/scale of where it points unless the portal backend converts it, which xdg-desktop-portal-gnome does not."
                    );
                }
                inner.live = Some(Arc::new(live));
            }
            Err(e) => {
                let token_lost = inner.reopen
                    && (token_spent || {
                        let available = portal::saved_restore_token(ctl.virtual_src);
                        restore_token_lost(token.as_deref(), available.as_deref())
                    });
                if inner.reopen
                    && !token_lost
                    && let Some(deadline) = inner.reopen_deadline
                    && Instant::now() < deadline
                {
                    if !inner.reopen_logged {
                        inner.reopen_logged = true;
                        eprintln!(
                            "[HostCapture] portal session reopen failed: {e}; retrying while PipeWire comes back."
                        );
                    }
                    // Let PipeWire and the portal backend finish restarting; a state change
                    // wakes the wait early without shortening the retry budget.
                    let wait =
                        PORTAL_REOPEN_RETRY.min(deadline.saturating_duration_since(Instant::now()));
                    let _ = ctl.changed.wait_timeout(inner, wait).unwrap();
                    continue;
                }
                if token_lost {
                    eprintln!(
                        "[HostCapture] portal restore token was spent by the failed reopen; not retrying without it."
                    );
                }
                if ctl.virtual_src {
                    eprintln!("[HostCapture] virtual monitor session failed: {e}");
                    inner.wanted = false;
                    inner.clear_recovery();
                } else {
                    eprintln!("[HostCapture] portal session failed: {e}");
                    inner.dead = Some(e.to_string());
                }
            }
        }
        ctl.changed.notify_all();
    }
}

/// [`HostSession::place_keysyms`] in the keymap `text` with `layout` active.
fn place_keysyms(text: &str, layout: u32, keysyms: &[u32]) -> Vec<(u32, u32)> {
    let Some(keymap) = crate::wayland::eikeymap::TextKeymap::new(text.to_string()) else {
        return vec![(0, 0); keysyms.len()];
    };
    keysyms
        .iter()
        .map(|&sym| keymap.place(sym, layout).unwrap_or((0, 0)))
        .collect()
}

/// Ask the portal for an EIS socket and bring an injector up on it, or `None` when the backend
/// refuses `ConnectToEIS` (leaving the `Notify*` path live) or the EIS handshake binds nothing.
/// A session that granted an EIS socket may refuse `Notify*` even if the handshake failed.
fn open_eis(session: &PortalSession) -> Option<EiInjector> {
    let fd = match session.connect_to_eis() {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!(
                "[HostCapture] portal offers no EIS socket ({e}); input goes through the portal."
            );
            return None;
        }
    };
    let setter = session
        .keymap_setter()
        .map(|k| Box::new(k) as Box<dyn KeymapSetter>);
    match EiInjector::spawn(fd, setter) {
        Ok(ei) => Some(ei),
        Err(e) => {
            eprintln!(
                "[HostCapture] EIS injector unavailable ({e}); the portal may refuse input on this session."
            );
            None
        }
    }
}

/// The dmabuf formats a portal stream offers the host for a consumer that reads `reader`'s
/// layouts: each of `formats` with the modifiers it would misread left out, so the host
/// allocates buffers the encoder imports as laid out rather than ones it cannot read.
fn offered(formats: &[(u32, Vec<u64>)], reader: DmabufReader) -> Vec<(u32, Vec<u64>)> {
    formats
        .iter()
        .map(|(code, mods)| {
            (
                *code,
                mods.iter().copied().filter(|&m| reader.reads(m)).collect(),
            )
        })
        .collect()
}

/// The capture thread of a portal-fed output: it holds the PipeWire stream of the output's
/// portal stream for as long as a Start aims at it, re-offering the stream's configuration
/// on every change, returning released buffers, and following the portal session across
/// reopenings. Frames themselves are published by the stream's own thread.
fn portal_capture_loop(
    index: usize,
    ctl: Arc<PortalCtl>,
    from_main: Receiver<ToHost>,
    sink: FrameSink,
    cursor_tx: CursorSender,
    dma_formats: Vec<(u32, Vec<u64>)>,
    geoms: Vec<OutputGeom>,
) -> Result<(), String> {
    let grown = ctl.virtual_src;
    let rank = if grown { 0 } else { index };
    let mut want: Option<Want> = None;
    let mut origin = (0, 0);
    let mut stream: Option<(PwStream, u64)> = None;
    // This output lost its stream and no replacement has delivered a frame yet.
    let mut recovering = false;
    let mut warned_unshared = false;
    loop {
        let first = match from_main.recv_timeout(Duration::from_millis(100)) {
            Ok(m) => Some(m),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let mut pending: Vec<ToHost> = first.into_iter().collect();
        loop {
            match from_main.try_recv() {
                Ok(m) => pending.push(m),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        for msg in pending {
            match msg {
                ToHost::Release { generation, slot } => {
                    if let Some((s, _)) = &stream {
                        s.release(generation, slot);
                    }
                }
                ToHost::Idle => {
                    want = None;
                    if let Some((s, _)) = &stream {
                        s.release_all();
                        s.set_active(false);
                    }
                    if grown {
                        stream = None;
                        ctl.set_wanted(false);
                    }
                }
                ToHost::Start {
                    width,
                    height,
                    origin: at,
                    zero_copy,
                    paint_cursor,
                    fps_milli,
                    scale,
                } => {
                    origin = at;
                    want = Some(Want {
                        size: (width, height),
                        zero_copy,
                        paint_cursor,
                        fps_milli,
                        scale,
                    });
                    if grown {
                        ctl.set_paint(paint_cursor);
                        ctl.set_wanted(true);
                    }
                }
            }
        }
        let failed = stream.as_ref().and_then(|(s, epoch)| {
            if s.errored() {
                Some((*epoch, "PipeWire stream failed"))
            } else {
                s.lost().then_some((*epoch, "PipeWire connection lost"))
            }
        });
        if let Some((epoch, what)) = failed {
            stream = None;
            recovering = true;
            let why = format!("output {index}: {what}");
            if !ctl.lose_session(epoch, why.clone()) {
                return Err(why);
            }
            continue;
        }
        if let Some(l) = ctl.live()
            && l.session.ended()
        {
            stream = None;
            recovering = true;
            let why = format!("output {index}: Mutter ended the session");
            if !ctl.lose_session(l.epoch, why.clone()) {
                return Err(why);
            }
            continue;
        }
        let live = ctl.live();
        if let Some((_, epoch)) = &stream
            && live.as_ref().is_none_or(|l| l.epoch != *epoch)
        {
            stream = None;
            recovering = true;
        }
        // An output that lost its stream and went idle meanwhile has nothing left to recover;
        // an output that never captured does not end another one's budget.
        if let Some(live) = &live
            && want.is_none()
            && recovering
        {
            recovering = false;
            ctl.stream_recovered(live.epoch);
        }
        let Some(w) = want else { continue };
        let Some(live) = live else { continue };
        let Some(core) = live.core.as_ref() else {
            continue;
        };
        let assigned = assign_streams(&live.session.streams, &geoms).stream_for_rank(rank);
        let host_virtual = assigned.and_then(|i| live.session.streams[i].source_type)
            == Some(crate::wayland::portal::SOURCE_VIRTUAL);
        let (expect, exact_size) =
            consume_size(grown, host_virtual, w.size, geoms.get(rank).map(|g| g.mode));
        let offer = w
            .zero_copy
            .map_or_else(Vec::new, |reader| offered(&dma_formats, reader));
        let cfg = StreamConfig {
            zero_copy: offer.iter().any(|(_, mods)| !mods.is_empty()),
            dma_formats: offer,
            fps_milli: w.fps_milli,
            expect,
            place: crate::wayland::pwcapture::CursorPlace {
                origin,
                size: w.size,
                // The logical size the portal announces for the stream, as injection reads it
                // (`HostSession::scale_at`), else the output's. A grown monitor's is the
                // display's: the host is unscaled, and the monitor takes its size from the
                // stream after the portal announced one.
                logical: if grown {
                    w.size
                } else {
                    assigned
                        .and_then(|si| live.session.streams[si].size)
                        .or_else(|| geoms.get(rank).map(|g| g.logical))
                        .unwrap_or((0, 0))
                },
            },
            exact_size,
            scale: w.scale,
            draw_cursor: consumer_paints_cursor(w.paint_cursor, live.session.cursor_mode),
        };
        match &stream {
            Some((s, _)) => {
                s.reconfigure(cfg);
                s.set_active(true);
                if s.frames() > 0 {
                    live.connect_eis();
                    recovering = false;
                    ctl.stream_recovered(live.epoch);
                }
            }
            None => {
                let Some(si) = assigned else {
                    if !warned_unshared {
                        warned_unshared = true;
                        eprintln!(
                            "[HostCapture] output {index}: the portal shares no stream for it; nothing captured."
                        );
                    }
                    continue;
                };
                match PwStream::connect(
                    core,
                    live.session.streams[si].node_id,
                    sink.clone(),
                    cursor_tx.clone(),
                    cfg,
                ) {
                    Ok(s) => stream = Some((s, live.epoch)),
                    Err(e) => {
                        recovering = true;
                        let why = format!("output {index}: {e}");
                        if !ctl.lose_session(live.epoch, why.clone()) {
                            return Err(why);
                        }
                    }
                }
            }
        }
    }
}

// Dropping the session closes its portal sessions (`HostSession`'s `Drop`) and drops
// every channel sender and wake-pipe write end; the capture and control threads
// observe the disconnect (poll sees POLLHUP) and exit on their own.

// ---------------------------------------------------------------------------
// Control thread: pumps the primary connection and applies layout requests.
// ---------------------------------------------------------------------------

fn control_loop(
    conn: Connection,
    mut queue: EventQueue<CtrlState>,
    mut state: CtrlState,
    ctrl_rx: Receiver<CtrlMsg>,
    wake_rd: OwnedFd,
    ledger: Arc<Mutex<LayoutLedger>>,
) {
    let qh = queue.handle();
    let mut last_slots: Option<Vec<LayoutSlot>> = None;
    let mut named = named_outputs(&state);
    loop {
        let mut pending: Option<(u64, Vec<LayoutSlot>)> = None;
        loop {
            match ctrl_rx.try_recv() {
                Ok(CtrlMsg::Apply { epoch, slots }) => pending = Some((epoch, slots)),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        if let Some((epoch, slots)) = pending {
            let realized = apply_layout(&conn, &mut queue, &mut state, &qh, &slots);
            ledger.lock().unwrap().decide(epoch, realized);
            last_slots = Some(slots);
        }
        if queue.dispatch_pending(&mut state).is_err() {
            return;
        }
        let now_named = named_outputs(&state);
        if now_named != named {
            named = now_named;
            if state.output_mgr.is_none()
                && let Some(slots) = &last_slots
            {
                let slots = slots.clone();
                apply_layout(&conn, &mut queue, &mut state, &qh, &slots);
            }
        }
        let _ = queue.flush();
        if let Some(guard) = conn.prepare_read() {
            match wait_readable2(
                guard.connection_fd().as_raw_fd(),
                wake_rd.as_raw_fd(),
                Some(Duration::from_secs(1)),
            ) {
                Ok((wl, wake)) => {
                    if wake {
                        drain_pipe(wake_rd.as_raw_fd());
                    }
                    if wl {
                        guard.read().ok();
                    } else {
                        drop(guard);
                    }
                }
                Err(_) => return,
            }
        }
    }
}

/// Ask the host (wlr-output-management) to give every active output its wanted mode and
/// layout position in one atomic configuration. Retries across a `canceled` (stale serial).
/// Returns whether the host said it applied the layout: `false` for a refusal, no answer by
/// `LAYOUT_DEADLINE`, or no manager at all (KWin offers only its own kde_output_management
/// protocol). Either answer settles the request, and the session owner then re-sizes its
/// capture to the mode the host announces, so capture follows the host instead of gating
/// forever on a size it will never produce. A Mutter host growing a display has its monitors
/// placed through DisplayConfig while that display captures (`mutterclient`), and still
/// answers `false`: the arranger moves monitors and sets no mode, and the grown monitor takes
/// its size from its stream.
fn apply_layout(
    conn: &Connection,
    queue: &mut EventQueue<CtrlState>,
    state: &mut CtrlState,
    qh: &QueueHandle<CtrlState>,
    slots: &[LayoutSlot],
) -> bool {
    let Some(mgr) = state.output_mgr.clone() else {
        if state.arrange_grown && slots.len() > state.order.len() {
            let want = layout_request(state, slots);
            match crate::wayland::mutterclient::apply(&want) {
                Ok(true) => {
                    eprintln!("[HostCapture] arranged the Mutter host's monitors: {want:?}.")
                }
                Ok(false) => {}
                Err(e) => eprintln!("[HostCapture] Mutter refused the layout: {e}."),
            }
        }
        eprintln!(
            "[HostCapture] host lacks zwlr_output_manager_v1; capture follows the host's own size."
        );
        return false;
    };
    let deadline = Instant::now() + LAYOUT_DEADLINE;
    for _ in 0..3 {
        while state.om_serial.is_none() && Instant::now() < deadline {
            if !pump_ctrl(conn, queue, state) {
                return false;
            }
        }
        let Some(serial) = state.om_serial else {
            eprintln!("[HostCapture] output-management serial never arrived; resize skipped.");
            return false;
        };
        state.cfg_result = None;
        state.cfg_canceled = false;
        let cfg = mgr.create_configuration(serial, qh, ());
        let mut any = false;
        for (i, slot) in slots.iter().enumerate() {
            if !slot.active {
                continue;
            }
            let want_name = state
                .order
                .get(i)
                .and_then(|&oi| state.outputs.get(oi))
                .and_then(|(_, n)| n.clone());
            let head = match want_name
                .as_ref()
                .and_then(|n| state.heads.iter().find(|(_, hn)| hn.as_ref() == Some(n)))
                .or_else(|| state.heads.get(i))
            {
                Some((h, _)) => h.clone(),
                None => {
                    eprintln!(
                        "[HostCapture] no output-management head for output {i}; not resized."
                    );
                    continue;
                }
            };
            let cfg_head = cfg.enable_head(&head, qh, ());
            cfg_head.set_custom_mode(slot.want.0, slot.want.1, 0);
            cfg_head.set_position(slot.pos.0, slot.pos.1);
            any = true;
        }
        if !any {
            cfg.destroy();
            return false;
        }
        cfg.apply();
        let _ = queue.flush();
        while state.cfg_result.is_none() && !state.cfg_canceled && Instant::now() < deadline {
            if !pump_ctrl(conn, queue, state) {
                cfg.destroy();
                return false;
            }
        }
        cfg.destroy();
        if state.cfg_canceled {
            // Stale serial: the compositor re-announces its state with a fresh one.
            state.om_serial = None;
            continue;
        }
        if state.cfg_result != Some(true) {
            eprintln!(
                "[HostCapture] host refused the layout; capture follows the host's own size."
            );
            return false;
        }
        return true;
    }
    false
}

/// How many host outputs have announced their name: a monitor the host adds later (a
/// grown display's) is arranged once it can be named.
fn named_outputs(state: &CtrlState) -> usize {
    state.outputs.iter().filter(|(_, n)| n.is_some()).count()
}

/// How many displays a host backs: its outputs, and one more it grows on a virtual monitor
/// when the portal serves virtual sources, an arranger can place the new monitor, and the
/// host is unscaled (the arranger places a new monitor at scale 1, and a grown display's
/// pointer goes by union-layout points, which equal logical ones only at scale 1).
fn host_capacity(
    real_outputs: usize,
    virtual_ok: bool,
    arranger_ok: bool,
    unscaled: bool,
) -> usize {
    real_outputs + usize::from(virtual_ok && arranger_ok && unscaled)
}

/// Forget the name of the output the host removed (registry global `removed`): it no longer
/// holds a rank, and the count of named outputs drops.
fn forget_output<T>(globals: &[u32], outputs: &mut [(T, Option<String>)], removed: u32) {
    if let Some(i) = globals.iter().position(|g| *g == removed)
        && let Some(o) = outputs.get_mut(i)
    {
        o.1 = None;
    }
}

/// The host output name of each display rank: ordered outputs first, then the outputs the
/// host announced and named after the session started (a grown display's virtual monitor),
/// in registry order.
fn rank_names(order: &[usize], outputs: &[Option<String>], ranks: usize) -> Vec<Option<String>> {
    let late = (0..outputs.len()).filter(|i| !order.contains(i) && outputs[*i].is_some());
    order
        .iter()
        .copied()
        .chain(late)
        .take(ranks)
        .map(|i| outputs.get(i).cloned().flatten())
        .chain(std::iter::repeat(None))
        .take(ranks)
        .collect()
}

/// Every active output's host name and union-layout position, the primary first.
fn layout_request(state: &CtrlState, slots: &[LayoutSlot]) -> Vec<(String, i32, i32)> {
    let names: Vec<Option<String>> = state.outputs.iter().map(|(_, n)| n.clone()).collect();
    let ranks = rank_names(&state.order, &names, slots.len());
    slots
        .iter()
        .zip(ranks)
        .enumerate()
        .filter(|(_, (s, _))| s.active)
        .map(|(i, (slot, name))| {
            (
                name.unwrap_or_else(|| format!("#{i}")),
                slot.pos.0,
                slot.pos.1,
            )
        })
        .collect()
}

/// One bounded dispatch step for the control connection (false = connection died).
fn pump_ctrl(conn: &Connection, queue: &mut EventQueue<CtrlState>, state: &mut CtrlState) -> bool {
    if queue.dispatch_pending(state).is_err() {
        return false;
    }
    let _ = queue.flush();
    let Some(guard) = conn.prepare_read() else {
        return true;
    };
    match crate::wayland::wlclient::wait_readable(
        guard.connection_fd().as_raw_fd(),
        Duration::from_millis(200),
    ) {
        Ok(readable) => {
            if readable {
                guard.read().ok();
            } else {
                drop(guard);
            }
            true
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Capture threads: one connection + screencopy loop per host output.
// ---------------------------------------------------------------------------

fn fourcc_to_gbm(fourcc: u32) -> GbmFormat {
    // XR24 / AR24; anything else falls back to ARGB (the encoder reads BGRA bytes
    // and ignores alpha).
    match fourcc {
        0x34325258 => GbmFormat::Xrgb8888,
        _ => GbmFormat::Argb8888,
    }
}

/// A dmabuf-backed capture slot: a GBM buffer object from pixelflux's render node,
/// exported and wrapped in a host `wl_buffer`. `modifiers` narrows the allocation to
/// what the host advertised; empty leaves the driver's choice, which the host learns
/// through the params anyway. `Ok(None)` means the host refused the import (wrong
/// device, unsupported modifier): the caller degrades to shm slots instead of dying
/// to the protocol error `create_immed` would raise.
#[allow(clippy::too_many_arguments)]
fn alloc_gpu_slot(
    conn: &Connection,
    queue: &mut EventQueue<CaptureState>,
    state: &mut CaptureState,
    wake: RawFd,
    dev: &GbmDevice<File>,
    dmabuf_global: &ZwpLinuxDmabufV1,
    fourcc: u32,
    w: i32,
    h: i32,
    modifiers: &[u64],
) -> Result<Option<SlotBuffer>, String> {
    let qh = queue.handle();
    let format = fourcc_to_gbm(fourcc);
    let bo = if modifiers.is_empty() {
        crate::wayland::thread::alloc_render_target(dev, w as u32, h as u32, format)
    } else {
        // Without the flags argument, which implies the rendering use asked for either
        // way: the entry point taking flags is Mesa 21.1 and later, and an extension
        // referencing it does not load against an older libgbm at all.
        dev.create_buffer_object_with_modifiers::<()>(
            w as u32,
            h as u32,
            format,
            modifiers.iter().map(|&m| gbm::Modifier::from(m)),
        )
        .or_else(|_| crate::wayland::thread::alloc_render_target(dev, w as u32, h as u32, format))
    }
    .map_err(|e| format!("GBM allocation {w}x{h}: {e:?}"))?;
    let dmabuf = crate::wayland::thread::create_dmabuf_from_bo(&bo);
    let params = dmabuf_global.create_params(&qh, ());
    let modifier: u64 = dmabuf.format().modifier.into();
    for (i, handle) in dmabuf.handles().enumerate() {
        params.add(
            handle,
            i as u32,
            dmabuf.offsets().nth(i).unwrap_or(0),
            dmabuf.strides().nth(i).unwrap_or(0),
            (modifier >> 32) as u32,
            (modifier & 0xffff_ffff) as u32,
        );
    }
    state.params_created = None;
    state.params_failed = false;
    params.create(w, h, fourcc, zwp_linux_buffer_params_v1::Flags::empty());
    loop {
        match pump_until(
            conn,
            queue,
            state,
            wake,
            Some(Duration::from_secs(2)),
            |s| s.params_created.is_some() || s.params_failed,
        )? {
            Pump::Done => break,
            Pump::Control => continue,
            Pump::Timeout => {
                params.destroy();
                return Err("host answered neither created nor failed for the dmabuf".into());
            }
        }
    }
    params.destroy();
    match state.params_created.take() {
        Some(wl) => Ok(Some(SlotBuffer::Gpu {
            _bo: bo,
            dmabuf,
            wl,
        })),
        None => Ok(None),
    }
}

/// An shm-backed capture slot in a memfd pool the CPU consumer reads in place.
fn alloc_cpu_slot(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<CaptureState>,
    format: u32,
    w: i32,
    h: i32,
    stride: i32,
) -> Result<SlotBuffer, String> {
    let size = (stride * h) as usize;
    let fd = memfd_with(&vec![0u8; size])?;
    let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
    let wl = pool.create_buffer(
        0,
        w,
        h,
        stride,
        WEnum::<wl_shm::Format>::from(format)
            .into_result()
            .unwrap_or(wl_shm::Format::Xrgb8888),
        qh,
        (),
    );
    let file = File::from(fd);
    let map = unsafe { memmap2::MmapMut::map_mut(&file) }.map_err(|e| format!("shm map: {e}"))?;
    Ok(SlotBuffer::Cpu {
        _pool: pool,
        map: Arc::new(map),
        stride,
        format,
        wl,
    })
}

/// What a control-channel drain decided while a capture wait was in progress.
enum Ctl {
    None,
    Renegotiate,
    Idle,
    Dead,
}

enum Pump {
    Done,
    Control,
    Timeout,
}

/// Dispatch events until `done(state)` holds, waiting on the Wayland socket and
/// the wake pipe together so control messages interrupt any capture wait. The
/// predicate is re-checked after every dispatch, so a wait whose condition was
/// satisfied by already-queued events returns without ever blocking.
fn pump_until(
    conn: &Connection,
    queue: &mut EventQueue<CaptureState>,
    state: &mut CaptureState,
    wake_rd: RawFd,
    timeout: Option<Duration>,
    done: impl Fn(&CaptureState) -> bool,
) -> Result<Pump, String> {
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        queue
            .dispatch_pending(state)
            .map_err(|e| format!("dispatch: {e}"))?;
        if done(state) {
            return Ok(Pump::Done);
        }
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        let remaining = match deadline {
            Some(d) => match d.checked_duration_since(Instant::now()) {
                Some(r) => Some(r),
                None => return Ok(Pump::Timeout),
            },
            None => None,
        };
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let (wl, wake) = wait_readable2(guard.connection_fd().as_raw_fd(), wake_rd, remaining)?;
        if wake {
            drop(guard);
            drain_pipe(wake_rd);
            return Ok(Pump::Control);
        }
        if wl {
            guard.read().ok();
        } else {
            drop(guard);
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(Pump::Timeout);
            }
        }
    }
}

fn capture_loop(
    display: &str,
    index: usize,
    expect_name: Option<String>,
    gbm_path: Option<std::path::PathBuf>,
    from_main: Receiver<ToHost>,
    wake_rd: OwnedFd,
    frames: FrameSink,
) -> Result<(), String> {
    let path = socket_path(display).ok_or("XDG_RUNTIME_DIR is unset")?;
    let stream = UnixStream::connect(&path).map_err(|e| format!("connect {path}: {e}"))?;
    let conn = Connection::from_socket(stream).map_err(|e| format!("wayland setup: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = CaptureState::default();
    bounded_roundtrip(&conn, &mut queue, &mut state)?;
    // Names (wl_output v4) arrive after the binds from the first round-trip.
    bounded_roundtrip(&conn, &mut queue, &mut state)?;

    // Select this thread's output by the name the control connection assigned
    // it; ordering fallback only when the host names nothing.
    let by_name = expect_name.as_ref().and_then(|expect| {
        state
            .outputs
            .iter()
            .find(|(_, n)| n.as_ref() == Some(expect))
            .cloned()
    });
    let (output, _name) = match by_name {
        Some(o) => o,
        None => {
            let mut order: Vec<usize> = (0..state.outputs.len()).collect();
            order.sort_by_key(|&i| output_order_key(state.outputs[i].1.as_ref(), i));
            let oi = *order
                .get(index)
                .ok_or_else(|| format!("host has no wl_output {index}"))?;
            state.outputs[oi].clone()
        }
    };
    let gbm = gbm_path
        .as_ref()
        .and_then(|p| File::options().read(true).write(true).open(p).ok())
        .and_then(|f| GbmDevice::new(f).ok());
    let wake = wake_rd.as_raw_fd();

    // Hosts speaking ext-image-copy-capture (wlroots 0.19+, KWin 6.2+, cosmic) get a
    // persistent session with compositor-side damage gating; everything else takes
    // wlr-screencopy v3 below, unchanged. PIXELFLUX_HOST_CAPTURE=zwlr forces the
    // fallback for triage.
    // The current aim outlives the ext attempt: a Start consumed while that session was
    // being opened still drives the wlr-screencopy fallback.
    let mut want: Option<Want> = None;
    let force = std::env::var("PIXELFLUX_HOST_CAPTURE").unwrap_or_default();
    if force != "zwlr" && state.ext_capture.is_some() && state.ext_source_mgr.is_some() {
        match capture_loop_ext(
            &conn,
            &mut queue,
            &mut state,
            &output,
            gbm.as_ref(),
            wake,
            index,
            &from_main,
            &frames,
            &mut want,
        ) {
            ExtOutcome::Finished => return Ok(()),
            ExtOutcome::Unavailable(e) => {
                eprintln!(
                    "[HostCapture] output {index}: ext capture unavailable ({e}); using wlr-screencopy."
                );
            }
        }
    }

    let screencopy = state
        .screencopy
        .clone()
        .ok_or("no zwlr_screencopy_manager_v1")?;

    let mut slots: Vec<Option<SlotBuffer>> = (0..SLOTS).map(|_| None).collect();
    let mut free: Vec<usize> = (0..SLOTS).collect();
    let mut generation: u64 = 0;
    let mut announced: Option<(i32, i32)> = None;
    let mut warned_mismatch = false;
    let mut consecutive_failures = 0u32;
    // Buffer type the currently allocated slots hold; None while none exist.
    let mut slot_zero_copy: Option<Option<DmabufReader>> = None;
    let mut gpu_refused = false;

    'main: loop {
        // Drain control; block while idle or out of slots.
        loop {
            let blocking = want.is_none() || free.is_empty();
            let msg = if blocking {
                match from_main.recv() {
                    Ok(m) => m,
                    Err(_) => return Ok(()),
                }
            } else {
                match from_main.try_recv() {
                    Ok(m) => m,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            };
            match msg {
                ToHost::Release {
                    generation: g,
                    slot,
                } => {
                    if g == generation {
                        free.push(slot);
                    }
                }
                ToHost::Idle => want = None,
                ToHost::Start {
                    width,
                    height,
                    zero_copy,
                    paint_cursor,
                    fps_milli,
                    ..
                } => {
                    let next = Want {
                        size: (width, height),
                        zero_copy,
                        paint_cursor,
                        fps_milli,
                        scale: None,
                    };
                    if want != Some(next) {
                        warned_mismatch = false;
                    }
                    want = Some(next);
                }
            }
        }
        let (want_w, want_h, want_zero_copy, want_paint) = match want {
            Some(w) => (w.size.0, w.size.1, w.zero_copy, w.paint_cursor),
            None => continue,
        };

        // One frame: negotiate, attach our buffer, wait for damage. Control
        // messages (resize, idle, teardown) interrupt any of the waits.
        state.reset_frame();
        let frame = screencopy.capture_output(i32::from(want_paint), &output, &qh, ());
        loop {
            match pump_until(&conn, &mut queue, &mut state, wake, None, |s| {
                s.buffer_done || s.failed
            })? {
                Pump::Done => break,
                Pump::Control => match drain_ctl(&from_main, generation, &mut free, &mut want) {
                    Ctl::None => {}
                    Ctl::Renegotiate | Ctl::Idle => {
                        frame.destroy();
                        continue 'main;
                    }
                    Ctl::Dead => {
                        frame.destroy();
                        return Ok(());
                    }
                },
                Pump::Timeout => {}
            }
        }
        if state.failed {
            frame.destroy();
            consecutive_failures += 1;
            if consecutive_failures == 3 {
                eprintln!(
                    "[HostCapture] output {index}: repeated screencopy failures; is the output alive?"
                );
            }
            let _ = pump_until(
                &conn,
                &mut queue,
                &mut state,
                wake,
                Some(Duration::from_millis(100)),
                |_| false,
            );
            continue;
        }

        let (fw, fh) = state
            .announce_dmabuf
            .map(|(_, w, h)| (w, h))
            .or(state.announce_shm.map(|(_, w, h, _)| (w, h)))
            .ok_or("screencopy announced no buffer type")?;
        let mut renegotiate = false;
        if announced != Some((fw, fh)) {
            announced = Some((fw, fh));
            eprintln!(
                "[HostCapture] output {index} negotiated: {fw}x{fh} gbm={} dmabuf_global={} dmabuf_announce={:?} shm={:?}",
                gbm.is_some(),
                state.dmabuf.is_some(),
                state.announce_dmabuf,
                state.announce_shm,
            );
            renegotiate = true;
        }
        if slot_zero_copy.is_some_and(|z| z != want_zero_copy) {
            // The consumer switched between importing dmabufs and reading pixels (an
            // encoder demoted, or a restart with different encode settings), so the
            // allocated buffers are the wrong kind.
            renegotiate = true;
        }
        if renegotiate {
            // Drop the stale buffers. The generation bump makes any release still in
            // flight for them a no-op.
            for s in slots.iter_mut() {
                *s = None;
            }
            free = (0..SLOTS).collect();
            slot_zero_copy = None;
            gpu_refused = false;
            generation += 1;
        }
        if (fw, fh) != (want_w, want_h) {
            // The encoder is configured for (want_w, want_h): hold frames until
            // the host applies the resize rather than encode mismatched buffers.
            frame.destroy();
            if !warned_mismatch {
                warned_mismatch = true;
                eprintln!(
                    "[HostCapture] output {index}: waiting for host {want_w}x{want_h} (currently {fw}x{fh})."
                );
            }
            let _ = pump_until(
                &conn,
                &mut queue,
                &mut state,
                wake,
                Some(Duration::from_millis(150)),
                |_| false,
            );
            continue;
        }
        warned_mismatch = false;

        let slot_idx = *free.last().unwrap();
        if slots[slot_idx].is_none() {
            // Only a consumer that imports dmabufs gets GPU slots; anything reading the
            // pixels on the CPU takes the shm path even where the host offers dmabuf.
            slot_zero_copy = Some(want_zero_copy);
            let mut built: Option<SlotBuffer> = None;
            if want_zero_copy.is_some() && !gpu_refused {
                let dmabuf_global = state.dmabuf.clone();
                if let (Some(dev), Some(dmabuf_global), Some((fourcc, w, h))) =
                    (gbm.as_ref(), dmabuf_global.as_ref(), state.announce_dmabuf)
                {
                    match alloc_gpu_slot(
                        &conn,
                        &mut queue,
                        &mut state,
                        wake,
                        dev,
                        dmabuf_global,
                        fourcc,
                        w,
                        h,
                        &[],
                    )? {
                        Some(slot) => built = Some(slot),
                        None => {
                            gpu_refused = true;
                            eprintln!(
                                "[HostCapture] output {index}: host refused the dmabuf import; capturing via shm."
                            );
                        }
                    }
                }
            }
            slots[slot_idx] = Some(match built {
                Some(slot) => slot,
                None => {
                    let (format, w, h, stride) =
                        state.announce_shm.ok_or("no shm fallback announced")?;
                    let shm = state.shm.clone().ok_or("host compositor lacks wl_shm")?;
                    alloc_cpu_slot(&shm, &qh, format, w, h, stride)?
                }
            });
        }
        free.pop();

        {
            let slot = slots[slot_idx].as_ref().unwrap();
            let wl = match slot {
                SlotBuffer::Gpu { wl, .. } => wl,
                SlotBuffer::Cpu { wl, .. } => wl,
            };
            frame.copy_with_damage(wl);
        }
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        let mut aborted = false;
        loop {
            match pump_until(&conn, &mut queue, &mut state, wake, None, |s| {
                s.ready || s.failed
            })? {
                Pump::Done => break,
                Pump::Control => match drain_ctl(&from_main, generation, &mut free, &mut want) {
                    Ctl::None => {}
                    Ctl::Renegotiate | Ctl::Idle => {
                        aborted = true;
                        break;
                    }
                    Ctl::Dead => {
                        frame.destroy();
                        return Ok(());
                    }
                },
                Pump::Timeout => {}
            }
        }
        frame.destroy();
        if aborted {
            free.push(slot_idx);
            continue 'main;
        }
        if state.failed {
            free.push(slot_idx);
            consecutive_failures += 1;
            if consecutive_failures == 3 {
                eprintln!(
                    "[HostCapture] output {index}: repeated screencopy failures; is the output alive?"
                );
            }
            let _ = pump_until(
                &conn,
                &mut queue,
                &mut state,
                wake,
                Some(Duration::from_millis(50)),
                |_| false,
            );
            continue;
        }
        consecutive_failures = 0;

        let damage = std::mem::take(&mut state.damage);
        let out = match slots[slot_idx].as_ref().unwrap() {
            SlotBuffer::Gpu { dmabuf, .. } => HostFrame {
                generation,
                slot: slot_idx,
                dmabuf: Some(dmabuf.clone()),
                cpu: None,
                width: fw,
                height: fh,
                damage,
                stamp_ns: crate::clock::now_ns(),
            },
            SlotBuffer::Cpu {
                map,
                stride,
                format,
                ..
            } => HostFrame {
                generation,
                slot: slot_idx,
                dmabuf: None,
                cpu: Some(HostCpuFrame {
                    map: map.clone() as Arc<dyn AsRef<[u8]> + Send + Sync>,
                    offset: 0,
                    stride: *stride as usize,
                    format: *format,
                }),
                width: fw,
                height: fh,
                damage,
                stamp_ns: crate::clock::now_ns(),
            },
        };
        match frames.send(out) {
            Ok(replaced) => free.extend(replaced.map(|f| f.slot)),
            Err(()) => return Ok(()),
        }
    }
}

/// How the ext capture loop ended: `Finished` is a normal teardown (the thread is
/// done); `Unavailable` means it could not get going, so wlr-screencopy should run.
enum ExtOutcome {
    Finished,
    Unavailable(String),
}

/// ext-image-copy-capture capture loop: one persistent session per output. The
/// compositor holds each capture until the content actually changes, so a static
/// screen costs nothing — the property `copy_with_damage` provides on the wlr path.
/// Frames land in the same slot machinery and `HostFrame` shape as that path.
#[allow(clippy::too_many_arguments)]
fn capture_loop_ext(
    conn: &Connection,
    queue: &mut EventQueue<CaptureState>,
    state: &mut CaptureState,
    output: &wl_output::WlOutput,
    gbm: Option<&GbmDevice<File>>,
    wake: RawFd,
    index: usize,
    from_main: &Receiver<ToHost>,
    frames: &FrameSink,
    want: &mut Option<Want>,
) -> ExtOutcome {
    let qh = queue.handle();
    let mut slots: Vec<Option<SlotBuffer>> = (0..SLOTS).map(|_| None).collect();
    let mut free: Vec<usize> = (0..SLOTS).collect();
    let mut generation: u64 = 0;
    let mut slot_zero_copy: Option<Option<DmabufReader>> = None;
    let mut gpu_refused = false;
    let mut seen_serial: u64 = 0;
    let mut warned_mismatch = false;
    let mut consecutive_failures = 0u32;

    let teardown = |session: &ExtImageCopyCaptureSessionV1, source: &ExtImageCaptureSourceV1| {
        session.destroy();
        source.destroy();
    };

    // The session opens with the cursor option of the first Start, which may already be
    // queued; before any Start the consumer's default (drawing the cursor itself) applies.
    let mut session_paints = false;
    let (mut source, mut session) = match open_ext_session(
        conn,
        queue,
        state,
        output,
        wake,
        index,
        from_main,
        session_paints,
        generation,
        &mut free,
        want,
    ) {
        Ok(opened) => opened,
        Err(outcome) => return outcome,
    };

    'main: loop {
        // Drain control; block while idle or out of slots.
        loop {
            let blocking = want.is_none() || free.is_empty();
            let msg = if blocking {
                match from_main.recv() {
                    Ok(m) => m,
                    Err(_) => {
                        teardown(&session, &source);
                        return ExtOutcome::Finished;
                    }
                }
            } else {
                match from_main.try_recv() {
                    Ok(m) => m,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        teardown(&session, &source);
                        return ExtOutcome::Finished;
                    }
                }
            };
            match msg {
                ToHost::Release {
                    generation: g,
                    slot,
                } => {
                    if g == generation {
                        free.push(slot);
                    }
                }
                ToHost::Idle => *want = None,
                ToHost::Start {
                    width,
                    height,
                    zero_copy,
                    paint_cursor,
                    fps_milli,
                    ..
                } => {
                    let next = Want {
                        size: (width, height),
                        zero_copy,
                        paint_cursor,
                        fps_milli,
                        scale: None,
                    };
                    if *want != Some(next) {
                        warned_mismatch = false;
                    }
                    *want = Some(next);
                }
            }
        }
        let (want_w, want_h, want_zero_copy, want_paint) = match *want {
            Some(w) => (w.size.0, w.size.1, w.zero_copy, w.paint_cursor),
            None => continue,
        };
        if state.ext_stopped {
            // The output is going away; nothing else on this connection will revive it.
            teardown(&session, &source);
            return ExtOutcome::Finished;
        }
        if want_paint != session_paints || slot_zero_copy.is_some_and(|z| z != want_zero_copy) {
            // The cursor option is fixed per session, and a session copies a still screen once,
            // so a consumer that switched between importing dmabufs and reading pixels would
            // wait for it to change: reopen with what is wanted now. The constraints arrive
            // under a new serial, which reallocates the slots below.
            slot_zero_copy = None;
            teardown(&session, &source);
            (source, session) = match open_ext_session(
                conn, queue, state, output, wake, index, from_main, want_paint, generation,
                &mut free, want,
            ) {
                Ok(opened) => opened,
                Err(outcome) => return outcome,
            };
            session_paints = want_paint;
            continue;
        }

        // Fresh constraints obsolete every allocated buffer.
        if seen_serial != state.ext_serial {
            seen_serial = state.ext_serial;
            for s in slots.iter_mut() {
                *s = None;
            }
            free = (0..SLOTS).collect();
            slot_zero_copy = None;
            gpu_refused = false;
            generation += 1;
        }

        let Some((cw, ch)) = state.ext_size else {
            teardown(&session, &source);
            return ExtOutcome::Unavailable("constraints carried no size".into());
        };
        if (cw, ch) != (want_w, want_h) {
            // The encoder is configured for (want_w, want_h): hold frames until the
            // host applies the resize rather than capture mismatched buffers.
            if !warned_mismatch {
                warned_mismatch = true;
                eprintln!(
                    "[HostCapture] output {index}: waiting for host {want_w}x{want_h} (currently {cw}x{ch})."
                );
            }
            let _ = pump_until(
                conn,
                queue,
                state,
                wake,
                Some(Duration::from_millis(150)),
                |s| s.ext_serial != seen_serial,
            );
            continue;
        }
        warned_mismatch = false;

        let slot_idx = *free.last().unwrap();
        if slots[slot_idx].is_none() {
            // Only a consumer that imports dmabufs gets GPU slots; anything reading
            // the pixels on the CPU takes the shm path even where the host offers
            // dmabuf. XR24/AR24 keep the bytes BGRA, which is what every consumer
            // downstream assumes.
            let dma_choice = [0x3432_5258u32, 0x3432_5241]
                .iter()
                .find_map(|f| state.ext_dma_formats.iter().find(|(code, _)| code == f))
                .cloned();
            slot_zero_copy = Some(want_zero_copy);
            let mut slot: Option<SlotBuffer> = None;
            if let Some(reader) = want_zero_copy
                && !gpu_refused
            {
                let dmabuf_global = state.dmabuf.clone();
                if let (Some(dev), Some(dmabuf_global), Some((fourcc, modifiers))) =
                    (gbm, dmabuf_global.as_ref(), dma_choice)
                {
                    let modifiers: Vec<u64> =
                        modifiers.into_iter().filter(|&m| reader.reads(m)).collect();
                    match alloc_gpu_slot(
                        conn,
                        queue,
                        state,
                        wake,
                        dev,
                        dmabuf_global,
                        fourcc,
                        cw,
                        ch,
                        &modifiers,
                    ) {
                        Ok(Some(built)) => slot = Some(built),
                        Ok(None) => {
                            gpu_refused = true;
                            eprintln!(
                                "[HostCapture] output {index}: host refused the dmabuf import; capturing via shm."
                            );
                        }
                        Err(e) => {
                            teardown(&session, &source);
                            return ExtOutcome::Unavailable(e);
                        }
                    }
                }
            }
            let built = match slot {
                Some(slot) => Ok(slot),
                None => {
                    let format = [1u32, 0]
                        .iter()
                        .find(|f| state.ext_shm_formats.contains(f))
                        .copied()
                        .or_else(|| state.ext_shm_formats.first().copied());
                    match (state.shm.clone(), format) {
                        (Some(shm), Some(format)) => {
                            alloc_cpu_slot(&shm, &qh, format, cw, ch, cw * 4)
                        }
                        _ => Err("host offers no usable shm format".into()),
                    }
                }
            };
            match built {
                Ok(slot) => slots[slot_idx] = Some(slot),
                Err(e) => {
                    teardown(&session, &source);
                    return ExtOutcome::Unavailable(e);
                }
            }
        }
        free.pop();

        state.reset_frame();
        let frame = {
            let slot = slots[slot_idx].as_ref().unwrap();
            let wl = match slot {
                SlotBuffer::Gpu { wl, .. } => wl,
                SlotBuffer::Cpu { wl, .. } => wl,
            };
            let frame = session.create_frame(&qh, ());
            frame.attach_buffer(wl);
            // Slots rotate, so the attached buffer holds a frame from SLOTS captures
            // ago: everything in it is stale from the host's point of view.
            frame.damage_buffer(0, 0, cw, ch);
            frame.capture();
            frame
        };
        if let Err(e) = queue.flush() {
            frame.destroy();
            teardown(&session, &source);
            return ExtOutcome::Unavailable(format!("flush: {e}"));
        }

        let mut aborted = false;
        loop {
            match pump_until(conn, queue, state, wake, None, |s| {
                s.ready || s.failed || s.ext_stopped || s.ext_serial != seen_serial
            }) {
                Ok(Pump::Done) => break,
                Ok(Pump::Control) => match drain_ctl(from_main, generation, &mut free, want) {
                    Ctl::None => {}
                    Ctl::Renegotiate | Ctl::Idle => {
                        aborted = true;
                        break;
                    }
                    Ctl::Dead => {
                        frame.destroy();
                        teardown(&session, &source);
                        return ExtOutcome::Finished;
                    }
                },
                Ok(Pump::Timeout) => {}
                Err(e) => {
                    frame.destroy();
                    teardown(&session, &source);
                    return ExtOutcome::Unavailable(e);
                }
            }
        }
        frame.destroy();
        if aborted || state.ext_serial != seen_serial {
            free.push(slot_idx);
            continue 'main;
        }
        if state.ext_stopped {
            teardown(&session, &source);
            return ExtOutcome::Finished;
        }
        if state.failed {
            free.push(slot_idx);
            if state.ext_fail_reason
                == Some(ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints)
            {
                // Constraints changed under us; the serial check above rebuilds the
                // buffers on the next pass.
                continue;
            }
            consecutive_failures += 1;
            if consecutive_failures == 3 {
                eprintln!(
                    "[HostCapture] output {index}: repeated capture failures; is the output alive?"
                );
            }
            let _ = pump_until(
                conn,
                queue,
                state,
                wake,
                Some(Duration::from_millis(50)),
                |_| false,
            );
            continue;
        }
        consecutive_failures = 0;

        let damage = std::mem::take(&mut state.damage);
        let out = match slots[slot_idx].as_ref().unwrap() {
            SlotBuffer::Gpu { dmabuf, .. } => HostFrame {
                generation,
                slot: slot_idx,
                dmabuf: Some(dmabuf.clone()),
                cpu: None,
                width: cw,
                height: ch,
                damage,
                stamp_ns: crate::clock::now_ns(),
            },
            SlotBuffer::Cpu {
                map,
                stride,
                format,
                ..
            } => HostFrame {
                generation,
                slot: slot_idx,
                dmabuf: None,
                cpu: Some(HostCpuFrame {
                    map: map.clone() as Arc<dyn AsRef<[u8]> + Send + Sync>,
                    offset: 0,
                    stride: *stride as usize,
                    format: *format,
                }),
                width: cw,
                height: ch,
                damage,
                stamp_ns: crate::clock::now_ns(),
            },
        };
        match frames.send(out) {
            Ok(replaced) => free.extend(replaced.map(|f| f.slot)),
            Err(()) => {
                teardown(&session, &source);
                return ExtOutcome::Finished;
            }
        }
    }
}

/// Open an ext capture session on `output`, with or without the host painting its cursor
/// into the frames, and wait for its first buffer constraints: the point that decides
/// whether this protocol works here at all. A session's cursor option is fixed at
/// creation, so a toggle closes the session and opens another through here.
#[allow(clippy::too_many_arguments)]
fn open_ext_session(
    conn: &Connection,
    queue: &mut EventQueue<CaptureState>,
    state: &mut CaptureState,
    output: &wl_output::WlOutput,
    wake: RawFd,
    index: usize,
    from_main: &Receiver<ToHost>,
    paint_cursor: bool,
    generation: u64,
    free: &mut Vec<usize>,
    want: &mut Option<Want>,
) -> Result<(ExtImageCaptureSourceV1, ExtImageCopyCaptureSessionV1), ExtOutcome> {
    let qh = queue.handle();
    let src_mgr = state.ext_source_mgr.clone().expect("checked by caller");
    let mgr = state.ext_capture.clone().expect("checked by caller");
    let source = src_mgr.create_source(output, &qh, ());
    let options = if paint_cursor {
        ext_image_copy_capture_manager_v1::Options::PaintCursors
    } else {
        ext_image_copy_capture_manager_v1::Options::empty()
    };
    let session = mgr.create_session(&source, options, &qh, ());
    let teardown = |session: &ExtImageCopyCaptureSessionV1, source: &ExtImageCaptureSourceV1| {
        session.destroy();
        source.destroy();
    };
    // A previous session's stop or half-streamed constraints must not pass for this one's.
    state.ext_stopped = false;
    state.ext_pending_size = None;
    state.ext_pending_shm.clear();
    state.ext_pending_dma.clear();
    let before = state.ext_serial;
    loop {
        match pump_until(
            conn,
            queue,
            state,
            wake,
            Some(Duration::from_secs(5)),
            |s| s.ext_serial > before || s.ext_stopped,
        ) {
            Ok(Pump::Done) => break,
            Ok(Pump::Control) => match drain_ctl(from_main, generation, free, want) {
                Ctl::Dead => {
                    teardown(&session, &source);
                    return Err(ExtOutcome::Finished);
                }
                _ => continue,
            },
            Ok(Pump::Timeout) => {
                teardown(&session, &source);
                return Err(ExtOutcome::Unavailable(
                    "no buffer constraints within 5s".into(),
                ));
            }
            Err(e) => {
                teardown(&session, &source);
                return Err(ExtOutcome::Unavailable(e));
            }
        }
    }
    if state.ext_stopped {
        teardown(&session, &source);
        return Err(ExtOutcome::Unavailable(
            "session stopped before constraints".into(),
        ));
    }
    eprintln!(
        "[HostCapture] output {index} ext session: {:?} dma_formats={} shm_formats={} cursor={}",
        state.ext_size,
        state.ext_dma_formats.len(),
        state.ext_shm_formats.len(),
        if paint_cursor { "painted" } else { "consumer" },
    );
    Ok((source, session))
}

/// Drain the control channel from inside a capture wait: releases are applied
/// (generation-checked), and the newest Start/Idle decides the wait's fate.
fn drain_ctl(
    rx: &Receiver<ToHost>,
    generation: u64,
    free: &mut Vec<usize>,
    want: &mut Option<Want>,
) -> Ctl {
    let mut out = Ctl::None;
    loop {
        match rx.try_recv() {
            Ok(ToHost::Release {
                generation: g,
                slot,
            }) => {
                if g == generation {
                    free.push(slot);
                }
            }
            Ok(ToHost::Start {
                width,
                height,
                zero_copy,
                paint_cursor,
                fps_milli,
                ..
            }) => {
                let next = Want {
                    size: (width, height),
                    zero_copy,
                    paint_cursor,
                    fps_milli,
                    scale: None,
                };
                if *want != Some(next) {
                    *want = Some(next);
                    out = Ctl::Renegotiate;
                }
            }
            Ok(ToHost::Idle) => {
                *want = None;
                out = Ctl::Idle;
            }
            Err(TryRecvError::Empty) => return out,
            Err(TryRecvError::Disconnected) => return Ctl::Dead,
        }
    }
}

#[cfg(test)]
mod tests {
    fn uinput_pointer_events(relative: bool) -> Vec<(u16, u16)> {
        use std::io::Read;
        let (mut session, _, _, _host) = dmabuf_session();
        let (writer, mut reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        session.uinput = Some(crate::uinput::Pair {
            keyboard: crate::uinput::Device::from_test_fd(File::open("/dev/null").unwrap().into()),
            pointer: crate::uinput::Device::from_test_fd(writer.into()),
        });
        if relative {
            session.pointer_motion_rel(1.0, 2.0);
        } else {
            session.pointer_motion_abs(1.0, 2.0);
        }
        let mut raw = Vec::new();
        let _ = reader.read_to_end(&mut raw);
        crate::uinput::test_events(&raw)
            .into_iter()
            .map(|(kind, code, _)| (kind, code))
            .collect()
    }

    #[test]
    fn uinput_absolute_motion_emits_one_report_for_both_axes() {
        assert_eq!(
            uinput_pointer_events(false),
            [
                (crate::uinput::EV_ABS, crate::uinput::ABS_X),
                (crate::uinput::EV_ABS, crate::uinput::ABS_Y),
                (0, 0)
            ]
        );
    }

    #[test]
    fn uinput_relative_motion_emits_one_report_for_both_axes() {
        assert_eq!(
            uinput_pointer_events(true),
            [
                (crate::uinput::EV_REL, crate::uinput::REL_X),
                (crate::uinput::EV_REL, crate::uinput::REL_Y),
                (0, 0)
            ]
        );
    }

    #[test]
    fn fractional_wheel_reversals_and_extreme_values_keep_a_finite_carry() {
        let mut carry = 0.0;
        assert_eq!(wheel_notches(&mut carry, 6.0), 0);
        assert_eq!(wheel_notches(&mut carry, -4.0), 0);
        assert_eq!(wheel_notches(&mut carry, f64::NAN), 0);
        assert_eq!(wheel_notches(&mut carry, f64::INFINITY), 0);
        assert_eq!(wheel_notches(&mut carry, 8.0), 1);
        assert_eq!(wheel_notches(&mut carry, -f64::MAX), -i32::MAX);
        assert_eq!(carry, 0.0);
        for _ in 0..9 {
            assert_eq!(wheel_notches(&mut carry, 1.0), 0);
        }
        assert_eq!(wheel_notches(&mut carry, 1.0), 1);
    }

    #[test]
    fn fractional_uinput_wheel_turns_accumulate_on_each_axis() {
        use std::io::Read;
        let (mut session, _, _, _host) = dmabuf_session();
        let (writer, mut reader) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        session.uinput = Some(crate::uinput::Pair {
            keyboard: crate::uinput::Device::from_test_fd(File::open("/dev/null").unwrap().into()),
            pointer: crate::uinput::Device::from_test_fd(writer.into()),
        });
        for _ in 0..2 {
            session.pointer_axis(2.5, 0.0);
        }
        for _ in 0..2 {
            session.pointer_axis(0.0, 2.5);
        }
        for _ in 0..2 {
            session.pointer_axis(2.5, 0.0);
        }
        for _ in 0..2 {
            session.pointer_axis(0.0, 2.5);
        }
        let mut raw = Vec::new();
        let _ = reader.read_to_end(&mut raw);
        let events: Vec<_> = crate::uinput::test_events(&raw)
            .into_iter()
            .filter(|e| e.0 == crate::uinput::EV_REL)
            .collect();
        assert_eq!(
            events,
            [
                (crate::uinput::EV_REL, crate::uinput::REL_HWHEEL, 1),
                (crate::uinput::EV_REL, crate::uinput::REL_WHEEL, -1)
            ]
        );
    }

    /// A portal stream for radeonsi's frames offers the host every modifier but AMD's DCC
    /// ones, leaving a format whose every modifier is DCC with none; one for NVENC's or iHD's
    /// frames offers what the display imports.
    #[test]
    fn a_portal_offer_leaves_out_the_layouts_the_encoder_misreads() {
        use super::{DmabufReader, offered};
        let gfx9 = 0x0200_0000_0000_1901;
        let gfx9_dcc = 0x0200_0000_0001_7901;
        let gfx12_dcc = 0x0200_0000_0008_2405;
        let formats = vec![
            (0x3432_5258, vec![gfx9_dcc, gfx9, 0, gfx12_dcc]),
            (0x3432_5241, vec![gfx9_dcc]),
        ];
        assert_eq!(
            offered(&formats, DmabufReader::Radeonsi),
            vec![(0x3432_5258, vec![gfx9, 0]), (0x3432_5241, vec![])]
        );
        assert_eq!(offered(&formats, DmabufReader::Any), formats);
        assert_eq!(offered(&formats, DmabufReader::IntelIhd), formats);
    }

    /// A host's own virtual monitor is sized by its owner: a stream of it is read at exactly
    /// the output's current mode, never at the display's wish, which would resize the host's
    /// monitor. A grown display's stream follows the display; any other stream offers the
    /// display's wish within what the producer allows.
    #[test]
    fn a_host_virtual_monitor_is_read_at_its_current_mode() {
        use super::consume_size;
        assert_eq!(
            consume_size(false, true, (2560, 1304), Some((2556, 1302))),
            ((2556, 1302), true)
        );
        assert_eq!(
            consume_size(true, true, (2544, 1318), Some((1, 1))),
            ((2544, 1318), true)
        );
        assert_eq!(
            consume_size(false, false, (2560, 1304), Some((2556, 1302))),
            ((2560, 1304), false)
        );
        assert_eq!(
            consume_size(false, true, (2560, 1304), None),
            ((2560, 1304), false)
        );
    }

    /// An unlocated stream still fills an output after another stream matched out of order.
    #[test]
    fn unlocated_stream_fills_a_rank_after_an_out_of_order_match() {
        let streams = [
            PortalStream {
                node_id: 10,
                position: None,
                size: None,
                source_type: None,
            },
            PortalStream {
                node_id: 11,
                position: Some((0, 0)),
                size: None,
                source_type: None,
            },
        ];
        let geoms = [
            OutputGeom {
                pos: (0, 0),
                ..OutputGeom::default()
            },
            OutputGeom {
                pos: (1920, 0),
                ..OutputGeom::default()
            },
        ];
        let assignment = assign_streams(&streams, &geoms);
        assert_eq!(assignment.per_rank, [Some(1), Some(0)]);
        assert_eq!(assignment.owner_rank(0), Some(1));
        assert_eq!(assignment.owner_rank(1), Some(0));
    }

    /// A lone portal stream filling an unmatched rank still aims by the output it came from,
    /// not the rank it was bound to.
    #[test]
    fn a_lone_stream_keeps_its_own_output_for_pointer_motion() {
        let streams = [PortalStream {
            node_id: 7,
            position: Some((1062, 1080)),
            size: Some((1410, 940)),
            source_type: None,
        }];
        let geoms = [
            OutputGeom {
                pos: (0, 0),
                logical: (3840, 1080),
                mode: (3840, 1080),
            },
            OutputGeom {
                pos: (1062, 1080),
                logical: (1410, 940),
                mode: (2256, 1504),
            },
        ];
        let assignment = assign_streams(&streams, &geoms);
        assert_eq!(
            assignment.per_rank,
            [Some(0), Some(0)],
            "the lone stream fills both ranks"
        );
        assert_eq!(
            assignment.owner_rank(0),
            Some(1),
            "but belongs to the second output"
        );
    }

    /// An arranged host moves its outputs after the portal announced their streams: the
    /// pointer aims by where the output is now, the announced position only as a fallback.
    #[test]
    fn the_pointer_aims_by_the_output_position_the_host_reports_now() {
        let order = [1, 0];
        let positions = [(0, 0), (0, 1318)];
        assert_eq!(
            super::region_origin(&order, &positions, 0, Some((0, 0))),
            Some((0, 1318))
        );
        assert_eq!(
            super::region_origin(&order, &positions, 2, Some((5, 5))),
            Some((5, 5))
        );
        assert_eq!(super::region_origin(&order, &[], 0, None), None);
    }

    /// A finger's travel turns into whole notches with the fraction carried, both ways.
    #[test]
    fn a_finger_scroll_turns_into_whole_notches_with_the_rest_carried() {
        let mut carry = 0.0;
        assert_eq!(super::scroll_notches(&mut carry, 60.0), 0);
        assert_eq!(super::scroll_notches(&mut carry, 60.0), 1);
        assert!((carry - 20.0).abs() < 1e-9);
        assert_eq!(super::scroll_notches(&mut carry, -260.0), -2);
        assert!((carry + 40.0).abs() < 1e-9);
    }

    use super::*;
    use smithay::backend::allocator::dmabuf::DmabufFlags;
    use smithay::backend::allocator::{Fourcc, Modifier};

    /// A session of one captured output, 4x4, whose consumer asked for dmabufs, as its capture
    /// thread sees it: what the thread is told, and the queue of the frames it sends.
    fn dmabuf_session() -> (HostSession, Receiver<ToHost>, FrameSink, UnixStream) {
        let (ours, host) = UnixStream::pair().unwrap();
        let (to_thread, told) = std::sync::mpsc::channel();
        let waiting = Arc::new(Waiting::default());
        let sink = FrameSink {
            waiting: Arc::downgrade(&waiting),
            wake: smithay::reexports::calloop::channel::channel().0,
            index: 0,
            cursor: Arc::default(),
            stream_size: Arc::default(),
            monitor_scale: Arc::default(),
        };
        let output = OutputHandle {
            to_thread,
            wake: wake_pipe().unwrap().1,
            waiting,
            retained: Mutex::default(),
            name: None,
            cursor: Arc::default(),
            stream_size: Arc::default(),
            monitor_scale: Arc::default(),
            portal_capture: false,
        };
        let slot = LayoutSlot {
            want: (4, 4),
            active: true,
            zero_copy: Some(DmabufReader::Any),
            ..LayoutSlot::default()
        };
        let session = HostSession {
            conn: Connection::from_socket(ours).unwrap(),
            vk: None,
            keyboard: Mutex::default(),
            vptr: None,
            uinput: None,
            pen: None,
            portal: None,
            grown: None,
            scales_monitor: false,
            socket: String::new(),
            clipboard: None,
            geoms: Vec::new(),
            ctrl_tx: std::sync::mpsc::channel().0,
            ctrl_wake: wake_pipe().unwrap().1,
            outputs: vec![output],
            layout: Mutex::new([(0, slot)].into()),
            order: vec![0],
            sizes: Arc::default(),
            positions: Arc::default(),
            layouts: Arc::default(),
            alive: Arc::new(AtomicBool::new(true)),
            scroll_carry: Mutex::default(),
            wheel_carry: Mutex::default(),
            pointer_at: Mutex::default(),
        };
        (session, told, sink, host)
    }

    /// A 4x4 frame in `slot`: a software one, or a dmabuf, for which `/dev/null` stands in.
    fn host_frame(slot: usize, software: bool) -> HostFrame {
        let dmabuf = || {
            let mut builder = Dmabuf::builder(
                (4, 4),
                Fourcc::Xrgb8888,
                Modifier::Linear,
                DmabufFlags::empty(),
            );
            builder.add_plane(OwnedFd::from(File::open("/dev/null").unwrap()), 0, 16);
            builder.build().unwrap()
        };
        HostFrame {
            generation: 1,
            slot,
            dmabuf: (!software).then(dmabuf),
            cpu: software.then(|| HostCpuFrame {
                map: Arc::new([0u8; 64]),
                offset: 0,
                stride: 16,
                format: wl_shm::Format::Xrgb8888 as u32,
            }),
            width: 4,
            height: 4,
            damage: Vec::new(),
            stamp_ns: 0,
        }
    }

    /// A consumer busy while frames arrive holds the newest alone, with the damage of all: each
    /// one before it goes back as the next comes, so that the host always has a buffer left.
    #[test]
    fn frames_a_busy_consumer_has_not_taken_go_back_but_the_newest() {
        let (session, _told, sink, _host) = dmabuf_session();
        let rect = |x| Rectangle::<i32, Physical>::new((x, 0).into(), (1, 1).into());
        let frame = |slot, x| HostFrame {
            damage: vec![rect(x)],
            ..host_frame(slot, true)
        };
        assert!(!session.has_queued_frame(0));
        let back: Vec<_> = [(0, 0), (1, 1), (0, 2), (1, 3)]
            .into_iter()
            .map(|(slot, x)| sink.send(frame(slot, x)).unwrap().map(|f| f.slot))
            .collect();
        assert_eq!(back, [None, Some(0), Some(1), Some(0)]);
        assert!(session.has_queued_frame(0));
        let taken = session.try_take_frame(0).unwrap();
        assert_eq!(taken.slot, 1);
        assert!((0..4).all(|x| taken.damage.contains(&rect(x))));
        assert!(!session.has_queued_frame(0) && session.try_take_frame(0).is_none());
        // A long pile of them is the whole frame, not a rectangle each.
        for _ in 0..100 {
            sink.send(frame(0, 0)).unwrap();
        }
        assert!(session.try_take_frame(0).unwrap().damage.len() <= 64);
        drop(session);
        assert!(sink.send(frame(0, 0)).is_err());
    }

    /// A host may deliver software frames to a consumer that asked for dmabufs. The consumer
    /// then takes shm, and the frame that said so stays: it is the screen as it stands, and the
    /// host owes no other until something on it changes. What the shm path cannot read, and a
    /// software frame a newer one replaced, go back to the pool.
    #[test]
    fn a_consumer_turned_to_shm_keeps_the_newest_software_frame() {
        let (session, told, sink, _host) = dmabuf_session();
        session.retain_frame(0, host_frame(0, true));
        for (slot, software) in [(1, true), (2, false)] {
            sink.send(host_frame(slot, software)).unwrap();
        }
        session.set_buffer_type(0, None);
        assert_eq!(
            session.with_retained(0, |f| f.map(|f| (f.slot, f.cpu.is_some()))),
            Some((1, true))
        );
        let told: Vec<ToHost> = told.try_iter().collect();
        let returned: Vec<usize> = told
            .iter()
            .filter_map(|m| match m {
                ToHost::Release { slot, .. } => Some(*slot),
                _ => None,
            })
            .collect();
        assert_eq!(returned, [0, 2]);
        assert!(matches!(
            told.last(),
            Some(ToHost::Start {
                zero_copy: None,
                ..
            })
        ));

        // An idle display has no consumer for any.
        session.idle_output(0);
        assert!(session.with_retained(0, |f| f.is_none()));
    }

    /// A capture that starts over for an encoder of the other kind gives back the frames it
    /// cannot read, ahead of asking for its own: a software frame left from the last one would
    /// have a zero-copy encoder given up as on a host without dmabufs. A frame it can read stays.
    #[test]
    fn a_start_for_another_encoder_gives_back_the_frames_it_cannot_read() {
        let (session, told, _sink, _host) = dmabuf_session();
        let start = |zero_copy| session.start_capture(0, (4, 4), zero_copy, false, 60.0, None);
        let retained = || session.with_retained(0, |f| f.map(|f| f.slot));
        for (slot, software, zero_copy, kept) in [
            (0, true, Some(DmabufReader::Any), None),
            (1, false, None, None),
            (0, true, None, Some(0)),
            (1, false, Some(DmabufReader::Any), Some(1)),
        ] {
            session.retain_frame(0, host_frame(slot, software));
            start(zero_copy);
            assert_eq!(retained(), kept, "software {software}, {zero_copy:?}");
            let told: Vec<ToHost> = told.try_iter().collect();
            let given_back =
                |m: &ToHost| matches!(m, ToHost::Release { slot: s, .. } if *s == slot);
            assert_eq!(told.first().is_some_and(given_back), kept.is_none());
            assert!(matches!(told.last(), Some(ToHost::Start { .. })));
        }
    }

    fn us_host_keyboard() -> HostKeyboardState {
        let text = crate::wayland::keymap::compile_rmlvo("", "", "us", "", "").unwrap();
        let mut keyboard = HostKeyboardState::default();
        assert!(keyboard.set_keymap(&text).is_some());
        keyboard
    }

    /// Every shm layout a compositor may announce, converted to BGRA.
    #[test]
    fn shm_rows_reach_bgra_from_each_announced_layout() {
        let cases = [
            (
                wl_shm::Format::Xrgb8888 as u32,
                vec![1u8, 2, 3, 4],
                vec![1u8, 2, 3, 4],
            ),
            (
                wl_shm::Format::Xbgr8888 as u32,
                vec![1u8, 2, 3, 9],
                vec![3u8, 2, 1, 9],
            ),
            (
                wl_shm::Format::Bgr888 as u32,
                vec![1u8, 2, 3],
                vec![3u8, 2, 1, 0xff],
            ),
            (
                wl_shm::Format::Rgb888 as u32,
                vec![1u8, 2, 3],
                vec![1u8, 2, 3, 0xff],
            ),
        ];
        for (format, src, want) in cases {
            let (bpp, swap) = shm_src_layout(format);
            let mut dst = vec![0u8; 4];
            convert_shm_row(&src, &mut dst, bpp, swap);
            assert_eq!(dst, want, "format {format}");
        }
    }

    /// A row wider than one pixel converts every pixel, not just the first.
    #[test]
    fn shm_rows_convert_every_pixel_of_the_row() {
        let src: Vec<u8> = (0..12u8).collect();
        let mut dst = vec![0u8; 16];
        convert_shm_row(&src, &mut dst, 3, true);
        assert_eq!(
            dst,
            vec![2, 1, 0, 0xff, 5, 4, 3, 0xff, 8, 7, 6, 0xff, 11, 10, 9, 0xff]
        );
        let src: Vec<u8> = (0..8u8).collect();
        let mut dst = vec![0u8; 8];
        convert_shm_row(&src, &mut dst, 4, true);
        assert_eq!(dst, vec![2, 1, 0, 3, 6, 5, 4, 7]);
    }

    /// A grown display's session asks for the cursor metadata whatever the page wants, so a
    /// cursor toggle reopens neither it nor, with it, its virtual monitor: the page's wish for
    /// a painted cursor is met by painting the metadata's cursor into the frames.
    #[test]
    fn a_cursor_toggle_keeps_a_grown_session_and_its_monitor() {
        use super::{consumer_paints_cursor, reopens_for_cursor, session_cursor_request};
        use crate::wayland::portal::{
            CURSOR_EMBEDDED, CURSOR_HIDDEN, CURSOR_METADATA, resolve_cursor_mode,
        };
        let all = CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA;
        for opened_painted in [false, true] {
            let live = resolve_cursor_mode(session_cursor_request(true, true, opened_painted), all);
            assert_eq!(live, CURSOR_METADATA);
            for paint in [false, true] {
                assert!(!reopens_for_cursor(true, true, paint, live, all));
                assert_eq!(consumer_paints_cursor(paint, live), paint);
            }
        }
    }

    /// Without metadata on the portal, a grown display's session streams the cursor the portal
    /// paints and keeps it whatever the page wants: nothing is reopened and nothing painted
    /// over it.
    #[test]
    fn without_metadata_a_grown_session_keeps_the_portals_cursor() {
        use super::{consumer_paints_cursor, reopens_for_cursor, session_cursor_request};
        use crate::wayland::portal::{
            CURSOR_EMBEDDED, CURSOR_HIDDEN, CURSOR_METADATA, resolve_cursor_mode,
        };
        for (available, mode) in [
            (CURSOR_HIDDEN | CURSOR_EMBEDDED, CURSOR_EMBEDDED),
            (CURSOR_HIDDEN, CURSOR_HIDDEN),
        ] {
            let live = resolve_cursor_mode(session_cursor_request(true, true, false), available);
            assert_eq!(live, mode);
            assert_ne!(live, CURSOR_METADATA);
            for paint in [false, true] {
                assert!(!reopens_for_cursor(true, true, paint, live, available));
                assert!(!consumer_paints_cursor(paint, live));
            }
        }
    }

    /// The host's monitors outlive their session, so theirs is reopened for the cursor mode
    /// the page wants, but only where the portal offers both: without metadata the mode it
    /// asks for comes out embedded either way, and a session that captures nothing has no
    /// cursor mode to change.
    #[test]
    fn a_monitor_session_reopens_only_for_a_cursor_mode_it_can_get() {
        use super::{consumer_paints_cursor, reopens_for_cursor, session_cursor_request};
        use crate::wayland::portal::{
            CURSOR_EMBEDDED, CURSOR_HIDDEN, CURSOR_METADATA, resolve_cursor_mode,
        };
        let all = CURSOR_HIDDEN | CURSOR_EMBEDDED | CURSOR_METADATA;
        let drawn_by_page = resolve_cursor_mode(session_cursor_request(true, false, false), all);
        assert_eq!(drawn_by_page, CURSOR_METADATA);
        assert!(!reopens_for_cursor(true, false, false, drawn_by_page, all));
        assert!(reopens_for_cursor(true, false, true, drawn_by_page, all));
        let painted = resolve_cursor_mode(session_cursor_request(true, false, true), all);
        assert_eq!(painted, CURSOR_EMBEDDED);
        assert!(reopens_for_cursor(true, false, false, painted, all));
        assert!(!consumer_paints_cursor(true, painted));

        let no_metadata = CURSOR_HIDDEN | CURSOR_EMBEDDED;
        let live = resolve_cursor_mode(session_cursor_request(true, false, false), no_metadata);
        assert_eq!(live, CURSOR_EMBEDDED);
        for paint in [false, true] {
            assert!(!reopens_for_cursor(true, false, paint, live, no_metadata));
        }

        // A portal with metadata and no embedded cursor: the painted cursor is drawn from
        // the metadata rather than lost to a hidden one.
        let no_embedded = CURSOR_HIDDEN | CURSOR_METADATA;
        let live = resolve_cursor_mode(session_cursor_request(true, false, true), no_embedded);
        assert_eq!(live, CURSOR_METADATA);
        assert!(!reopens_for_cursor(true, false, false, live, no_embedded));
        assert!(consumer_paints_cursor(true, live));

        let input_only =
            resolve_cursor_mode(session_cursor_request(false, false, false), CURSOR_EMBEDDED);
        for paint in [false, true] {
            assert!(!reopens_for_cursor(
                false,
                false,
                paint,
                input_only,
                CURSOR_EMBEDDED
            ));
        }
    }

    fn cursor_sink() -> (
        super::FrameSink,
        smithay::reexports::calloop::channel::Channel<usize>,
    ) {
        let (wake, woken) = smithay::reexports::calloop::channel::channel();
        (
            super::FrameSink {
                waiting: Default::default(),
                wake,
                index: 3,
                cursor: Default::default(),
                stream_size: Default::default(),
                monitor_scale: Default::default(),
            },
            woken,
        )
    }

    fn sprite(hash: u64) -> std::sync::Arc<super::CursorSprite> {
        std::sync::Arc::new(super::CursorSprite {
            width: 4,
            height: 4,
            hot: (1, 1),
            rgba: vec![0xff; 64],
            hash,
        })
    }

    /// While the page draws the cursor, a meta's move wakes no render; once the consumer paints
    /// it, every move does, until a render draws it.
    #[test]
    fn a_painted_cursor_wakes_the_render_only_while_painted() {
        let (sink, _woken) = cursor_sink();
        sink.update_cursor(|c| {
            c.at = Some((10, 10));
            c.sprite = Some(sprite(1));
        });
        assert!(!sink.cursor.lock().unwrap().pending());
        sink.update_cursor(|c| c.draw = true);
        assert!(sink.cursor.lock().unwrap().pending());
        let frame = sink.cursor.lock().unwrap().frame((100, 100));
        sink.cursor.lock().unwrap().drew(&frame);
        assert!(!sink.cursor.lock().unwrap().pending());
        sink.update_cursor(|c| c.at = Some((10, 10)));
        assert!(
            !sink.cursor.lock().unwrap().pending(),
            "the same place is no news"
        );
        sink.update_cursor(|c| c.at = Some((20, 10)));
        assert!(sink.cursor.lock().unwrap().pending());
    }

    /// A painted cursor's frame damages where it was and where it is, clipped to the frame, by
    /// the hotspot; one that did not change damages nothing; one that goes (off the stream, or
    /// the page drawing it again) damages where it was.
    #[test]
    fn a_painted_cursor_damages_its_old_and_new_place() {
        use smithay::utils::Rectangle;
        let mut cursor = super::HostCursor {
            draw: true,
            at: Some((10, 10)),
            sprite: Some(sprite(1)),
            ..Default::default()
        };
        let first = cursor.frame((100, 100));
        assert_eq!(
            first.damage,
            vec![Rectangle::new((9, 9).into(), (4, 4).into())]
        );
        assert_eq!(
            first.sprite().map(|(s, at)| ((s.width, s.height), at)),
            Some(((4, 4), (9, 9)))
        );
        cursor.drew(&first);
        assert!(cursor.frame((100, 100)).damage.is_empty());

        cursor.at = Some((99, 50));
        let moved = cursor.frame((100, 100));
        assert_eq!(
            moved.damage,
            vec![
                Rectangle::new((9, 9).into(), (4, 4).into()),
                Rectangle::new((98, 49).into(), (2, 4).into()),
            ]
        );
        cursor.drew(&moved);

        cursor.sprite = Some(sprite(2));
        assert_eq!(
            cursor.frame((100, 100)).damage,
            vec![
                Rectangle::new((98, 49).into(), (2, 4).into()),
                Rectangle::new((98, 49).into(), (2, 4).into()),
            ],
            "a new sprite in the same place"
        );
        cursor.drew(&cursor.frame((100, 100)));

        cursor.at = None;
        let gone = cursor.frame((100, 100));
        assert!(gone.sprite().is_none());
        assert_eq!(
            gone.damage,
            vec![Rectangle::new((98, 49).into(), (2, 4).into())]
        );
        cursor.drew(&gone);

        cursor.at = Some((50, 50));
        cursor.draw = false;
        let unpainted = cursor.frame((100, 100));
        assert!(unpainted.sprite().is_none() && unpainted.damage.is_empty());
    }

    /// The sprite blends over a BGRA frame at its top-left corner, clipped to the frame: an
    /// opaque pixel replaces the frame's, a clear one leaves it.
    #[test]
    fn a_painted_cursor_blends_into_the_frame_clipped() {
        let sprite = std::sync::Arc::new(super::CursorSprite {
            width: 2,
            height: 2,
            hot: (0, 0),
            // RGBA: opaque red, clear, clear, opaque blue.
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255],
            hash: 1,
        });
        let cursor = super::HostCursor {
            draw: true,
            at: Some((2, -1)),
            sprite: Some(sprite),
            ..Default::default()
        };
        let mut frame = vec![7u8; 3 * 2 * 4];
        cursor.frame((3, 2)).blend_bgra(&mut frame, 3 * 4, (3, 2));
        let px = |x: usize, y: usize| frame[(y * 3 + x) * 4..(y * 3 + x) * 4 + 4].to_vec();
        // Row -1 is clipped; the sprite's second row lands on frame row 0, its blue pixel
        // past the right edge.
        assert_eq!(px(2, 0), vec![7, 7, 7, 7]);
        assert_eq!(px(1, 0), vec![7, 7, 7, 7]);
        assert_eq!(px(2, 1), vec![7, 7, 7, 7]);

        let cursor = super::HostCursor {
            at: Some((1, 0)),
            ..cursor
        };
        let mut frame = vec![7u8; 3 * 2 * 4];
        cursor.frame((3, 2)).blend_bgra(&mut frame, 3 * 4, (3, 2));
        let px = |x: usize, y: usize| frame[(y * 3 + x) * 4..(y * 3 + x) * 4 + 4].to_vec();
        assert_eq!(
            px(1, 0),
            vec![0, 0, 255, 7],
            "opaque red over the frame, alpha kept"
        );
        assert_eq!(px(2, 0), vec![7, 7, 7, 7], "a clear pixel leaves the frame");
        assert_eq!(px(2, 1), vec![255, 0, 0, 7], "opaque blue");
        assert_eq!(px(0, 0), vec![7, 7, 7, 7]);
    }

    #[test]
    fn capacity_adds_one_with_virtual_and_arranger() {
        assert_eq!(host_capacity(1, true, true, true), 2);
    }

    #[test]
    fn capacity_unchanged_without_arranger() {
        assert_eq!(host_capacity(1, true, false, true), 1);
    }

    #[test]
    fn capacity_unchanged_without_virtual() {
        assert_eq!(host_capacity(1, false, true, true), 1);
    }

    /// A scaled host is not grown: the arranger places a new virtual monitor at scale 1 and
    /// the pointer reaches a grown display through union-layout points, both wrong there.
    #[test]
    fn capacity_unchanged_on_a_scaled_host() {
        assert_eq!(host_capacity(1, true, true, false), 1);
    }

    /// A monitor the host removed (a closed grown display) gives up its name, so the next
    /// grown monitor takes its rank and a close counts as a change of named outputs.
    #[test]
    fn a_removed_output_gives_up_its_rank() {
        let mut outputs = vec![
            ((), Some("Meta-0".to_string())),
            ((), Some("Meta-1".to_string())),
        ];
        let globals = [10, 11];
        forget_output(&globals, &mut outputs, 11);
        let names: Vec<Option<String>> = outputs.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(
            rank_names(&[0], &names, 2),
            vec![Some("Meta-0".to_string()), None]
        );
        outputs.push(((), Some("Meta-2".to_string())));
        let names: Vec<Option<String>> = outputs.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(
            rank_names(&[0], &names, 2),
            vec![Some("Meta-0".to_string()), Some("Meta-2".to_string())]
        );
        forget_output(&globals, &mut outputs, 99);
        assert_eq!(outputs[0].1.as_deref(), Some("Meta-0"));
    }

    #[test]
    fn rank_names_take_late_outputs_after_the_ordered_ones() {
        let outputs = [Some("Meta-0".to_string()), None, Some("Meta-1".to_string())];
        assert_eq!(
            rank_names(&[0], &outputs, 2),
            [Some("Meta-0".to_string()), Some("Meta-1".to_string())]
        );
        assert_eq!(
            rank_names(&[0], &outputs[..1], 2),
            [Some("Meta-0".to_string()), None]
        );
    }

    #[test]
    fn host_keyboard_serializes_control_modifier() {
        let mut keyboard = us_host_keyboard();
        let control_down = keyboard.update_key(37, true).unwrap();
        assert_ne!(control_down.depressed, 0);
        let control_up = keyboard.update_key(37, false).unwrap();
        assert_eq!(control_up.depressed, 0);
    }

    #[test]
    fn host_keyboard_ignores_repeated_key_down() {
        let mut keyboard = us_host_keyboard();
        keyboard.update_key(37, true).unwrap();
        assert!(keyboard.update_key(37, true).is_none());
        let control_up = keyboard.update_key(37, false).unwrap();
        assert_eq!(control_up.depressed, 0);
    }

    #[test]
    fn host_keyboard_keeps_lock_across_keymap_changes() {
        let text = crate::wayland::keymap::compile_rmlvo("", "", "us", "", "").unwrap();
        let mut keyboard = us_host_keyboard();
        keyboard.update_key(66, true).unwrap();
        let locked = keyboard.update_key(66, false).unwrap();
        assert_ne!(locked.locked, 0);
        // A keymap swap must not drop the lock; the modifiers() that follows would
        // otherwise clear CapsLock on the host.
        let after_keymap = keyboard.set_keymap(&text).unwrap();
        assert_ne!(after_keymap.locked, 0);
    }

    #[test]
    fn host_keyboard_preserves_pressed_modifiers_across_keymap_changes() {
        let text = crate::wayland::keymap::compile_rmlvo("", "", "us", "", "").unwrap();
        let mut keyboard = us_host_keyboard();
        keyboard.update_key(37, true).unwrap();
        let after_keymap = keyboard.set_keymap(&text).unwrap();
        assert_ne!(after_keymap.depressed, 0);
        let control_up = keyboard.update_key(37, false).unwrap();
        assert_eq!(control_up.depressed, 0);
    }

    #[test]
    fn host_keyboard_keeps_control_active_until_both_keys_are_released() {
        let mut keyboard = us_host_keyboard();
        keyboard.update_key(37, true).unwrap();
        keyboard.update_key(105, true).unwrap();
        let after_left_release = keyboard.update_key(37, false).unwrap();
        assert_ne!(after_left_release.depressed, 0);
        let after_right_release = keyboard.update_key(105, false).unwrap();
        assert_eq!(after_right_release.depressed, 0);
    }

    #[test]
    fn host_keyboard_ignores_repeated_lock_key_down() {
        let mut keyboard = us_host_keyboard();
        keyboard.update_key(66, true).unwrap();
        assert!(keyboard.update_key(66, true).is_none());
        let caps_lock = keyboard.update_key(66, false).unwrap();
        assert_eq!(caps_lock.depressed, 0);
        assert_ne!(caps_lock.locked, 0);
    }

    /// The shm-format table maps each announced format to the right BGRA conversion. The
    /// wl_shm definitions are little-endian, so `Bgr888` (`[23:0] B:G:R`) is red-first in memory and
    /// must swap R/B, while `Rgb888` (`[23:0] R:G:B`) is already blue-first and copies straight.
    #[test]
    fn shm_layout_matches_wl_shm_definitions() {
        assert_eq!(shm_src_layout(wl_shm::Format::Bgr888 as u32), (3, true));
        assert_eq!(shm_src_layout(wl_shm::Format::Rgb888 as u32), (3, false));
        assert_eq!(shm_src_layout(wl_shm::Format::Xbgr8888 as u32), (4, true));
        assert_eq!(shm_src_layout(wl_shm::Format::Abgr8888 as u32), (4, true));
        assert_eq!(shm_src_layout(wl_shm::Format::Xrgb8888 as u32), (4, false));
        assert_eq!(shm_src_layout(wl_shm::Format::Argb8888 as u32), (4, false));
    }

    /// A known pixel round-trips to BGRA. The logical color is R=0x11, G=0x22, B=0x33; in a
    /// `Bgr888` buffer its little-endian bytes are R,G,B (0x11,0x22,0x33) and the destination must be
    /// B,G,R,A (0x33,0x22,0x11,0xff). Without the R/B swap this path produced 0x11,0x22,0x33 —
    /// red and blue transposed.
    #[test]
    fn bgr888_known_pixel_swaps_red_and_blue() {
        let (bpp, swap) = shm_src_layout(wl_shm::Format::Bgr888 as u32);
        let src = [0x11u8, 0x22, 0x33];
        let mut dst = [0u8; 4];
        convert_shm_row(&src, &mut dst, bpp, swap);
        assert_eq!(dst, [0x33, 0x22, 0x11, 0xff]);
    }

    /// The same logical color in an `Rgb888` buffer is already B,G,R in memory
    /// (0x33,0x22,0x11), so it copies straight to B,G,R,A with an opaque alpha and no swap.
    #[test]
    fn rgb888_known_pixel_copies_straight() {
        let (bpp, swap) = shm_src_layout(wl_shm::Format::Rgb888 as u32);
        let src = [0x33u8, 0x22, 0x11];
        let mut dst = [0u8; 4];
        convert_shm_row(&src, &mut dst, bpp, swap);
        assert_eq!(dst, [0x33, 0x22, 0x11, 0xff]);
    }

    /// The 32-bit `Xbgr8888` source (R,G,B,x in memory) swaps R/B and preserves the fourth
    /// byte, and `Xrgb8888` (B,G,R,x) copies straight.
    fn convert(format: wl_shm::Format, src: &[u8]) -> [u8; 4] {
        let (bpp, swap) = shm_src_layout(format as u32);
        let mut dst = [0u8; 4];
        convert_shm_row(src, &mut dst, bpp, swap);
        dst
    }

    #[test]
    fn four_byte_formats_convert_to_bgra() {
        assert_eq!(
            convert(wl_shm::Format::Xbgr8888, &[0x11, 0x22, 0x33, 0x44]),
            [0x33, 0x22, 0x11, 0x44]
        );
        assert_eq!(
            convert(wl_shm::Format::Xrgb8888, &[0x33, 0x22, 0x11, 0x44]),
            [0x33, 0x22, 0x11, 0x44]
        );
    }

    /// The layout ledger the calloop polls: a request is unanswered until the control
    /// thread decides an epoch at or past it, the newest verdict stands for every
    /// older request (the layout map is cumulative), and a stale verdict arriving
    /// after a newer one cannot overwrite it.
    #[test]
    fn layout_ledger_answers_by_epoch() {
        let mut ledger = LayoutLedger::default();
        let first = ledger.issue();
        let second = ledger.issue();
        assert_eq!((first, second), (1, 2));
        assert_eq!(ledger.outcome(first), None);
        assert_eq!(ledger.outcome(second), None);

        ledger.decide(first, true);
        assert_eq!(ledger.outcome(first), Some(true));
        assert_eq!(ledger.outcome(second), None);

        // The control thread coalesces queued requests and answers only the newest;
        // that verdict covers the older epoch too.
        let third = ledger.issue();
        ledger.decide(third, false);
        assert_eq!(ledger.outcome(second), Some(false));
        assert_eq!(ledger.outcome(third), Some(false));

        // A late verdict for an older epoch does not roll the ledger back.
        ledger.decide(second, true);
        assert_eq!(ledger.outcome(third), Some(false));
        let fourth = ledger.issue();
        assert_eq!(ledger.outcome(fourth), None);
    }

    /// A point on the display on a host's only output is its fraction of that display, which the
    /// injector places in the EIS region at the output's current mode; on a host of two
    /// outputs, on a display past the first, or on a display with no size yet, there is none.
    #[test]
    fn a_point_on_the_only_output_is_its_fraction_of_the_display() {
        let slot = LayoutSlot {
            want: (1280, 720),
            pos: (100, 50),
            active: true,
            zero_copy: None,
            paint_cursor: false,
            fps_milli: 60_000,
            scale: None,
        };
        assert_eq!(
            output_fraction(&slot, 1, 0, 100.0 + 960.0, 50.0 + 540.0),
            Some((0.75, 0.75))
        );
        assert_eq!(output_fraction(&slot, 2, 0, 500.0, 300.0), None);
        assert_eq!(output_fraction(&slot, 1, 1, 500.0, 300.0), None);
        let empty = LayoutSlot {
            want: (0, 0),
            ..slot
        };
        assert_eq!(output_fraction(&empty, 1, 0, 500.0, 300.0), None);
    }

    /// A point on a display captured at an output's mode, scale 2, beside another: the
    /// stream's logical space (the portal's `size`) holds it at half, clamped to its edge.
    #[test]
    fn stream_point_maps_to_logical_size() {
        let slot = LayoutSlot {
            want: (4080, 2304),
            pos: (1920, 0),
            active: true,
            zero_copy: None,
            paint_cursor: false,
            fps_milli: 60_000,
            scale: None,
        };
        assert_eq!(
            stream_point(&slot, (2040, 1152), 1920.0 + 3000.0, 2000.0),
            (1500.0, 1000.0)
        );
        assert_eq!(
            stream_point(&slot, (2040, 1152), 1920.0 + 9000.0, -5.0),
            (2039.0, 0.0)
        );
    }

    /// A relative move travels as far on a monitor Mutter scaled as on one it did not: the host
    /// moves a logical pixel per unit, so the stream pixels are divided by the scale it reports.
    #[test]
    fn a_relative_move_is_divided_by_the_reported_scale() {
        assert_eq!(host_delta((5.0, -2.5), None), (5.0, -2.5));
        assert_eq!(host_delta((5.0, -2.5), Some(1.25)), (4.0, -2.0));
        assert_eq!(host_delta((6.0, 3.0), Some(2.0)), (3.0, 1.5));
    }

    /// An absolute point lands on a monitor Mutter scaled in its logical pixels when the stream
    /// announces no size of its own, as Mutter's virtual streams do not.
    #[test]
    fn a_scaled_monitor_is_addressed_in_its_logical_pixels() {
        assert_eq!(portal_size(None, (1310, 980), Some(1.25)), (1048, 784));
        assert_eq!(portal_size(None, (1310, 980), None), (1310, 980));
        assert_eq!(
            portal_size(Some((2040, 1152)), (4080, 2304), Some(2.0)),
            (2040, 1152)
        );
        let slot = LayoutSlot {
            want: (1310, 980),
            pos: (0, 0),
            active: true,
            zero_copy: None,
            paint_cursor: false,
            fps_milli: 60_000,
            scale: Some(1.25),
        };
        assert_eq!(
            stream_point(
                &slot,
                portal_size(None, slot.want, Some(1.25)),
                655.0,
                490.0
            ),
            (524.0, 392.0)
        );
    }

    /// A cursor meta comes back as the union point the pointer was injected at: placing it
    /// (`pwcapture::host_pointer_at`) inverts `stream_point` for a display at scale 2 beside
    /// another, whether the stream runs at the output's mode or at its logical size.
    #[test]
    fn a_cursor_meta_maps_back_to_the_injected_point() {
        let slot = LayoutSlot {
            want: (4080, 2304),
            pos: (1920, 0),
            active: true,
            zero_copy: None,
            paint_cursor: false,
            fps_milli: 60_000,
            scale: None,
        };
        let logical = (2040, 1152);
        let (lx, ly) = stream_point(&slot, logical, 1920.0 + 3000.0, 2000.0);
        let place = crate::wayland::pwcapture::CursorPlace {
            origin: slot.pos,
            size: slot.want,
            logical,
        };
        for stream in [(4080, 2304), (2040, 1152)] {
            let sx = lx * f64::from(stream.0) / f64::from(logical.0);
            let sy = ly * f64::from(stream.1) / f64::from(logical.1);
            let at =
                crate::wayland::pwcapture::host_pointer_at(place, stream, sx as i32, sy as i32, 0);
            assert_eq!((at.x, at.y), (1920.0 + 3000.0, 2000.0));
        }
    }

    /// A failed reopen that consumed its restore token and got none back must not retry with
    /// the same token; a fresh token saved by a partial attempt stays usable.
    #[test]
    fn a_spent_restore_token_stops_reopen_retries() {
        assert!(restore_token_lost(Some("old"), None));
        assert!(!restore_token_lost(Some("old"), Some("old")));
        assert!(!restore_token_lost(Some("old"), Some("new")));
        assert!(!restore_token_lost(None, None));
    }

    /// A running recovery keeps its original deadline across another loss; a new loss after a
    /// healthy session starts a fresh budget, and an ended budget stays ended.
    #[test]
    fn a_recovery_budget_survives_until_the_stream_recovers() {
        let now = Instant::now();
        let deadline = now + PORTAL_REOPEN_TIMEOUT;
        assert_eq!(next_recovery_deadline(Some(deadline), now), Some(deadline));
        assert_eq!(next_recovery_deadline(Some(deadline), deadline), None);
        assert_eq!(
            next_recovery_deadline(None, now),
            Some(now + PORTAL_REOPEN_TIMEOUT)
        );
    }

    /// A grown virtual monitor gives up an ended recovery by idling for the next Start; a
    /// host session makes the same expiry fatal.
    #[test]
    fn recovery_expiry_idles_a_virtual_monitor_and_fails_a_host() {
        let deadline = Instant::now() + PORTAL_REOPEN_TIMEOUT;
        let virtual_ctl = PortalCtl {
            inner: Mutex::new(PortalInner {
                wanted: true,
                reopen: true,
                reopen_deadline: Some(deadline),
                reopen_logged: true,
                ..PortalInner::default()
            }),
            changed: Condvar::new(),
            capture: true,
            devices: 0,
            virtual_src: true,
            direct: false,
            clipboard: None,
        };
        assert!(virtual_ctl.recovery_ended("stream failed".into()));
        let inner = virtual_ctl.inner.lock().unwrap();
        assert!(!inner.wanted);
        assert!(!inner.reopen);
        assert!(inner.reopen_deadline.is_none());
        assert!(!inner.reopen_logged);

        let host_ctl = PortalCtl {
            inner: Mutex::new(PortalInner {
                wanted: true,
                reopen: true,
                reopen_deadline: Some(deadline),
                ..PortalInner::default()
            }),
            changed: Condvar::new(),
            capture: true,
            devices: 0,
            virtual_src: false,
            direct: false,
            clipboard: None,
        };
        assert!(!host_ctl.recovery_ended("stream failed".into()));
        assert!(host_ctl.dead());
    }

    /// A display going idle clears a pending reopen and its retry budget, and a lost-session
    /// report with no matching live epoch changes nothing.
    #[test]
    fn an_idle_display_clears_a_pending_reopen() {
        let deadline = Instant::now() + PORTAL_REOPEN_TIMEOUT;
        let ctl = PortalCtl {
            inner: Mutex::new(PortalInner {
                wanted: true,
                reopen: true,
                reopen_deadline: Some(deadline),
                reopen_logged: true,
                ..PortalInner::default()
            }),
            changed: Condvar::new(),
            capture: true,
            devices: 0,
            virtual_src: false,
            direct: false,
            clipboard: None,
        };
        assert!(ctl.session_lost(1, "stale".into()));
        ctl.stream_recovered(1);
        {
            let inner = ctl.inner.lock().unwrap();
            assert!(inner.reopen);
            assert_eq!(inner.reopen_deadline, Some(deadline));
            assert!(inner.reopen_logged);
        }
        ctl.set_wanted(false);
        let inner = ctl.inner.lock().unwrap();
        assert!(!inner.reopen);
        assert!(inner.reopen_deadline.is_none());
        assert!(!inner.reopen_logged);
    }

    /// Computer use names characters, and its keys go to a host as they are: an `a` is the key a
    /// French keyboard has it on, at the level it is on, and not the one a US keyboard has.
    #[test]
    fn an_agents_characters_are_placed_in_the_hosts_keymap() {
        let compiled = |layouts| {
            crate::wayland::keymap::compile_rmlvo("", "pc105", layouts, "", "")
                .expect("the xkb data files are in the sandbox")
        };
        let typed = [0x61, 0x41, 0x5e, 0x0100_65e5];
        let french = [(24, 0), (24, 1), (18, 2), (0, 0)];
        assert_eq!(place_keysyms(&compiled("fr"), 0, &typed), french);
        assert_eq!(place_keysyms(&compiled("us,fr"), 1, &typed), french);
        assert_eq!(place_keysyms(&compiled("us,fr"), 0, &typed)[0], (38, 0));
    }
}
