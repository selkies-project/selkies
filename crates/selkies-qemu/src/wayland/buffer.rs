// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Wayland shared-memory allocation, two-slot scanout caching, double-buffered inline frames,
//! and pixel conversion.
//!
//! A [`ScanoutMapPool`] never maps QEMU's framebuffer into this process. It retains the
//! descriptor, one `wl_shm_pool`, and at most two most-recently-used `wl_buffer` objects.
//! Alternating QEMU backing slots therefore reuse both the pool and buffers without per-frame
//! `mmap`, `munmap`, or Wayland object churn. The inline fallback keeps up to two `wl_shm`
//! buffers keyed by `wl_buffer.release` so writing a new frame never tears a buffer the
//! compositor is still encoding.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::Arc;
#[cfg(not(target_os = "linux"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::ftruncate;
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use wayland_client::QueueHandle;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;

use crate::event::{
    PIXMAN_A8B8G8R8, PIXMAN_A8R8G8B8, PIXMAN_B8G8R8A8, PIXMAN_B8G8R8X8, PIXMAN_R8G8B8A8,
    PIXMAN_R8G8B8X8, PIXMAN_X8B8G8R8, PIXMAN_X8R8G8B8, is_native_shm_format,
};
use crate::wayland::surface::WaylandState;

/// Per-buffer release flag updated by `wl_buffer::Event::Release`.
pub(crate) type BufferBusy = Arc<AtomicBool>;

/// Creates a fresh idle buffer flag.
pub(crate) fn new_buffer_busy() -> BufferBusy {
    Arc::new(AtomicBool::new(false))
}

