/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The screen read where the X server keeps it: SELKIES-FRAMEBUFFER, which the Selkies images'
//! Xvfb offers for a screen held in system memory, in place of XShm's per-frame copy and
//! XDamage's round trips.
//!
//! The server keeps the screen in a memfd it hands over read-only, and hands each watch a
//! memfd of its own and an eventfd: the watch is a bitmap of the `TILE` x `TILE` tiles drawn
//! into since the client last cleared them, which the server sets as it draws, and `armed`,
//! which the client sets before it waits on the eventfd and the server clears as it signals
//! once a drawing operation ends. A frame is then the tiles drawn since the surface it lands in
//! last held the screen: the capture's pool rotates its surfaces, so each keeps the tiles it
//! is missing ([`FramebufferGrab`]), and the cursor and the watermark composited onto one count
//! among them. The server sets a tile for every drawing that reaches the screen, so the tiles
//! drawn since the last frame, with the overlays that moved or changed their image, are the
//! frame's whole change, which the pipeline takes in place of a content hash.
//!
//! A canvas may be drawn again for one mark. A lossless refresh reads a packed surface
//! that direct conversion to video planes leaves intact. For the next large repaint
//! [`FramebufferGrab::still_damage`] can narrow the damage to the colors that changed.
//! The video and the surfaces' own missing tiles always take the full report.
//!
//! The framebuffer's head counts drawing operations, odd while one runs, so a read is whole
//! where the count stood even before it and unchanged after it; one an operation ran across
//! reads again what that operation drew, and a frame that cannot get a whole read in
//! `READ_ATTEMPTS` is grabbed through XShm, which the server answers between operations. A
//! resize moves the screen to a framebuffer of its new size and retires the old one, which
//! says so in its head and signals the watch; the capture then watches again.
//!
//! A session whose encoder takes 8-bit 4:2:0 planes (`X11Pipeline::host_planes`: x264's NV12,
//! which it encodes in place, or the planes libvpx, the software HEVC session, and SVT-AV1 copy
//! in) skips the copy: each pool surface's planes (`HostPlanes`), in the session's layout and
//! matrix, are brought up to the screen by converting the rows of tiles they miss straight from
//! the framebuffer, under the same drawing count ([`FramebufferGrab::convert`]), so the pixels
//! are read once, by the conversion, where a copy read and wrote them first: a full-screen change at 2560x1600 took
//! 0.85 ms to convert in place against 1.4 ms to copy and 0.67 ms more to convert. The rows are
//! converted across the region's whole width, as the planes are row-major, so each sample is
//! the one a conversion of the whole picture gives. The tiles a surface misses are the same set
//! either way, so a capture switching between its pixels and its planes (an overlay drawn onto
//! the pixels comes or goes, the session's layout changes) starts both over from the whole
//! screen. A region the conversion does not take ([`FramebufferGrab::converts`]: an odd edge,
//! or a display beside another that ends on the framebuffer's last row, whose last row ends
//! short of a whole stride) leaves a libvpx, software HEVC, or SVT-AV1 session on the copy,
//! which reads any region; an x264 session grabs it through XShm.
//!
//! An NVENC session reads the surface by DMA, no CPU after the copy, so its copy goes to memory
//! past the caches (`FramebufferGrab::streamed`): a copy through them reads each line of the
//! surface in to overwrite it, and pushes the screen out of them. With it and the parked copy
//! threads ([`CopyCrew`]) the server took 1.26 ms of CPU a frame at 1920x1080 and its highest
//! rate, where a cached copy on rayon's took 1.73.
//!
//! The path is taken only where the server answers the request, the framebuffer is sealed
//! against shrinking (a mapping a shrink cut short would fault the read), its head agrees with
//! the reply, and its pixels match what `GetImage` returns: that the extension is there is not
//! proof the memory holds the screen.

#![deny(
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block,
    unsafe_op_in_unsafe_fn
)]

use std::io::IoSlice;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ParseError, ReplyError};
use x11rb::protocol::ErrorKind;
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParseFd;

use crate::encoders::session::HostPlanes;

const EXTENSION: &str = "SELKIES-FRAMEBUFFER";
const MAGIC: u32 = 0x4246_4b53;
const VERSION: u32 = 1;

/// Byte offsets of the framebuffer head's fields the client reads.
const HEAD_WIDTH: usize = 8;
const HEAD_HEIGHT: usize = 12;
const HEAD_STRIDE: usize = 16;
const HEAD_BPP: usize = 20;
const HEAD_RETIRED: usize = 28;
const HEAD_SEQ: usize = 32;

/// Byte offsets of the watch's `tile`, `tiles_x`, `tiles_y`, and `armed`, and of its bitmap.
const WATCH_TILE: usize = 8;
const WATCH_TILES_X: usize = 12;
const WATCH_TILES_Y: usize = 16;
const WATCH_ARMED: usize = 20;
const WATCH_BITS: usize = 24;

/// Reads a frame tries for a whole one before it is grabbed through XShm instead.
const READ_ATTEMPTS: u32 = 4;

/// Bytes of tiles past which a read copies its rows of tiles on its grab's crew
/// (`SharedFramebuffer::copy_tiles`); below it, handing them over costs more than it saves.
const PARALLEL_BYTES: usize = 1 << 20;

/// Threads a large copy runs on, the capture thread and its grab's crew
/// ([`FramebufferGrab`]): a copy is bound by memory bandwidth, which a few threads fill.
const COPY_THREADS: usize = 4;

/// How long a read waits for a drawing operation under way to end before it gives up on the
/// attempt: an operation is one request's drawing, well under a millisecond.
const DRAW_WAIT: Duration = Duration::from_millis(2);