/// An owned shared-memory mapping used only by inline frames and cursor sprites.
pub(crate) struct ShmMapping {
    fd: OwnedFd,
    pointer: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is owned by this value and mutable slices require `&mut self`.
unsafe impl Send for ShmMapping {}

impl ShmMapping {
    pub(crate) fn new(len: usize) -> Result<Self, String> {
        if len == 0 || len > usize::try_from(i32::MAX).unwrap_or(usize::MAX) {
            return Err(format!("invalid shared-memory mapping length {len}"));
        }
        let fd = create_shm_fd()?;
        let len_u64 = u64::try_from(len).map_err(|_| "mapping length overflow".to_owned())?;
        ftruncate(&fd, len_u64).map_err(|error| format!("size shared memory: {error}"))?;
        // SAFETY: `fd` is valid and sized to `len`; the returned mapping is owned and unmapped in
        // `Drop`, with no accessor escaping the lifetime of `self`.
        let pointer = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|error| format!("map shared memory: {error}"))?;
        let pointer = NonNull::new(pointer.cast::<u8>())
            .ok_or_else(|| "shared-memory mapping returned a null pointer".to_owned())?;
        Ok(Self { fd, pointer, len })
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `pointer` addresses `len` readable bytes owned by `self`.
        unsafe { std::slice::from_raw_parts(self.pointer.as_ptr(), self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `pointer` addresses `len` writable bytes owned by `self`, and `&mut self`
        // guarantees that no second mutable slice is produced.
        unsafe { std::slice::from_raw_parts_mut(self.pointer.as_ptr(), self.len) }
    }

    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // SAFETY: `pointer` and `len` are exactly those returned by `mmap` in `new`.
        let _ = unsafe { munmap(self.pointer.as_ptr().cast(), self.len) };
    }
}

#[cfg(target_os = "linux")]
fn create_shm_fd() -> Result<OwnedFd, String> {
    rustix::fs::memfd_create("selkies-qemu", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|error| format!("create shared memory: {error}"))
}

#[cfg(not(target_os = "linux"))]
fn create_shm_fd() -> Result<OwnedFd, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("selkies-qemu-{}-{sequence}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| format!("create shared-memory file: {error}"))?;
    std::fs::remove_file(&path).map_err(|error| format!("unlink shared-memory file: {error}"))?;
    Ok(file.into())
}

/// A reusable inline buffer and the writable mapping behind it.
pub(crate) struct InlineShmBuffer {
    pub(crate) mapping: ShmMapping,
    pub(crate) pool: WlShmPool,
    pub(crate) buffer: WlBuffer,
    pub(crate) busy: BufferBusy,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: u32,
    pub(crate) format: wl_shm::Format,
}

impl InlineShmBuffer {
    pub(crate) fn allocate(
        shm: &WlShm,
        width: u32,
        height: u32,
        format: wl_shm::Format,
        queue: &QueueHandle<WaylandState>,
    ) -> Result<Self, String> {
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| "inline stride overflow".to_owned())?;
        let length = usize::try_from(stride)
            .ok()
            .and_then(|s| usize::try_from(height).ok().and_then(|h| s.checked_mul(h)))
            .ok_or_else(|| "inline buffer length overflow".to_owned())?;
        let mapping = ShmMapping::new(length)?;
        let pool = shm.create_pool(mapping.as_fd(), length as i32, queue, ());
        let busy = new_buffer_busy();
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            queue,
            Arc::clone(&busy),
        );
        Ok(Self {
            mapping,
            pool,
            buffer,
            busy,
            width,
            height,
            stride,
            format,
        })
    }

    pub(crate) fn matches(&self, width: u32, height: u32, format: wl_shm::Format) -> bool {
        self.width == width && self.height == height && self.format == format
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub(crate) fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// Double-buffered inline shared-memory swapchain.
///
/// Allocates a second buffer on demand when the front buffer is still held by the compositor
/// (`busy == true`), preventing in-place tearing against asynchronous encoders.
pub(crate) struct InlineShmPair {
    front: InlineShmBuffer,
    back: Option<InlineShmBuffer>,
    /// One unsubmitted picture while both buffers are in use. A resize drops it with the pair.
    pending: Vec<u8>,
}

impl InlineShmPair {
    pub(crate) fn new(front: InlineShmBuffer) -> Self {
        Self {
            front,
            back: None,
            pending: Vec::new(),
        }
    }

    pub(crate) fn matches(&self, width: u32, height: u32, format: wl_shm::Format) -> bool {
        self.front.matches(width, height, format)
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.front.width, self.front.height)
    }

    pub(crate) fn front_buffer(&self) -> (&WlBuffer, &BufferBusy) {
        (&self.front.buffer, &self.front.busy)
    }

    /// Draws into an idle slot, or into one private picture until a slot is released.
    /// A partial change needs the rest of the previous picture when changing slots.
    pub(crate) fn writable(
        &mut self,
        shm: Option<&WlShm>,
        queue: &QueueHandle<WaylandState>,
        partial: bool,
    ) -> &mut [u8] {
        if self.is_pending() {
            return &mut self.pending;
        }
        if !self.front.is_busy() {
            return self.front.mapping.as_mut_slice();
        }
        if self.back.is_none()
            && let Some(shm) = shm
        {
            self.back = InlineShmBuffer::allocate(
                shm,
                self.front.width,
                self.front.height,
                self.front.format,
                queue,
            )
            .ok();
        }
        if let Some(back) = self.back.as_mut()
            && !back.is_busy()
        {
            if partial {
                back.mapping
                    .as_mut_slice()
                    .copy_from_slice(self.front.mapping.as_slice());
            }
            std::mem::swap(&mut self.front, back);
            return self.front.mapping.as_mut_slice();
        }
        if partial {
            self.pending
                .extend_from_slice(self.front.mapping.as_slice());
        } else {
            self.pending.resize(self.front.mapping.as_slice().len(), 0);
        }
        &mut self.pending
    }

    pub(crate) fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The guest might never draw again. Present its last picture on the first release
    /// from this pair, even when the compositor releases the newer buffer first.
    pub(crate) fn resume_on(&mut self, released: &WlBuffer) -> bool {
        if !self.is_pending() {
            return false;
        }
        if &self.front.buffer != released {
            let Some(back) = self.back.as_mut().filter(|b| &b.buffer == released) else {
                return false;
            };
            std::mem::swap(&mut self.front, back);
        }
        self.front
            .mapping
            .as_mut_slice()
            .copy_from_slice(&self.pending);
        self.pending.clear();
        true
    }

    pub(crate) fn destroy(self) {
        self.front.destroy();
        if let Some(back) = self.back {
            back.destroy();
        }
    }
}

/// Geometry and format identifying one buffer within a shared pool.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScanoutBufferKey {
    pub(crate) offset: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) stride: i32,
    pub(crate) format: wl_shm::Format,
}

struct CachedScanoutBuffer {
    key: ScanoutBufferKey,
    buffer: WlBuffer,
    busy: BufferBusy,
}