/// A shared mapping, unmapped on drop.
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(fd: &OwnedFd, len: usize, writable: bool) -> Result<Self, String> {
        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        // SAFETY: a fresh shared mapping of an fd the server handed over, checked below; nothing
        // else in this process holds or aliases it.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            ptr: ptr.cast(),
            len,
        })
    }

    /// The address `offset` bytes into the mapping, which holds `len` bytes past it.
    fn at(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        // SAFETY: within the mapping, as asserted.
        unsafe { self.ptr.add(offset) }
    }

    /// The 32-bit word at byte `offset`, which the server writes concurrently.
    fn word(&self, offset: usize) -> &AtomicU32 {
        assert!(offset.is_multiple_of(4));
        // SAFETY: in bounds and aligned (the mapping is page-aligned), and every access to the
        // shared word goes through the atomic.
        unsafe { AtomicU32::from_ptr(self.at(offset, 4).cast()) }
    }

    /// The 64-bit word at byte `offset`, which the server writes concurrently.
    fn word64(&self, offset: usize) -> &AtomicU64 {
        assert!(offset.is_multiple_of(8));
        // SAFETY: as `word`.
        unsafe { AtomicU64::from_ptr(self.at(offset, 8).cast()) }
    }

    /// The `len` bytes at `offset`, which the server may be writing as they are read: a reader
    /// knows a read whole by the drawing count (module docblock), never by the bytes.
    fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        // SAFETY: `at` holds the span within the mapping, which lives as long as `self` and
        // which nothing in this process writes through a reference.
        unsafe { std::slice::from_raw_parts(self.at(offset, len), len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, unmapped once.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// The reply to Watch: the three fds and the framebuffer's geometry.
struct WatchReply {
    framebuffer: OwnedFd,
    watch: OwnedFd,
    event: OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
    bpp: u32,
    pixel_offset: u32,
    tile: u32,
}

impl TryParseFd for WatchReply {
    fn try_parse_fd<'a>(
        value: &'a [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> Result<(Self, &'a [u8]), ParseError> {
        if value.len() < 32 {
            return Err(ParseError::InsufficientData);
        }
        if value[1] != 3 || fds.len() < 3 {
            return Err(ParseError::MissingFileDescriptors);
        }
        let field = |i: usize| u32::from_ne_bytes(value[8 + 4 * i..12 + 4 * i].try_into().unwrap());
        let mut taken = fds.drain(..3);
        let (framebuffer, watch, event) = (
            taken.next().unwrap(),
            taken.next().unwrap(),
            taken.next().unwrap(),
        );
        drop(taken);
        Ok((
            Self {
                framebuffer,
                watch,
                event,
                width: field(0),
                height: field(1),
                stride: field(2),
                bpp: field(3),
                pixel_offset: field(4),
                tile: field(5),
            },
            &value[32..],
        ))
    }
}

/// A watch on the framebuffer of the screen of one root window (module docblock).
pub(crate) struct SharedFramebuffer {
    opcode: u8,
    id: u32,
    framebuffer: Mapping,
    watch: Mapping,
    event: OwnedFd,
    pub width: u32,
    pub height: u32,
    stride: usize,
    pixel_offset: usize,
    tile: u32,
    tiles_x: u32,
    tiles_y: u32,
}

/// What [`SharedFramebuffer::open`] found: a watch, or why there is none.
pub(crate) enum Opened {
    Watch(SharedFramebuffer),
    /// The server has no SELKIES-FRAMEBUFFER.
    Absent,
    /// The server has it and the watch is not usable, and why.
    Declined(String),
}

impl SharedFramebuffer {
    /// Watch the framebuffer of `root`'s screen, where the server offers one of 32 bits a pixel.
    pub(crate) fn open(conn: &RustConnection, root: u32) -> Opened {
        let opcode = match conn.extension_information(EXTENSION) {
            Ok(Some(info)) => info.major_opcode,
            Ok(None) => return Opened::Absent,
            Err(e) => return Opened::Declined(format!("{EXTENSION} query: {e}")),
        };
        match Self::watch(conn, opcode, root) {
            Ok(fb) => Opened::Watch(fb),
            Err(e) => Opened::Declined(e),
        }
    }

    fn watch(conn: &RustConnection, opcode: u8, root: u32) -> Result<Self, String> {
        let id = conn.generate_id().map_err(|e| format!("watch id: {e}"))?;
        let mut req = vec![opcode, 1];
        req.extend_from_slice(&3u16.to_ne_bytes());
        req.extend_from_slice(&id.to_ne_bytes());
        req.extend_from_slice(&root.to_ne_bytes());
        let reply = conn
            .send_request_with_reply_with_fds::<WatchReply>(&[IoSlice::new(&req)], Vec::new())
            .map_err(|e| format!("{EXTENSION} watch: {e}"))?
            .reply()
            .map_err(|e| match e {
                ReplyError::X11Error(x) if x.error_kind == ErrorKind::Match => {
                    "the screen is on the GPU".to_string()
                }
                e => format!("{EXTENSION} watch refused: {e}"),
            })?;
        if reply.bpp != 32
            || reply.tile == 0
            || u64::from(reply.stride) < u64::from(reply.width) * 4
        {
            return Err(format!(
                "{}x{} at {} bits a pixel, stride {}, tile {}",
                reply.width, reply.height, reply.bpp, reply.stride, reply.tile
            ));
        }
        // SAFETY: a query of the seals on an fd this function owns.
        let seals = unsafe { libc::fcntl(reply.framebuffer.as_raw_fd(), libc::F_GET_SEALS) };
        if seals < 0 || seals & libc::F_SEAL_SHRINK == 0 {
            return Err("the framebuffer is not sealed against shrinking".into());
        }
        let pixel_offset = reply.pixel_offset as usize;
        let framebuffer = Mapping::new(
            &reply.framebuffer,
            pixel_offset + reply.stride as usize * reply.height as usize,
            false,
        )?;
        let tiles_x = reply.width.div_ceil(reply.tile);
        let tiles_y = reply.height.div_ceil(reply.tile);
        let words = (tiles_x as usize * tiles_y as usize).div_ceil(64);
        let watch = Mapping::new(&reply.watch, WATCH_BITS + words * 8, true)?;
        let fb = Self {
            opcode,
            id,
            framebuffer,
            watch,
            event: reply.event,
            width: reply.width,
            height: reply.height,
            stride: reply.stride as usize,
            pixel_offset,
            tile: reply.tile,
            tiles_x,
            tiles_y,
        };
        let head_ok = fb.framebuffer.word(0).load(Ordering::Relaxed) == MAGIC
            && fb.framebuffer.word(4).load(Ordering::Relaxed) == VERSION
            && fb.framebuffer.word(HEAD_WIDTH).load(Ordering::Relaxed) == reply.width
            && fb.framebuffer.word(HEAD_HEIGHT).load(Ordering::Relaxed) == reply.height
            && fb.framebuffer.word(HEAD_STRIDE).load(Ordering::Relaxed) == reply.stride
            && fb.framebuffer.word(HEAD_BPP).load(Ordering::Relaxed) == 32;
        let watch_ok = fb.watch.word(0).load(Ordering::Relaxed) == MAGIC
            && fb.watch.word(WATCH_TILE).load(Ordering::Relaxed) == reply.tile
            && fb.watch.word(WATCH_TILES_X).load(Ordering::Relaxed) == tiles_x
            && fb.watch.word(WATCH_TILES_Y).load(Ordering::Relaxed) == tiles_y;
        if !head_ok || !watch_ok {
            fb.close(conn);
            return Err("the framebuffer's head disagrees with the reply".into());
        }
        Ok(fb)
    }

    /// End the watch on the server; the mappings go with `self`.
    pub(crate) fn close(self, conn: &RustConnection) {
        let mut req = vec![self.opcode, 2];
        req.extend_from_slice(&2u16.to_ne_bytes());
        req.extend_from_slice(&self.id.to_ne_bytes());
        let _ = conn.send_request_without_reply(&[IoSlice::new(&req)], Vec::new());
    }

    /// Whether the screen has moved to another framebuffer (a resize): the watch is over.
    pub(crate) fn retired(&self) -> bool {
        self.framebuffer.word(HEAD_RETIRED).load(Ordering::Acquire) != 0
    }

    /// The words of the tile bitmap.
    fn words(&self) -> usize {
        (self.tiles_x as usize * self.tiles_y as usize).div_ceil(64)
    }

    /// Whether any tile was drawn into since the bitmap was last taken.
    pub(crate) fn drawn(&self) -> bool {
        (0..self.words()).any(|i| {
            self.watch
                .word64(WATCH_BITS + i * 8)
                .load(Ordering::Acquire)
                != 0
        })
    }

    /// Take the tiles drawn since the last take, handing each nonzero word of the bitmap to
    /// `into` with its index.
    fn take(&self, mut into: impl FnMut(usize, u64)) {
        for i in 0..self.words() {
            let bits = self
                .watch
                .word64(WATCH_BITS + i * 8)
                .swap(0, Ordering::AcqRel);
            if bits != 0 {
                into(i, bits);
            }
        }
    }

    /// Wait at most `timeout` for a drawing operation to end on a tile not yet taken, or for the
    /// framebuffer to retire: true where one did, or already had.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        self.watch.word(WATCH_ARMED).store(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if self.drawn() || self.retired() {
            return true;
        }
        let mut poll = libc::pollfd {
            fd: self.event.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let deadline = libc::timespec {
            tv_sec: timeout.as_secs() as _,
            tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
        };
        // SAFETY: one pollfd for the duration of the call.
        let ready = unsafe { libc::ppoll(&mut poll, 1, &deadline, std::ptr::null()) } > 0;
        if ready {
            let mut count = 0u64;
            // SAFETY: an 8-byte read of the eventfd's counter into a u64; the fd is nonblocking.
            unsafe {
                libc::read(self.event.as_raw_fd(), (&mut count as *mut u64).cast(), 8);
            }
        }
        ready || self.drawn() || self.retired()
    }

    /// The drawing count as it stands, odd while an operation runs.
    pub(crate) fn drawing_count(&self) -> u64 {
        self.framebuffer.word64(HEAD_SEQ).load(Ordering::Acquire)
    }

    /// Wait until `deadline` for a drawing operation to end after the count stood at `count`
    /// (the one running then, if one was), or for the framebuffer to retire: true where one
    /// did. Tiles drawn before it are left in the watch, so this waits on the count rather than
    /// on the bitmap [`Self::wait`] reads.
    pub(crate) fn wait_past(&self, count: u64, deadline: Instant) -> bool {
        let ended = (count + 2) & !1;
        loop {
            self.watch.word(WATCH_ARMED).store(1, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if self.drawing_count() >= ended || self.retired() {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let mut poll = libc::pollfd {
                fd: self.event.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = libc::timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: libc::c_long::from(left.subsec_nanos()),
            };
            // SAFETY: one pollfd for the duration of the call.
            if unsafe { libc::ppoll(&mut poll, 1, &timeout, std::ptr::null()) } > 0 {
                let mut drained = 0u64;
                // SAFETY: an 8-byte read of the eventfd's counter into a u64; the fd is
                // nonblocking.
                unsafe {
                    libc::read(self.event.as_raw_fd(), (&mut drained as *mut u64).cast(), 8);
                }
            }
        }
    }

    /// The drawing count once no operation runs, or `None` past `DRAW_WAIT`.
    fn settled_seq(&self) -> Option<u64> {
        let seq = self.framebuffer.word64(HEAD_SEQ);
        let start = Instant::now();
        loop {
            let s = seq.load(Ordering::Acquire);
            if s.is_multiple_of(2) {
                return Some(s);
            }
            if start.elapsed() > DRAW_WAIT {
                return None;
            }
            std::hint::spin_loop();
        }
    }

    /// The screen's pixels, `stride` bytes a row: written by the server as they are read.
    fn pixels(&self) -> &[u8] {
        self.framebuffer
            .bytes(self.pixel_offset, self.stride * self.height as usize)
    }

    /// Copy the tiles `pending` marks within the region at (`x`, `y`) of `width` x `height`
    /// into `dst` (`dst_stride` bytes a row, the region's top-left at its start). Each row of
    /// tiles lands in rows of `dst` of its own, so a change past `PARALLEL_BYTES` copies its
    /// rows of tiles on `COPY_THREADS` threads, the calling one and `crew`'s, where there is a
    /// crew: one thread copying a whole 2560x1600 screen took 1.2 to 6.7 ms, reading what the
    /// server had just drawn from another core's cache, which held a full-screen change back
    /// behind an XShm grab, the server's copy from its own.
    fn copy_tiles(
        &self,
        crew: Option<&CopyCrew>,
        pending: &[u64],
        dst: &mut [u8],
        dst_stride: usize,
        (x, y, width, height): (u32, u32, u32, u32),
        streamed: bool,
    ) {
        let tile = self.tile;
        let tx0 = x / tile;
        let tx1 = (x + width).div_ceil(tile).min(self.tiles_x);
        let (ty0, ty1) = (y / tile, (y + height).div_ceil(tile).min(self.tiles_y));
        let (tiles_x, fb_width, stride) = (self.tiles_x as usize, self.width, self.stride);
        let set = |tx: u32, ty: u32| {
            let t = ty as usize * tiles_x + tx as usize;
            pending[t / 64] >> (t % 64) & 1 != 0
        };
        let src = self.pixels();
        let bottom_of = |ty: u32| ((ty + 1) * tile).min(y + height).min(self.height);
        let mut rows = Vec::with_capacity((ty1 - ty0) as usize);
        let mut rest = dst;
        let mut copied = 0usize;
        for ty in ty0..ty1 {
            let (top, bottom) = ((ty * tile).max(y), bottom_of(ty));
            let len = ((bottom - top) as usize * dst_stride).min(rest.len());
            let (band, tail) = std::mem::take(&mut rest).split_at_mut(len);
            rest = tail;
            let marked = (tx0..tx1).filter(|&tx| set(tx, ty)).count();
            copied += marked * (tile * (bottom - top)) as usize * 4;
            if marked > 0 {
                rows.push((ty, top, bottom, band));
            }
        }
        let copy_row = |(ty, top, bottom, band): (u32, u32, u32, &mut [u8])| {
            let mut tx = tx0;
            while tx < tx1 {
                if !set(tx, ty) {
                    tx += 1;
                    continue;
                }
                let run = tx;
                while tx < tx1 && set(tx, ty) {
                    tx += 1;
                }
                let left = (run * tile).max(x);
                let right = (tx * tile).min(x + width).min(fb_width);
                let bytes = (right - left) as usize * 4;
                for row in top..bottom {
                    let s = row as usize * stride + left as usize * 4;
                    let d = (row - top) as usize * dst_stride + (left - x) as usize * 4;
                    let (to, from) = (&mut band[d..d + bytes], &src[s..s + bytes]);
                    if streamed {
                        stream_row(to, from);
                    } else {
                        to.copy_from_slice(from);
                    }
                }
            }
            if streamed {
                streamed_rows_done();
            }
        };
        match crew {
            Some(crew) if copied > PARALLEL_BYTES => {
                let per = rows.len().div_ceil(COPY_THREADS);
                let mut rows = rows.into_iter();
                let mut parts = Vec::with_capacity(COPY_THREADS);
                loop {
                    let part: Vec<_> = rows.by_ref().take(per).collect();
                    if part.is_empty() {
                        break;
                    }
                    parts.push(Mutex::new(part));
                }
                crew.run(parts.len(), &|i| {
                    let part =
                        std::mem::take(&mut *parts[i].lock().unwrap_or_else(|e| e.into_inner()));
                    part.into_iter().for_each(&copy_row);
                });
            }
            _ => rows.into_iter().for_each(copy_row),
        }
    }

    /// Convert the rows of tiles `pending` marks within the region at (`x`, `y`) of `width` x
    /// `height` into `planes` (the region's top-left at their first pixel), in their layout
    /// ([`HostPlanes::convert_rows`]), across the region's whole width for each run of such rows,
    /// split into `bands` of rows converted in parallel as the encode thread's own conversion
    /// is: the conversion reads the screen where the server keeps it, in place of copying it out
    /// first. False where the conversion refused the geometry.
    fn convert_tiles(
        &self,
        pending: &[u64],
        planes: &mut HostPlanes,
        (x, y, width, height): (u32, u32, u32, u32),
        bands: usize,
    ) -> bool {
        let tile = self.tile;
        let (tx0, tx1) = (x / tile, (x + width).div_ceil(tile).min(self.tiles_x));
        let (ty0, ty1) = (y / tile, (y + height).div_ceil(tile).min(self.tiles_y));
        let tiles_x = self.tiles_x as usize;
        let row_marked = |ty: u32| {
            (tx0..tx1).any(|tx| {
                let t = ty as usize * tiles_x + tx as usize;
                pending[t / 64] >> (t % 64) & 1 != 0
            })
        };
        let src = self.pixels();
        let mut ty = ty0;
        while ty < ty1 {
            if !row_marked(ty) {
                ty += 1;
                continue;
            }
            let first = ty;
            while ty < ty1 && row_marked(ty) {
                ty += 1;
            }
            let top = (first * tile).max(y);
            let bottom = (ty * tile).min(y + height);
            let start = top as usize * self.stride + x as usize * 4;
            let converted = planes.convert_rows(
                &src[start..],
                self.stride,
                (top - y) as usize,
                (bottom - top) as usize,
                bands,
            );
            if converted.is_err() {
                return false;
            }
        }
        true
    }
}

/// Copy `from` to `to`, which are as long, with stores that go to memory past the caches:
/// what a device reads by DMA is then neither read into the caches to be overwritten nor
/// pushes the screen out of them. [`streamed_rows_done`] follows the last row.
#[cfg(target_arch = "x86_64")]
fn stream_row(to: &mut [u8], from: &[u8]) {
    use std::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_stream_si128};
    const LANE: usize = size_of::<__m128i>();
    let head = to.as_ptr().align_offset(LANE).min(to.len());
    let (to_head, to) = to.split_at_mut(head);
    let (from_head, from) = from.split_at(head);
    to_head.copy_from_slice(from_head);
    let (to, to_tail) = to.as_chunks_mut::<LANE>();
    let (from, from_tail) = from.as_chunks::<LANE>();
    for (to, from) in to.iter_mut().zip(from) {
        // SAFETY: `from` holds the lane's bytes, and the load takes any alignment.
        let lane = unsafe { _mm_loadu_si128(from.as_ptr().cast()) };
        // SAFETY: `to` holds the lane's bytes at an address aligned to it, `head` past the start.
        unsafe { _mm_stream_si128(to.as_mut_ptr().cast(), lane) };
    }
    to_tail.copy_from_slice(from_tail);
}

/// Order the stores of [`stream_row`] before any the thread makes after it, such as the one
/// that says its part is copied.
#[cfg(target_arch = "x86_64")]
fn streamed_rows_done() {
    // SAFETY: a store fence, which every x86-64 CPU has.
    unsafe { std::arch::x86_64::_mm_sfence() };
}

#[cfg(not(target_arch = "x86_64"))]
fn stream_row(to: &mut [u8], from: &[u8]) {
    to.copy_from_slice(from);
}

#[cfg(not(target_arch = "x86_64"))]
fn streamed_rows_done() {}

/// Threads that take the parts of a large copy beside the calling thread, each parked on a
/// condition variable between copies. rayon's workers spin and yield for a while after their
/// part before they sleep, which at a capture's rate of copies is most of the time between two.
/// Here a part is taken under one lock by whichever thread is free, the caller among them, so
/// no thread runs without a part to copy.
struct CopyCrew {
    shared: Arc<Crew>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

/// What the crew's threads and the caller share.
struct Crew {
    state: Mutex<CrewState>,
    /// Signaled when a copy starts or the crew stops.
    work: Condvar,
    /// Signaled when a copy's last part ends.
    done: Condvar,
}

/// The copy under way, if any.
#[derive(Default)]
struct CrewState {
    job: Option<Job>,
    /// The next part to take, and the parts not yet ended.
    next: usize,
    left: usize,
    /// Whether a part panicked, which the caller then does.
    panicked: bool,
    stop: bool,
}

/// A copy's parts: what runs part `i` for `i` below `parts`. Its lifetime is the caller's,
/// erased: [`CopyCrew::run`] does not return while any thread may still call it.
#[derive(Clone, Copy)]
struct Job {
    run: *const (dyn Fn(usize) + Sync),
    parts: usize,
}

// SAFETY: the pointee is `Sync`, and `CopyCrew::run` keeps it alive while any thread holds it.
unsafe impl Send for Job {}

impl Crew {
    fn lock(&self) -> MutexGuard<'_, CrewState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take parts of the copy under way and run them until none is left to take; the lock is
    /// held on return. A part that panics still counts as ended, so the caller waits for every
    /// other one before it unwinds out of the memory they copy.
    fn take_parts<'a>(&'a self, mut state: MutexGuard<'a, CrewState>) -> MutexGuard<'a, CrewState> {
        while let Some(job) = state.job.filter(|job| state.next < job.parts) {
            let i = state.next;
            state.next += 1;
            drop(state);
            // SAFETY: `run` waits for every part taken to end before the job's closure goes.
            let run = unsafe { &*job.run };
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(i)));
            state = self.lock();
            state.panicked |= ended.is_err();
            state.left -= 1;
            if state.left == 0 {
                self.done.notify_all();
            }
        }
        state
    }
}