/// One QEMU backing file and its two most recently used Wayland buffers.
pub(crate) struct ScanoutMapPool {
    _fd: OwnedFd,
    pub(crate) backing_id: (u64, u64),
    pool: WlShmPool,
    pool_size: i32,
    buffers: Vec<CachedScanoutBuffer>,
    #[cfg(test)]
    buffers_created: usize,
}

impl ScanoutMapPool {
    pub(crate) fn new(
        fd: OwnedFd,
        backing_id: (u64, u64),
        pool: WlShmPool,
        pool_size: i32,
    ) -> Self {
        Self {
            _fd: fd,
            backing_id,
            pool,
            pool_size,
            buffers: Vec::with_capacity(2),
            #[cfg(test)]
            buffers_created: 0,
        }
    }

    pub(crate) fn buffer_for(
        &mut self,
        key: ScanoutBufferKey,
        pool_size: i32,
        queue: &QueueHandle<WaylandState>,
    ) -> (WlBuffer, BufferBusy) {
        if let Some(index) = self.buffers.iter().position(|cached| cached.key == key) {
            let cached = self.buffers.remove(index);
            let buffer = cached.buffer.clone();
            let busy = Arc::clone(&cached.busy);
            self.buffers.push(cached);
            return (buffer, busy);
        }
        if pool_size > self.pool_size {
            self.pool.resize(pool_size);
            self.pool_size = pool_size;
        }
        if self.buffers.len() == 2 {
            let oldest = self.buffers.remove(0);
            oldest.buffer.destroy();
        }
        let busy = new_buffer_busy();
        let buffer = self.pool.create_buffer(
            key.offset,
            key.width,
            key.height,
            key.stride,
            key.format,
            queue,
            Arc::clone(&busy),
        );
        self.buffers.push(CachedScanoutBuffer {
            key,
            buffer: buffer.clone(),
            busy: Arc::clone(&busy),
        });
        #[cfg(test)]
        {
            self.buffers_created += 1;
        }
        (buffer, busy)
    }

    pub(crate) fn destroy(self) {
        for cached in self.buffers {
            cached.buffer.destroy();
        }
        self.pool.destroy();
    }
}

/// Computes the `wl_shm_pool` size covering the final scanout row.
pub(crate) fn pool_size(offset: u32, height: u32, stride: u32) -> Option<i32> {
    let size = offset.checked_add(height.checked_mul(stride)?)?;
    i32::try_from(size).ok()
}

/// Maps a native QEMU pixman format directly to its identical `wl_shm` format.
pub(crate) fn native_wl_format(format: u32) -> Option<wl_shm::Format> {
    match format {
        PIXMAN_X8R8G8B8 => Some(wl_shm::Format::Xrgb8888),
        PIXMAN_A8R8G8B8 => Some(wl_shm::Format::Argb8888),
        _ => None,
    }
}

/// Chooses the inline destination format, preserving alpha only where QEMU supplies it.
pub(crate) fn inline_wl_format(format: u32) -> Option<wl_shm::Format> {
    match format {
        PIXMAN_A8R8G8B8 | PIXMAN_A8B8G8R8 | PIXMAN_B8G8R8A8 | PIXMAN_R8G8B8A8 => {
            Some(wl_shm::Format::Argb8888)
        }
        PIXMAN_X8R8G8B8 | PIXMAN_X8B8G8R8 | PIXMAN_B8G8R8X8 | PIXMAN_R8G8B8X8 => {
            Some(wl_shm::Format::Xrgb8888)
        }
        _ => None,
    }
}