impl CopyCrew {
    /// A crew of `threads` threads, named `pixelflux-fbcopy`.
    fn new(threads: usize) -> std::io::Result<Self> {
        let shared = Arc::new(Crew {
            state: Mutex::new(CrewState::default()),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let mut crew = Self {
            shared,
            threads: Vec::with_capacity(threads),
        };
        for _ in 0..threads {
            let shared = Arc::clone(&crew.shared);
            crew.threads.push(
                std::thread::Builder::new()
                    .name("pixelflux-fbcopy".into())
                    .spawn(move || {
                        let mut state = shared.lock();
                        while !state.stop {
                            state = shared.take_parts(state);
                            if !state.stop {
                                state = shared.work.wait(state).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                    })?,
            );
        }
        Ok(crew)
    }

    /// Run `part(i)` for every `i` below `parts`, on the crew's threads and the calling one,
    /// returning once every part has run.
    fn run(&self, parts: usize, part: &(dyn Fn(usize) + Sync)) {
        // SAFETY: only the lifetime is erased; the job is cleared below, under the lock, once
        // every part has ended, and no thread takes a part of a cleared job.
        let run: &'static (dyn Fn(usize) + Sync) = unsafe { std::mem::transmute(part) };
        let mut state = self.shared.lock();
        *state = CrewState {
            job: Some(Job { run, parts }),
            next: 0,
            left: parts,
            panicked: false,
            stop: false,
        };
        self.shared.work.notify_all();
        state = self.shared.take_parts(state);
        while state.left > 0 {
            state = self
                .shared
                .done
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.job = None;
        let panicked = state.panicked;
        drop(state);
        assert!(!panicked, "a part of the copy panicked");
    }
}

impl Drop for CopyCrew {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.work.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// The capture's watch, the tiles each pool surface is missing (module docblock), and those
/// drawn since the last frame said where it changed (`changed`).
///
/// A frame's change is the tiles its read took from the watch: a read takes them before it
/// copies, and again before each copy it repeats, so every tile it took is in the surface. A
/// tile the server draws after the read is left in the watch for the frame that will hold it,
/// since a change named with a frame that does not hold it is never named with the one that
/// does, and an encoder told the tile held still then keeps the stale picture until the tile
/// is drawn again. A surface grabbed through XShm instead ([`Self::grabbed`]) takes the watch
/// after the server answered, so a tile drawn in between is named with that frame and the
/// next, which is the first that holds it.
pub(crate) struct FramebufferGrab {
    pub fb: SharedFramebuffer,
    /// The last packed surface whose pixels match the reported damage.
    rgb: Option<usize>,
    /// A small difference earns one more comparison against the same packed pixels.
    followup: bool,
    /// The drawing count of a successful conversion to planes.
    converted: Option<u64>,
    pending: Vec<Vec<u64>>,
    drawn: Vec<u64>,
    /// The tiles the last XShm grab took, named again with the frame after it.
    carry: Vec<u64>,
    /// The threads a large copy runs on, kept for the grab's life where its screen can hold a
    /// change past `PARALLEL_BYTES` ([`Self::copy_crew`]).
    crew: Option<CopyCrew>,
    /// Whether [`Self::read`] copies past the caches, for a surface a device reads by DMA.
    pub streamed: bool,
}

impl FramebufferGrab {
    /// A grab for `surfaces` pool surfaces, each missing the whole screen.
    pub(crate) fn new(fb: SharedFramebuffer, surfaces: usize) -> Self {
        let words = fb.words();
        let crew = Self::copy_crew(&fb);
        Self {
            fb,
            rgb: None,
            followup: false,
            converted: None,
            pending: vec![vec![u64::MAX; words]; surfaces],
            drawn: vec![u64::MAX; words],
            carry: vec![0; words],
            crew,
            streamed: false,
        }
    }

    /// The threads of the grab's own that take a large copy's parts beside the capture thread,
    /// or none where its screen never holds a change past `PARALLEL_BYTES` or they cannot be
    /// started (the copy then runs on the capture thread alone).
    ///
    /// The threads live as long as the grab rather than being started for each copy: a
    /// full-screen copy at 57 fps took 0.68 ms of CPU a frame at 1280x720 where started threads
    /// took 0.98, and 1.51 at 1920x1080 where they took 1.71, the copy itself no slower. The
    /// capture thread copies parts itself rather than waiting on the others, which kept the copy
    /// as fast as before. As many threads as the copy has parts leave none idle, and a crew of
    /// the grab's own keeps one display's copy from waiting on another display's work.
    fn copy_crew(fb: &SharedFramebuffer) -> Option<CopyCrew> {
        if fb.stride * fb.height as usize <= PARALLEL_BYTES {
            return None;
        }
        CopyCrew::new(COPY_THREADS - 1)
            .map_err(|e| {
                eprintln!("[X11] No shared framebuffer copy threads, copying on one thread: {e}")
            })
            .ok()
    }

    /// Take the tiles drawn since the last take into every surface's and into `drawn`.
    fn take(&mut self) {
        let (pending, drawn) = (&mut self.pending, &mut self.drawn);
        self.fb.take(|i, bits| {
            for p in pending.iter_mut() {
                p[i] |= bits;
            }
            drawn[i] |= bits;
        });
    }

    /// Where the frame just read differs from the one before, within the region at (`x`, `y`)
    /// of `width` x `height`, in its coordinates: a rectangle a run of tiles along a row of
    /// them. The tiles are those the reads since the last call took (the type's docblock), so
    /// this is called once after each frame's read.
    pub(crate) fn changed(
        &mut self,
        (x, y, width, height): (u32, u32, u32, u32),
    ) -> Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>> {
        let tile = self.fb.tile;
        let tiles_x = self.fb.tiles_x as usize;
        let drawn = std::mem::replace(&mut self.drawn, std::mem::take(&mut self.carry));
        self.carry = vec![0; self.fb.words()];
        let set = |tx: u32, ty: u32| {
            let t = ty as usize * tiles_x + tx as usize;
            drawn[t / 64] >> (t % 64) & 1 != 0
        };
        let (tx0, tx1) = (x / tile, (x + width).div_ceil(tile).min(self.fb.tiles_x));
        let (ty0, ty1) = (y / tile, (y + height).div_ceil(tile).min(self.fb.tiles_y));
        let mut rects = Vec::new();
        for ty in ty0..ty1 {
            let mut tx = tx0;
            while tx < tx1 {
                if !set(tx, ty) {
                    tx += 1;
                    continue;
                }
                let run = tx;
                while tx < tx1 && set(tx, ty) {
                    tx += 1;
                }
                let left = (run * tile).max(x);
                let right = (tx * tile).min(x + width);
                let top = (ty * tile).max(y);
                let bottom = ((ty + 1) * tile).min(y + height);
                rects.push(smithay::utils::Rectangle::new(
                    ((left - x) as i32, (top - y) as i32).into(),
                    ((right - left) as i32, (bottom - top) as i32).into(),
                ));
            }
        }
        rects
    }

    /// Mark the whole screen missing from every surface and drawn since the last frame (a
    /// region moved, the surfaces were recreated): the next frame differs from the one before
    /// wherever it lies, which no drawing reported.
    pub(crate) fn invalidate(&mut self) {
        self.forget_rgb();
        for p in self.pending.iter_mut() {
            p.fill(u64::MAX);
        }
        self.drawn.fill(u64::MAX);
    }

    /// Mark the whole screen missing from every surface, nothing drawn: the surfaces were kept
    /// in the other form (pixels or planes) meanwhile.
    pub(crate) fn refill(&mut self) {
        for p in self.pending.iter_mut() {
            p.fill(u64::MAX);
        }
    }

    /// Mark the area at (`x`, `y`), `width` x `height`, in screen coordinates, missing from
    /// surface `idx`: an overlay drawn onto it.
    pub(crate) fn overlaid(&mut self, idx: usize, x: i32, y: i32, width: i32, height: i32) {
        self.forget_rgb();
        let tile = self.fb.tile as i32;
        let (tiles_x, tiles_y) = (self.fb.tiles_x as i32, self.fb.tiles_y as i32);
        let tx0 = x.max(0) / tile;
        let ty0 = y.max(0) / tile;
        let tx1 = ((x + width).max(0) as u32)
            .div_ceil(tile as u32)
            .min(tiles_x as u32) as i32;
        let ty1 = ((y + height).max(0) as u32)
            .div_ceil(tile as u32)
            .min(tiles_y as u32) as i32;
        let pending = &mut self.pending[idx];
        for ty in ty0..ty1 {
            for tx in tx0..tx1 {
                let t = (ty * tiles_x + tx) as usize;
                pending[t / 64] |= 1 << (t % 64);
            }
        }
    }

    /// Bring surface `idx` (`dst`, `dst_stride` bytes a row) up to the screen over the region at
    /// (`x`, `y`) of `width` x `height`: false where no whole read came in `READ_ATTEMPTS`, or
    /// the region runs past the framebuffer (a resize the capture has not followed yet), the
    /// surface left to an XShm grab, which [`Self::grabbed`] then records.
    pub(crate) fn read(
        &mut self,
        idx: usize,
        dst: &mut [u8],
        dst_stride: usize,
        region: (u32, u32, u32, u32),
    ) -> bool {
        self.forget_rgb();
        let (x, y, width, height) = region;
        if x + width > self.fb.width || y + height > self.fb.height {
            return false;
        }
        self.take();
        for _ in 0..READ_ATTEMPTS {
            let Some(before) = self.fb.settled_seq() else {
                continue;
            };
            self.fb.copy_tiles(
                self.crew.as_ref(),
                &self.pending[idx],
                dst,
                dst_stride,
                region,
                self.streamed,
            );
            fence(Ordering::Acquire);
            if self.fb.framebuffer.word64(HEAD_SEQ).load(Ordering::Acquire) == before {
                self.pending[idx].fill(0);
                return true;
            }
            self.take();
        }
        false
    }

    /// Whether [`Self::convert`] takes the region at (`x`, `y`) of `width` x `height`: one with
    /// even edges, within the framebuffer, whose last row does not start inside the
    /// framebuffer's last row and so end short of a whole stride.
    pub(crate) fn converts(&self, (x, y, width, height): (u32, u32, u32, u32)) -> bool {
        x + width <= self.fb.width
            && y + height <= self.fb.height
            && (x | y | width | height).is_multiple_of(2)
            && !(y + height == self.fb.height && x > 0)
    }

    /// [`Self::read`] into the planes of surface `idx` (`planes`) instead of its pixels: the
    /// tiles it misses converted from the screen under the same drawing count, false where no
    /// whole conversion came in `READ_ATTEMPTS`, or the region is not one the conversion takes
    /// ([`Self::converts`]) or planes of its size.
    pub(crate) fn convert(
        &mut self,
        idx: usize,
        planes: &mut HostPlanes,
        region: (u32, u32, u32, u32),
        bands: usize,
    ) -> bool {
        self.converted = None;
        if !self.converts(region) || planes.size() != (region.2 as usize, region.3 as usize) {
            return false;
        }
        self.take();
        for _ in 0..READ_ATTEMPTS {
            let Some(before) = self.fb.settled_seq() else {
                continue;
            };
            if !self
                .fb
                .convert_tiles(&self.pending[idx], planes, region, bands)
            {
                return false;
            }
            fence(Ordering::Acquire);
            if self.fb.framebuffer.word64(HEAD_SEQ).load(Ordering::Acquire) == before {
                self.pending[idx].fill(0);
                self.converted = Some(before);
                return true;
            }
            self.take();
        }
        false
    }

    /// Keep the index after a packed still read only. A draw between taking
    /// damage and copying can already be in the pixels without having been
    /// reported to the encoder. Its pending bits rule the reference out.
    pub(super) fn remember_rgb(&mut self, idx: usize) {
        self.followup = false;
        self.rgb = (!self.fb.drawn() && !self.fb.retired()).then_some(idx);
    }

    pub(super) fn forget_rgb(&mut self) {
        self.rgb = None;
        self.converted = None;
    }

    /// Compare a canvas repaint and, if it changed a small area, one redraw.
    /// Both use the last packed still. Equality, a race, or the second comparison
    /// spends the reference so continuous draws cannot scan it every frame.
    pub(super) fn still_damage(
        &mut self,
        surfaces: &[super::ShmSurface],
        region: (u32, u32, u32, u32),
        changed: &[StillRect],
    ) -> Option<Repaint> {
        if self.rgb.is_none() || !large_report(changed) {
            return None;
        }
        let idx = self.rgb.take()?;
        let seq = self.converted?;
        let old = surfaces.get(idx)?;
        let (x, y, w, h) = region;
        if (u32::from(old.width), u32::from(old.height)) != (w, h)
            || self.fb.retired()
            || self.fb.drawing_count() != seq
        {
            return None;
        }
        let start = y as usize * self.fb.stride + x as usize * 4;
        let area = compare_repaint(
            old.as_slice(),
            old.stride,
            &self.fb.pixels()[start..],
            self.fb.stride,
            changed,
        )?;
        fence(Ordering::Acquire);
        if self.fb.drawing_count() != seq || self.fb.retired() {
            return None;
        }
        if !self.followup && area[0].size.w != 0 {
            self.rgb = Some(idx);
            self.followup = true;
        }
        Some(area)
    }

    /// Surface `idx` was grabbed whole through XShm: it misses nothing drawn before the server
    /// answered. The tiles taken here may have been drawn after that answer, so they stay
    /// missing from the surface and are named with the next frame as well (`carry`).
    pub(crate) fn grabbed(&mut self, idx: usize) {
        self.forget_rgb();
        self.pending[idx].fill(0);
        let (pending, drawn, carry) = (&mut self.pending, &mut self.drawn, &mut self.carry);
        self.fb.take(|i, bits| {
            for p in pending.iter_mut() {
                p[i] |= bits;
            }
            drawn[i] |= bits;
            carry[i] |= bits;
        });
    }
}

/// Damage in frame pixels.
pub(super) type StillRect = smithay::utils::Rectangle<i32, smithay::utils::Physical>;

/// One annotation and a distant indicator, with empty slots last.
pub(super) type Repaint = [StillRect; 2];

/// Only check large repaints. Small reports often precede the canvas draw
/// and are cheap enough to refresh as they are.
pub(super) fn large_report(rects: &[StillRect]) -> bool {
    rects
        .iter()
        .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
        .sum::<i64>()
        >= 65_536
}

/// Compare equal-length runs of whole BGRX pixels. OR keeps every differing
/// bit, so a change in one pixel can never cancel a change in another. The
/// fourth byte is padding, even on a canvas that rewrites all of it.
fn same_bgr(a: &[u8], b: &[u8]) -> bool {
    let (a, _) = a.as_chunks::<4>();
    let (b, _) = b.as_chunks::<4>();
    let diff = a.iter().zip(b).fold(0u32, |bits, (x, y)| {
        bits | (u32::from_le_bytes(*x) ^ u32::from_le_bytes(*y))
    });
    diff & 0x00ff_ffff == 0
}

/// Group the differing 16-pixel runs into at most two small rectangles.
/// A repaint may change an annotation and an indicator far from it.
fn compare_repaint(
    old: &[u8],
    old_stride: usize,
    current: &[u8],
    current_stride: usize,
    rects: &[StillRect],
) -> Option<Repaint> {
    let mut boxes = [StillRect::new((0, 0).into(), (0, 0).into()); 2];
    for r in rects {
        let x = r.loc.x as usize;
        let w = r.size.w as usize;
        for row in r.loc.y as usize..(r.loc.y + r.size.h) as usize {
            let a = row * old_stride + x * 4;
            let b = row * current_stride + x * 4;
            let before = old.get(a..a + 4 * w)?;
            let after = current.get(b..b + 4 * w)?;
            if same_bgr(before, after) {
                continue;
            }
            for (j, (src, dst)) in before.chunks(64).zip(after.chunks(64)).enumerate() {
                if same_bgr(src, dst) {
                    continue;
                }
                let x0 = (x + j * 16) as i32;
                let x1 = (x + ((j + 1) * 16).min(w)) as i32;
                let run = StillRect::new((x0, row as i32).into(), (x1 - x0, 1).into());
                let mut fit = false;
                for r in &mut boxes {
                    let joined = if r.size.w == 0 { run } else { r.merge(run) };
                    if joined.size.w <= 128 && joined.size.h <= 64 {
                        *r = joined;
                        fit = true;
                        break;
                    }
                }
                if !fit {
                    return None;
                }
            }
        }
    }
    Some(boxes)
}

#[cfg(test)]
mod tests {
    use super::super::ShmSurface;
    use super::*;
    use crate::encoders::session::{PlaneLayout, Planes};
    use crate::encoders::software::Nv12Planes;

    /// A framebuffer and watch in anonymous memory, `width` x `height` with `tile`-pixel tiles,
    /// the pixels each their own index.
    fn fake(width: u32, height: u32, tile: u32) -> SharedFramebuffer {
        let anon = |len: usize| {
            let fd = crate::memfd_create(c"test", 0);
            assert!(fd >= 0);
            // SAFETY: a memfd of this process, which nothing else owns.
            let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            // SAFETY: sizes the memfd before it is mapped.
            assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), len as i64) }, 0);
            let map = Mapping::new(&fd, len, true).unwrap();
            (fd, map)
        };
        let stride = width as usize * 4;
        let (_, framebuffer) = anon(4096 + stride * height as usize);
        let tiles_x = width.div_ceil(tile);
        let tiles_y = height.div_ceil(tile);
        let (_, watch) = anon(WATCH_BITS + (tiles_x * tiles_y).div_ceil(64) as usize * 8);
        let (event, _) = anon(8);
        for i in 0..(width * height) as usize {
            framebuffer
                .word(4096 + i * 4)
                .store(i as u32, Ordering::Relaxed);
        }
        SharedFramebuffer {
            opcode: 0,
            id: 0,
            framebuffer,
            watch,
            event,
            width,
            height,
            stride,
            pixel_offset: 4096,
            tile,
            tiles_x,
            tiles_y,
        }
    }

    fn repaint_mark_all(fb: &SharedFramebuffer) {
        for word in 0..fb.words() {
            fb.watch
                .word64(WATCH_BITS + 8 * word)
                .store(u64::MAX, Ordering::Release);
        }
    }

    const REPAINT_REGION: (u32, u32, u32, u32) = (8, 4, 256, 256);

    fn repaint_rect(x: i32, y: i32, w: i32, h: i32) -> StillRect {
        StillRect::new((x, y).into(), (w, h).into())
    }

    /// Keep a fake packed surface alive through the callback and convert
    /// in place at its index to check that the packed bytes survive.
    fn repaint_fixture(run: impl FnOnce(&mut FramebufferGrab, &[ShmSurface], &mut HostPlanes)) {
        let mut grab = FramebufferGrab::new(fake(288, 272, 16), 2);
        let mut bytes = vec![0u8; 256 * 256 * 4];
        assert!(grab.read(0, &mut bytes, 256 * 4, REPAINT_REGION));
        grab.remember_rgb(0);
        assert_eq!(grab.rgb, Some(0));
        assert!(!grab.changed(REPAINT_REGION).is_empty());
        let surfaces = [ShmSurface {
            shmseg: 0,
            addr: bytes.as_mut_ptr(),
            size: bytes.len(),
            width: 256,
            height: 256,
            stride: 256 * 4,
        }];
        let mut host = HostPlanes::new(PlaneLayout::Nv12, 256, 256);
        grab.refill();
        // Converting at the reference index must not modify the packed copy.
        assert!(grab.convert(0, &mut host, REPAINT_REGION, 1));
        let idle = grab.changed(REPAINT_REGION);
        assert!(idle.is_empty());
        assert!(
            grab.still_damage(&surfaces, REPAINT_REGION, &idle)
                .is_none()
        );
        assert_eq!(grab.rgb, Some(0));
        run(&mut grab, &surfaces, &mut host);
        drop(bytes);
    }

    #[test]
    fn a_draw_waiting_to_be_reported_rules_out_a_new_reference() {
        repaint_fixture(|grab, _, _| {
            let mut bytes = vec![0; 256 * 256 * 4];
            assert!(grab.read(1, &mut bytes, 256 * 4, REPAINT_REGION));
            draw(&grab.fb, (32, 16, 1, 1), 7);
            grab.remember_rgb(1);
            assert!(grab.rgb.is_none());
            assert!(grab.fb.drawn());
        });
    }

    #[test]
    fn an_equal_repaint_spends_the_reference() {
        repaint_fixture(|grab, surfaces, host| {
            repaint_mark_all(&grab.fb);
            assert!(grab.convert(1, host, REPAINT_REGION, 1));
            let changed = grab.changed(REPAINT_REGION);
            let pending = grab.pending.clone();
            assert_eq!(
                grab.still_damage(surfaces, REPAINT_REGION, &changed),
                Some([repaint_rect(0, 0, 0, 0); 2])
            );
            assert_eq!(grab.pending, pending);
            assert!(grab.convert(0, host, REPAINT_REGION, 1));
            assert!(
                grab.still_damage(surfaces, REPAINT_REGION, &changed)
                    .is_none()
            );
        });
    }

    #[test]
    fn an_overlay_a_fallback_or_a_pan_invalidates_the_reference() {
        for mode in 0..5 {
            repaint_fixture(|grab, surfaces, host| {
                let mut region = REPAINT_REGION;
                match mode {
                    0 => grab.overlaid(0, 8, 4, 10, 10),
                    1 => {
                        repaint_mark_all(&grab.fb);
                        grab.grabbed(1);
                        assert!(!grab.changed(region).is_empty());
                        assert!(
                            grab.drawn.iter().any(|bits| *bits != 0),
                            "carry is preserved"
                        );
                    }
                    2 => {
                        // Live origin changes call invalidate even at identical dimensions.
                        grab.invalidate();
                        region.0 += 2;
                    }
                    3 => grab.forget_rgb(),
                    _ => {
                        let mut dst = vec![0u8; 256 * 256 * 4];
                        assert!(!grab.read(1, &mut dst, 1024, (64, 4, 256, 256)));
                    }
                }
                assert!(grab.rgb.is_none());
                assert!(grab.converted.is_none());
                repaint_mark_all(&grab.fb);
                assert!(grab.convert(1, host, region, 1));
                let changed = grab.changed(region);
                assert!(!changed.is_empty());
                assert!(grab.still_damage(surfaces, region, &changed).is_none());
            });
        }
    }

    #[test]
    fn a_repaint_requires_a_stable_screen_and_a_successful_conversion() {
        for mode in 0..5 {
            repaint_fixture(|grab, surfaces, host| {
                repaint_mark_all(&grab.fb);
                assert!(grab.convert(1, host, REPAINT_REGION, 1));
                let mut changed = grab.changed(REPAINT_REGION);
                match mode {
                    0 => grab
                        .fb
                        .framebuffer
                        .word64(HEAD_SEQ)
                        .store(1, Ordering::Release),
                    1 => grab
                        .fb
                        .framebuffer
                        .word64(HEAD_SEQ)
                        .store(2, Ordering::Release),
                    2 => grab
                        .fb
                        .framebuffer
                        .word(HEAD_RETIRED)
                        .store(1, Ordering::Release),
                    3 => assert!(!grab.convert(1, host, (7, 4, 256, 256), 1)),
                    _ => changed.truncate(1),
                }
                assert!(
                    grab.still_damage(surfaces, REPAINT_REGION, &changed)
                        .is_none()
                );
                assert_eq!(grab.rgb.is_some(), mode == 4);
            });
        }
    }

    #[test]
    fn two_distant_changes_fit_and_a_third_keeps_the_whole_report() {
        let a = 512 * 4;
        let old = vec![0u8; a * 160];
        let mut new = old.clone();
        let rows = [repaint_rect(0, 0, 512, 160)];
        new[8 * a + 16 * 4] = 1;
        new[71 * a + 143 * 4] = 1;
        new[135 * a + 472 * 4] = 1;
        let boxes = [repaint_rect(16, 8, 128, 64), repaint_rect(464, 135, 16, 1)];
        assert_eq!(compare_repaint(&old, a, &new, a, &rows), Some(boxes));
        new[71 * a + 144 * 4] = 1;
        assert!(compare_repaint(&old, a, &new, a, &rows).is_none());
        new[71 * a + 144 * 4] = 0;
        new[7 * a + 17 * 4] = 1;
        assert!(compare_repaint(&old, a, &new, a, &rows).is_none());
        new[7 * a + 17 * 4] = 0;
        new[72 * a + 474 * 4] = 1;
        let flipped = [repaint_rect(0, 72, 512, 88), repaint_rect(0, 0, 512, 72)];
        let actual = compare_repaint(&old, a, &new, a, &flipped).unwrap();
        assert_eq!(actual, [repaint_rect(464, 72, 16, 64), boxes[0]]);
    }

    #[test]
    fn a_small_report_leaves_the_reference_for_the_canvas_repaint() {
        repaint_fixture(|grab, surfaces, host| {
            draw(&grab.fb, (245, 241, 1, 1), 2);
            assert!(grab.convert(1, host, REPAINT_REGION, 1));
            let small = grab.changed(REPAINT_REGION);
            assert!(!small.is_empty() && !large_report(&small));
            assert!(
                grab.still_damage(surfaces, REPAINT_REGION, &small)
                    .is_none()
            );
            assert_eq!(grab.rgb, Some(0));
            draw(&grab.fb, (15, 11, 1, 1), 7);
            repaint_mark_all(&grab.fb);
            assert!(grab.convert(0, host, REPAINT_REGION, 1));
            let big = grab.changed(REPAINT_REGION);
            assert!(large_report(&big));
            assert_eq!(
                grab.still_damage(surfaces, REPAINT_REGION, &big),
                Some([repaint_rect(0, 7, 16, 1), repaint_rect(224, 237, 16, 1)])
            );
            draw(&grab.fb, (31, 11, 1, 1), 9);
            repaint_mark_all(&grab.fb);
            assert!(grab.convert(1, host, REPAINT_REGION, 1));
            let next = grab.changed(REPAINT_REGION);
            assert_eq!(
                grab.still_damage(surfaces, REPAINT_REGION, &next),
                Some([repaint_rect(0, 7, 32, 1), repaint_rect(224, 237, 16, 1)])
            );
            assert_eq!(grab.rgb, None);
        });
    }

    #[test]
    fn repaint_ignores_only_x_even_on_the_last_pixel_of_a_short_run() {
        let (a, b) = (4 * 303 + 7, 4 * 303 + 4);
        let src = vec![0u8; a * 257];
        let mut dst = vec![0u8; b * 257];
        for row in dst.chunks_exact_mut(b) {
            for p in row[..4 * 303].as_chunks_mut::<4>().0 {
                p[3] = 0xff;
            }
            row[4 * 303..].fill(42);
        }
        let area = [repaint_rect(3, 0, 300, 257)];
        let empty = repaint_rect(0, 0, 0, 0);
        assert_eq!(compare_repaint(&src, a, &dst, b, &area), Some([empty; 2]));
        for c in 0..3 {
            let i = b * 256 + 302 * 4 + c;
            dst[i] = 1;
            assert_eq!(
                compare_repaint(&src, a, &dst, b, &area),
                Some([repaint_rect(291, 256, 12, 1), empty])
            );
            dst[i] = 0;
        }
        dst[b * 256 + 301 * 4] = 1;
        dst[b * 256 + 302 * 4] = 1;
        assert_ne!(compare_repaint(&src, a, &dst, b, &area), Some([empty; 2]));
    }

    #[test]
    fn a_copy_past_the_parallel_threshold_lands_every_pixel_where_it_belongs() {
        let (w, h) = (1280usize, 720usize);
        let mut grab = FramebufferGrab::new(fake(w as u32, h as u32, 64), 1);
        assert!(
            grab.crew.is_some(),
            "a screen this size copies on several threads"
        );
        let (x, y, rw, rh) = (8usize, 4usize, w - 24, h - 12);
        assert!(rw * rh * 4 > PARALLEL_BYTES);
        for streamed in [false, true] {
            grab.streamed = streamed;
            grab.invalidate();
            let mut dst = vec![0u8; rw * rh * 4];
            assert!(grab.read(
                0,
                &mut dst,
                rw * 4,
                (x as u32, y as u32, rw as u32, rh as u32)
            ));
            for row in 0..rh {
                for col in 0..rw {
                    assert_eq!(
                        pixel(&dst, rw * 4, col, row),
                        ((row + y) * w + col + x) as u32
                    );
                }
            }
        }
    }

    #[test]
    fn a_streamed_row_is_the_bytes_it_was_given_at_any_edge() {
        let from: Vec<u8> = (0..400u32).map(|i| (i * 7 + 1) as u8).collect();
        for start in 0..20 {
            for len in [0, 1, 15, 16, 17, 64, 255, 256, 301] {
                let mut to = vec![0u8; 400];
                stream_row(&mut to[start..start + len], &from[3..3 + len]);
                streamed_rows_done();
                assert_eq!(to[start..start + len], from[3..3 + len], "{len} at {start}");
                assert!(
                    to[..start]
                        .iter()
                        .chain(&to[start + len..])
                        .all(|&b| b == 0)
                );
            }
        }
    }

    #[test]
    fn a_crew_runs_every_part_once_and_outlives_one_that_panics() {
        let crew = CopyCrew::new(3).expect("threads");
        for parts in [1usize, 2, 4, 9] {
            for _ in 0..200 {
                let ran: Vec<AtomicU32> = (0..parts).map(|_| AtomicU32::new(0)).collect();
                crew.run(parts, &|i| {
                    ran[i].fetch_add(1, Ordering::Relaxed);
                });
                assert!(ran.iter().all(|n| n.load(Ordering::Relaxed) == 1));
            }
        }
        let ran = AtomicU32::new(0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crew.run(4, &|i| {
                assert!(i != 2, "part 2");
                ran.fetch_add(1, Ordering::Relaxed);
            });
        }));
        assert!(result.is_err(), "the caller is told");
        assert_eq!(
            ran.load(Ordering::Relaxed),
            3,
            "every other part ended first"
        );
        crew.run(4, &|_| {
            ran.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(ran.load(Ordering::Relaxed), 7);
    }

    fn process_cpu() -> Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: one timespec written by the call.
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    #[test]
    #[ignore = "prints measurements"]
    fn bench_copy_tiles() {
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (2560, 1600)] {
            let fb = fake(w, h, 64);
            let crew = FramebufferGrab::copy_crew(&fb);
            let pending = vec![u64::MAX; (fb.tiles_x * fb.tiles_y).div_ceil(64) as usize];
            let mut dst = vec![0u8; (w * h * 4) as usize];
            for (label, pace, streamed) in [
                ("back to back", None, false),
                ("back to back, streamed", None, true),
                ("57 fps", Some(1.0 / 57.0), false),
                ("57 fps, streamed", Some(1.0 / 57.0), true),
            ] {
                let frames = 400u32;
                let (cpu0, wall0) = (process_cpu(), Instant::now());
                let mut copy_wall = Duration::ZERO;
                for _ in 0..frames {
                    let start = Instant::now();
                    fb.copy_tiles(
                        crew.as_ref(),
                        &pending,
                        &mut dst,
                        (w * 4) as usize,
                        (0, 0, w, h),
                        streamed,
                    );
                    copy_wall += start.elapsed();
                    if let Some(p) = pace {
                        std::thread::sleep(
                            Duration::from_secs_f64(p).saturating_sub(start.elapsed()),
                        );
                    }
                }
                let cpu = process_cpu() - cpu0;
                println!(
                    "BENCH {w}x{h} {label:<22} copy {:.3} ms  cpu {:.3} ms a frame  ({:.1} s)",
                    copy_wall.as_secs_f64() * 1e3 / f64::from(frames),
                    cpu.as_secs_f64() * 1e3 / f64::from(frames),
                    wall0.elapsed().as_secs_f64()
                );
            }
        }
    }

    fn pixel(dst: &[u8], stride: usize, x: usize, y: usize) -> u32 {
        u32::from_ne_bytes(dst[y * stride + x * 4..][..4].try_into().unwrap())
    }

    #[test]
    fn a_surface_takes_the_tiles_it_misses_within_its_region() {
        let mut grab = FramebufferGrab::new(fake(64, 48, 16), 2);
        let (w, h) = (40usize, 30usize);
        let mut dst = vec![0u8; w * h * 4];
        assert!(grab.read(0, &mut dst, w * 4, (8, 10, w as u32, h as u32)));
        for y in 0..h {
            for x in 0..w {
                assert_eq!(pixel(&dst, w * 4, x, y), ((y + 10) * 64 + x + 8) as u32);
            }
        }
        dst.fill(0);
        grab.fb
            .watch
            .word64(WATCH_BITS)
            .store(1 << 5, Ordering::Relaxed);
        assert!(grab.read(0, &mut dst, w * 4, (8, 10, w as u32, h as u32)));
        let copied = (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(&dst, w * 4, x, y) != 0)
            .count();
        assert_eq!(
            copied,
            16 * 16,
            "tile 5, x 16..32 and y 16..32, within the region"
        );
        let mut other = vec![0u8; w * h * 4];
        assert!(grab.read(1, &mut other, w * 4, (8, 10, w as u32, h as u32)));
        assert_eq!(
            pixel(&other, w * 4, 0, 0),
            (10 * 64 + 8) as u32,
            "a surface that held nothing yet takes the whole region"
        );
    }

    /// The planes `copy` would give, converting the pixels a read copied out.
    fn converted_copy(grab: &mut FramebufferGrab, region: (u32, u32, u32, u32)) -> Nv12Planes {
        let (w, h) = (region.2 as usize, region.3 as usize);
        let mut dst = vec![0u8; w * h * 4];
        assert!(grab.read(0, &mut dst, w * 4, region));
        let mut planes = Nv12Planes::new(w, h);
        let strides = (planes.stride[0], planes.stride[1]);
        let (y, uv) = planes.planes_mut();
        crate::encoders::convert::convert_to_nv12_mt(
            &dst,
            (w * 4) as u32,
            w,
            h,
            false,
            y,
            uv,
            strides,
            1,
        )
        .unwrap();
        planes
    }

    #[test]
    fn converting_in_place_gives_the_planes_a_copy_converted_gives() {
        let region = (8, 16, 48, 32);
        let expected = converted_copy(&mut FramebufferGrab::new(fake(64, 64, 16), 1), region);
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        let mut planes = HostPlanes::new(PlaneLayout::Nv12, 48, 32);
        assert!(grab.convert(0, &mut planes, region, 2));
        assert!(planes.nv12().unwrap().planes() == expected.planes());
    }

    #[test]
    fn a_conversion_takes_only_the_rows_of_tiles_drawn() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        let mut host = HostPlanes::new(PlaneLayout::Nv12, 64, 48);
        assert!(grab.convert(0, &mut host, (0, 0, 64, 48), 2));
        let HostPlanes::Nv12(planes) = &mut host else {
            unreachable!()
        };
        planes.planes_mut().0.fill(0);
        grab.fb
            .watch
            .word64(WATCH_BITS)
            .store(1 << 5, Ordering::Relaxed);
        assert!(grab.convert(0, &mut host, (0, 0, 64, 48), 2));
        let planes = host.nv12().unwrap();
        let stride = planes.stride[0];
        for (row, line) in planes.planes().0.chunks(stride).enumerate() {
            assert_eq!(
                line[..64].iter().any(|&l| l != 0),
                (16..32).contains(&row),
                "tile 5 lies in rows 16..32, converted across the region's width (row {row})"
            );
        }
    }