/// Clamps a damage rectangle to a buffer, rejecting empty and inverted regions.
pub(crate) fn clamp_damage(
    damage: (i32, i32, i32, i32),
    width: u32,
    height: u32,
) -> Option<(i32, i32, i32, i32)> {
    let (x, y, w, h) = damage;
    if w <= 0 || h <= 0 {
        return None;
    }
    let max_x = i32::try_from(width).ok()?;
    let max_y = i32::try_from(height).ok()?;
    let x0 = x.clamp(0, max_x);
    let y0 = y.clamp(0, max_y);
    let x1 = x.saturating_add(w).clamp(0, max_x);
    let y1 = y.saturating_add(h).clamp(0, max_y);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// Copies or swizzles 32-bit pixman rows into native Wayland XRGB/ARGB memory.
#[expect(
    clippy::too_many_arguments,
    reason = "clipped inline updates need independent source and destination geometry"
)]
pub(crate) fn blit_rows(
    format: u32,
    source: &[u8],
    source_stride: usize,
    destination: &mut [u8],
    destination_stride: usize,
    destination_x: usize,
    destination_y: usize,
    width: usize,
    height: usize,
) {
    let row_bytes = width.saturating_mul(4);
    if row_bytes == 0 {
        return;
    }
    for row in 0..height {
        let source_offset = row.saturating_mul(source_stride);
        let destination_offset = destination_y
            .saturating_add(row)
            .saturating_mul(destination_stride)
            .saturating_add(destination_x.saturating_mul(4));
        let (Some(source_end), Some(destination_end)) = (
            source_offset.checked_add(row_bytes),
            destination_offset.checked_add(row_bytes),
        ) else {
            break;
        };
        let (Some(source_row), Some(destination_row)) = (
            source.get(source_offset..source_end),
            destination.get_mut(destination_offset..destination_end),
        ) else {
            break;
        };
        if is_native_shm_format(format) {
            destination_row.copy_from_slice(source_row);
        } else {
            swizzle_row(format, source_row, destination_row);
        }
    }
}

fn swizzle_row(format: u32, source: &[u8], destination: &mut [u8]) {
    for (source, destination) in source
        .as_chunks::<4>()
        .0
        .iter()
        .zip(destination.as_chunks_mut::<4>().0.iter_mut())
    {
        let [first, second, third, fourth] = *source;
        *destination = match format {
            PIXMAN_X8B8G8R8 => [third, second, first, 0xff],
            PIXMAN_A8B8G8R8 => [third, second, first, fourth],
            PIXMAN_B8G8R8X8 => [fourth, third, second, 0xff],
            PIXMAN_B8G8R8A8 => [fourth, third, second, first],
            PIXMAN_R8G8B8X8 => [second, third, fourth, 0xff],
            PIXMAN_R8G8B8A8 => [second, third, fourth, first],
            _ => *source,
        };
    }
}