    #[test]
    fn a_conversion_refuses_what_its_planes_cannot_hold() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        let mut planes = HostPlanes::new(PlaneLayout::Nv12, 64, 64);
        assert!(
            !grab.convert(0, &mut planes, (1, 0, 32, 32), 1),
            "an odd edge"
        );
        assert!(
            !grab.convert(0, &mut planes, (8, 0, 32, 64), 1),
            "a last row short of the stride"
        );
        assert!(
            !grab.convert(0, &mut planes, (0, 0, 80, 32), 1),
            "past the framebuffer"
        );
    }

    #[test]
    fn a_conversion_takes_the_regions_converts_names() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        for region in [
            (0, 0, 64, 64),
            (8, 16, 48, 32),
            (0, 32, 64, 32),
            (1, 0, 32, 32),
            (8, 0, 32, 64),
            (32, 32, 32, 32),
            (0, 0, 80, 32),
        ] {
            let (w, h) = (region.2 as usize, region.3 as usize);
            let mut planes = HostPlanes::new(PlaneLayout::I420 { bt601: false }, w, h);
            assert_eq!(
                grab.converts(region),
                grab.convert(0, &mut planes, region, 1),
                "{region:?}"
            );
        }
    }

    #[test]
    fn a_read_an_operation_runs_across_is_not_taken() {
        let mut grab = FramebufferGrab::new(fake(32, 32, 16), 1);
        grab.fb
            .framebuffer
            .word64(HEAD_SEQ)
            .store(1, Ordering::Relaxed);
        let mut dst = vec![0u8; 32 * 32 * 4];
        assert!(
            !grab.read(0, &mut dst, 32 * 4, (0, 0, 32, 32)),
            "a drawing operation that never ends leaves the frame to XShm"
        );
        grab.grabbed(0);
        assert!(grab.pending[0].iter().all(|&w| w == 0));
    }

    #[test]
    fn a_frame_says_where_the_screen_was_drawn_within_its_region() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        let mut dst = vec![0u8; 64 * 64 * 4];
        assert!(grab.read(0, &mut dst, 256, (8, 8, 48, 48)));
        assert_eq!(
            grab.changed((8, 8, 48, 48)).len(),
            4,
            "a first frame changed whole, a run of tiles a row"
        );
        grab.fb
            .watch
            .word64(WATCH_BITS)
            .store(0b0110 << 4, Ordering::Relaxed);
        assert!(grab.read(0, &mut dst, 256, (8, 8, 48, 48)));
        let rects = grab.changed((8, 8, 48, 48));
        assert_eq!(
            rects,
            vec![smithay::utils::Rectangle::new(
                (8, 8).into(),
                (32, 16).into()
            )],
            "tiles (1,1) and (2,1), at 16..48 by 16..32, in the region's coordinates"
        );
        assert!(grab.read(0, &mut dst, 256, (8, 8, 48, 48)));
        assert!(grab.changed((8, 8, 48, 48)).is_empty());
    }

    #[test]
    fn a_tile_taken_with_an_xshm_grab_is_named_with_the_next_frame_too() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 2);
        let region = (0, 0, 64, 64);
        let mut b = vec![0u8; 64 * 64 * 4];
        grab.grabbed(0);
        grab.changed(region);
        grab.fb
            .watch
            .word64(WATCH_BITS)
            .store(1 << 5, Ordering::Relaxed);
        grab.grabbed(0);
        let with_grab = grab.changed(region);
        assert!(grab.read(1, &mut b, 256, region));
        let after = grab.changed(region);
        let covers = |rects: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>]| {
            rects.iter().any(|r| {
                r.loc.x <= 24 && 24 < r.loc.x + r.size.w && r.loc.y <= 24 && 24 < r.loc.y + r.size.h
            })
        };
        assert!(covers(&with_grab), "named with the grabbed frame");
        assert!(
            covers(&after),
            "and with the next, the first the tile is known to be in"
        );
        assert!(
            grab.pending[0][0] >> 5 & 1 != 0,
            "the grabbed surface still misses it, as the grab may predate it"
        );
        assert!(grab.read(0, &mut b, 256, region));
        assert!(
            grab.changed(region).is_empty(),
            "and it is named no further"
        );
    }

    #[test]
    fn a_tile_drawn_after_a_read_is_reported_with_the_frame_that_holds_it() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 2);
        let region = (0, 0, 64, 64);
        let mut a = vec![0u8; 64 * 64 * 4];
        let mut b = vec![0u8; 64 * 64 * 4];
        assert!(grab.read(0, &mut a, 256, region));
        grab.changed(region);
        assert!(grab.read(1, &mut b, 256, region));
        grab.changed(region);
        assert!(grab.read(0, &mut a, 256, region));
        grab.fb
            .watch
            .word64(WATCH_BITS)
            .store(1 << 5, Ordering::Relaxed);
        let before = grab.changed(region);
        assert!(grab.read(1, &mut b, 256, region));
        let after = grab.changed(region);
        let covers = |rects: &[smithay::utils::Rectangle<i32, smithay::utils::Physical>]| {
            rects.iter().any(|r| {
                r.loc.x <= 24 && 24 < r.loc.x + r.size.w && r.loc.y <= 24 && 24 < r.loc.y + r.size.h
            })
        };
        assert!(
            covers(&after),
            "tile (1,1), drawn after surface 0 was read, is reported with surface 1, which holds it"
        );
        assert!(!covers(&before), "and not with surface 0, which does not");
    }

    #[test]
    fn an_overlay_marks_its_tiles_missing() {
        let mut grab = FramebufferGrab::new(fake(64, 64, 16), 1);
        grab.grabbed(0);
        grab.overlaid(0, 20, 30, 10, 10);
        let set: Vec<usize> = (0..16)
            .filter(|&t| grab.pending[0][0] >> t & 1 != 0)
            .collect();
        assert_eq!(set, vec![5, 9], "tiles (1,1) and (1,2)");
    }

    /// Draw the rectangle at (`x`, `y`) of `w` x `h` into the fake framebuffer, each pixel a
    /// function of its place and of `seed`, and mark the tiles it covers drawn, as the server
    /// does.
    fn draw(fb: &SharedFramebuffer, (x, y, w, h): (u32, u32, u32, u32), seed: u32) {
        for row in y..y + h {
            for col in x..x + w {
                let px = u32::from_le_bytes([
                    (col * 3 + seed * 17) as u8,
                    (row * 5 + seed * 29) as u8,
                    ((col ^ row) + seed * 7) as u8,
                    255,
                ]);
                let at = fb.pixel_offset + row as usize * fb.stride + col as usize * 4;
                fb.framebuffer.word(at).store(px, Ordering::Relaxed);
            }
        }
        for ty in y / fb.tile..(y + h).div_ceil(fb.tile) {
            for tx in x / fb.tile..(x + w).div_ceil(fb.tile) {
                let t = (ty * fb.tiles_x + tx) as usize;
                fb.watch
                    .word64(WATCH_BITS + t / 64 * 8)
                    .fetch_or(1 << (t % 64), Ordering::Relaxed);
            }
        }
    }

    /// The region's pixels as a whole read copies them out, B,G,R,A rows of its width.
    fn screen(fb: &SharedFramebuffer, (x, y, w, h): (u32, u32, u32, u32)) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for row in y..y + h {
            for col in x..x + w {
                let at = fb.pixel_offset + row as usize * fb.stride + col as usize * 4;
                out.extend(
                    fb.framebuffer
                        .word(at)
                        .load(Ordering::Relaxed)
                        .to_le_bytes(),
                );
            }
        }
        out
    }

    /// The drawing before each frame of a run: none on the first, whose surfaces miss the whole
    /// screen, then rectangles of a few tiles, a row, the whole screen, and nothing at all.
    const DRAWS: [Option<(u32, u32, u32, u32)>; 10] = [
        None,
        Some((0, 0, 40, 20)),
        Some((60, 50, 30, 30)),
        None,
        Some((20, 30, 150, 10)),
        Some((0, 0, 192, 128)),
        Some((100, 70, 28, 26)),
        None,
        Some((33, 17, 5, 5)),
        Some((150, 90, 42, 38)),
    ];

    /// Planes converted in place frame after frame, as tiles are drawn and the pool's surfaces
    /// take turns, hold what converting the whole region a read copies gives, in libvpx's layout
    /// at either matrix.
    #[test]
    fn i420_planes_converted_in_place_match_a_converted_copy_across_the_pool() {
        let region = (16, 8, 160, 96);
        for bt601 in [false, true] {
            let mut grab = FramebufferGrab::new(fake(192, 128, 16), 3);
            let layout = PlaneLayout::I420 { bt601 };
            let mut pool: Vec<_> = (0..3).map(|_| HostPlanes::new(layout, 160, 96)).collect();
            for (n, drawn) in DRAWS.iter().enumerate() {
                if let Some(rect) = drawn {
                    draw(&grab.fb, *rect, n as u32);
                }
                let idx = n % 3;
                assert!(grab.convert(idx, &mut pool[idx], region, 3));
                let mut copy = Planes::new(160, 96, false, 8);
                copy.convert(&screen(&grab.fb, region), 160 * 4, false, false, bt601, 1)
                    .unwrap();
                let got = pool[idx].i420().unwrap();
                assert!(
                    got.y == copy.y && got.u == copy.u && got.v == copy.v,
                    "frame {n}, BT.601 {bt601}"
                );
            }
        }
    }

    /// A libvpx, software HEVC, or SVT-AV1 session handed the planes converted in place codes,
    /// packet for packet, the stream a session codes from the pixels a whole read copies, VP8,
    /// VP9, H.265, and AV1 alike, as tiles are drawn, the pool's surfaces take turns, and the
    /// blocks no tile was drawn into go to the encoder as constant, as the pipeline hands them
    /// over.
    #[test]
    fn a_session_codes_planes_converted_in_place_as_it_codes_a_copy() {
        use crate::CaptureSettings;
        use crate::encoders::FrameEncoder;
        use crate::encoders::codec::Codec;
        use crate::encoders::hevc::HevcEncoder;
        use crate::encoders::svtav1::SvtAv1Encoder;
        use crate::encoders::vpx::VpxEncoder;
        let region = (16, 8, 160, 96);
        let (w, h) = (160usize, 96usize);
        for codec in [Codec::Vp8, Codec::Vp9, Codec::H265, Codec::Av1] {
            let settings = CaptureSettings {
                width: w as i32,
                height: h as i32,
                target_fps: 30.0,
                codec,
                video_crf: 25,
                use_cpu: true,
                ..Default::default()
            };
            let open = || match codec {
                Codec::H265 => FrameEncoder::Hevc(HevcEncoder::new(&settings, false).unwrap()),
                Codec::Av1 => FrameEncoder::Av1(SvtAv1Encoder::new(&settings, false).unwrap()),
                _ => FrameEncoder::Vpx(VpxEncoder::new(&settings, codec, false).unwrap()),
            };
            let (mut copied, mut in_place) = (open(), open());
            let layout = in_place.host_planes().expect("the session takes planes");
            let mut grab = FramebufferGrab::new(fake(192, 128, 16), 3);
            let mut pool: Vec<_> = (0..3).map(|_| HostPlanes::new(layout, w, h)).collect();
            for (n, drawn) in DRAWS.iter().chain(&DRAWS).enumerate() {
                if let Some(rect) = drawn {
                    draw(&grab.fb, *rect, n as u32);
                }
                let idx = n % 3;
                assert!(grab.convert(idx, &mut pool[idx], region, 3));
                let changed = grab.changed(region);
                let constant: Vec<bool> = (0..h.div_ceil(16))
                    .flat_map(|by| (0..w.div_ceil(16)).map(move |bx| (bx as i32, by as i32)))
                    .map(|(bx, by)| {
                        !changed.iter().any(|r| {
                            r.loc.x < (bx + 1) * 16
                                && bx * 16 < r.loc.x + r.size.w
                                && r.loc.y < (by + 1) * 16
                                && by * 16 < r.loc.y + r.size.h
                        })
                    })
                    .collect();
                copied.constant_blocks(&constant);
                in_place.constant_blocks(&constant);
                let (frame, key) = (n as u64, n == 0);
                let a = copied
                    .encode_host(&screen(&grab.fb, region), w * 4, false, frame, 25, key)
                    .unwrap();
                let b = in_place
                    .encode_planes(pool[idx].i420().unwrap(), frame, 25, key)
                    .unwrap();
                assert!(
                    a == b,
                    "{codec:?} frame {n}: {} and {} bytes",
                    a.len(),
                    b.len()
                );
            }
        }
    }
}