/// Writes QEMU's ARGB cursor pixels as Wayland's premultiplied ARGB. QEMU passes on what the
/// guest gave it without saying whether the alpha is multiplied in, as a Linux guest's cursor
/// plane has it. Where a color exceeds its alpha it cannot be.
pub(crate) fn premultiply_cursor(source: &[u8], destination: &mut [u8]) {
    let straight = source
        .as_chunks::<4>()
        .0
        .iter()
        .any(|[blue, green, red, alpha]| blue.max(green).max(red) > alpha);
    for (source, destination) in source
        .as_chunks::<4>()
        .0
        .iter()
        .zip(destination.as_chunks_mut::<4>().0.iter_mut())
    {
        let alpha = u16::from(source[3]);
        match alpha {
            255 => destination.copy_from_slice(source),
            _ if !straight => destination.copy_from_slice(source),
            0 => destination.copy_from_slice(&[0, 0, 0, 0]),
            _ => {
                destination[0] = ((u16::from(source[0]) * alpha + 127) / 255) as u8;
                destination[1] = ((u16::from(source[1]) * alpha + 127) / 255) as u8;
                destination[2] = ((u16::from(source[2]) * alpha + 127) / 255) as u8;
                destination[3] = source[3];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_formats_map_without_a_copy_and_others_use_inline() {
        assert_eq!(
            native_wl_format(PIXMAN_X8R8G8B8),
            Some(wl_shm::Format::Xrgb8888)
        );
        assert_eq!(
            native_wl_format(PIXMAN_A8R8G8B8),
            Some(wl_shm::Format::Argb8888)
        );
        assert_eq!(native_wl_format(PIXMAN_B8G8R8X8), None);
        assert_eq!(
            inline_wl_format(PIXMAN_B8G8R8X8),
            Some(wl_shm::Format::Xrgb8888)
        );
        assert_eq!(
            inline_wl_format(PIXMAN_R8G8B8A8),
            Some(wl_shm::Format::Argb8888)
        );
    }

    #[test]
    fn pool_sizes_and_damage_are_bounds_checked() {
        assert_eq!(pool_size(4096, 32, 256), Some(12_288));
        assert_eq!(pool_size(u32::MAX, 2, 4), None);
        assert_eq!(clamp_damage((-4, -2, 8, 8), 64, 32), Some((0, 0, 4, 6)));
        assert_eq!(clamp_damage((60, 28, 16, 12), 64, 32), Some((60, 28, 4, 4)));
        assert_eq!(clamp_damage((64, 0, 1, 1), 64, 32), None);
        assert_eq!(clamp_damage((0, 0, 0, 1), 64, 32), None);
    }

    /// One pixel of red 1, green 2, blue 3, and alpha 4, as pixman's `PIXMAN_FORMAT` codes each
    /// order of the channels and lays it out in memory.
    #[test]
    fn every_order_of_the_channels_arrives_in_its_own_colors() {
        let code = |order: u32, alpha: u32| 32 << 24 | order << 16 | alpha << 12 | 0x888;
        for (order, pixel) in [
            (2, [3, 2, 1, 4]), // ARGB
            (3, [1, 2, 3, 4]), // ABGR
            (8, [4, 1, 2, 3]), // BGRA
            (9, [4, 3, 2, 1]), // RGBA
        ] {
            for (alpha, wl_format) in [(0, wl_shm::Format::Xrgb8888), (8, wl_shm::Format::Argb8888)]
            {
                let format = code(order, alpha);
                assert!(crate::event::is_supported_inline_format(format));
                assert_eq!(inline_wl_format(format), Some(wl_format), "{format:#x}");
                let mut destination = [0_u8; 8];
                blit_rows(format, &pixel, 4, &mut destination, 8, 1, 0, 1, 1);
                assert_eq!(destination[4..7], [3, 2, 1], "{format:#x}");
                if alpha > 0 {
                    assert_eq!(destination[7], 4, "{format:#x}");
                }
            }
        }
    }

    #[test]
    fn cursor_pixels_are_premultiplied() {
        let source = [
            0xff, 0xff, 0xff, 0, 0, 0, 0xff, 0x80, 0xaa, 0xbb, 0xcc, 0xff,
        ];
        let mut destination = [0_u8; 12];
        premultiply_cursor(&source, &mut destination);
        assert_eq!(
            destination,
            [0, 0, 0, 0, 0, 0, 128, 128, 0xaa, 0xbb, 0xcc, 0xff]
        );
    }

    #[test]
    fn a_cursor_the_guest_premultiplied_keeps_its_pixels() {
        // A white edge at half and at a quarter, as a Linux guest's cursor plane takes it.
        let source = [128, 128, 128, 128, 64, 64, 64, 64, 255, 255, 255, 255];
        let mut destination = [0_u8; 12];
        premultiply_cursor(&source, &mut destination);
        assert_eq!(destination, source);
    }

    #[test]
    fn inline_mapping_roundtrips_pixels() {
        let mut mapping = ShmMapping::new(16).unwrap();
        mapping.as_mut_slice()[4..8].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(&mapping.as_mut_slice()[4..8], &[1, 2, 3, 4]);
    }

    #[test]
    fn scanout_pool_reuses_two_buffers_across_slot_flips() {
        use wayland_client::Proxy;

        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = wayland_client::Connection::from_socket(stream).unwrap();
        let queue = connection.new_event_queue::<WaylandState>();
        let handle = queue.handle();
        let pool = WlShmPool::inert(connection.backend().downgrade());
        let mut cached =
            ScanoutMapPool::new(tempfile::tempfile().unwrap().into(), (1, 2), pool, 12_288);
        let key = |offset| ScanoutBufferKey {
            offset,
            width: 64,
            height: 32,
            stride: 256,
            format: wl_shm::Format::Xrgb8888,
        };
        let (first_buf, _) = cached.buffer_for(key(4096), 12_288, &handle);
        let first = first_buf.id();
        let (second_buf, _) = cached.buffer_for(key(8192), 12_288, &handle);
        let second = second_buf.id();
        for frame in 0..500_u32 {
            let offset = if frame % 2 == 0 { 8192 } else { 4096 };
            let (buffer, _) = cached.buffer_for(key(offset), 12_288, &handle);
            let expected = if offset == 4096 {
                first.clone()
            } else {
                second.clone()
            };
            assert_eq!(buffer.id(), expected);
        }
        assert_eq!(cached.buffers.len(), 2);
        assert_eq!(cached.buffers_created, 2);
        assert_eq!(cached.pool_size, 12_288);

        cached.buffer_for(
            ScanoutBufferKey {
                width: 32,
                ..key(4096)
            },
            12_288,
            &handle,
        );
        assert_eq!(cached.buffers.len(), 2);
        assert_eq!(cached.buffers_created, 3);
    }
}
