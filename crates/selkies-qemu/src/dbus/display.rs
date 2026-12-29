// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Client-side display listener interfaces and strict scanout validation.
//!
//! Shared-memory descriptors become `wl_shm` pool inputs without an intermediate mapping or copy.
//! Invalid dimensions, strides, descriptor bounds, plane counts, and inline lengths are rejected
//! before a `DisplayEvent` can reach Wayland. In particular, a failed `ScanoutMap` returns
//! `org.qemu.Display1.Error.Failed`, which makes QEMU fall back to `Scanout`.

use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rustix::fs::{SeekFrom, seek};

use crate::event::{
    DisplayEvent, DisplaySender, MAX_DISPLAY_SIDE, is_native_shm_format,
    is_supported_inline_format, scanout_left_bytes,
};

/// `org.qemu.Display1.Listener` object path on the callback connection.
pub const LISTENER_PATH: &str = "/org/qemu/Display1/Listener";
/// `org.qemu.Display1.Listener.Unix.Map` interface name.
pub const MAP_INTERFACE: &str = "org.qemu.Display1.Listener.Unix.Map";
/// `org.qemu.Display1.Listener.Unix.ScanoutDMABUF2` interface name.
pub const DMABUF2_INTERFACE: &str = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2";

/// Guest geometry and input capabilities shared between listener callbacks and the input task.
///
/// Indexed by logical Wayland console slot (`0` or `1`), while [`Self::qemu_id`] records the
/// underlying QEMU `Console_<id>` number (which may skip non-graphic text consoles).
#[derive(Debug)]
pub struct ConsoleState {
    qemu_ids: [AtomicU32; 2],
    widths: [AtomicU32; 2],
    heights: [AtomicU32; 2],
    absolute: [AtomicBool; 2],
    keyboard: [AtomicBool; 2],
    multitouch: [AtomicBool; 2],
    ui_info: [AtomicBool; 2],
    caps_lock: [AtomicBool; 2],
}

impl Default for ConsoleState {
    fn default() -> Self {
        Self {
            qemu_ids: [AtomicU32::new(0), AtomicU32::new(1)],
            widths: [AtomicU32::new(0), AtomicU32::new(0)],
            heights: [AtomicU32::new(0), AtomicU32::new(0)],
            absolute: [AtomicBool::new(true), AtomicBool::new(true)],
            keyboard: [AtomicBool::new(true), AtomicBool::new(false)],
            multitouch: [AtomicBool::new(false), AtomicBool::new(false)],
            ui_info: [AtomicBool::new(false), AtomicBool::new(false)],
            caps_lock: [AtomicBool::new(false), AtomicBool::new(false)],
        }
    }
}

impl ConsoleState {
    /// Associates logical slot `console` (`0` or `1`) with QEMU's `Console_<qemu_id>`.
    pub fn set_qemu_id(&self, console: u32, qemu_id: u32) {
        if let Some(slot) = slot(console) {
            self.qemu_ids[slot].store(qemu_id, Ordering::Release);
        }
    }

    /// QEMU's `Console_<id>` number for logical slot `console`.
    pub fn qemu_id(&self, console: u32) -> u32 {
        slot(console).map_or(console, |slot| self.qemu_ids[slot].load(Ordering::Acquire))
    }

    /// Finds the logical slot (`0` or `1`) for a QEMU `Console_<qemu_id>`.
    pub fn slot_for_qemu_id(&self, qemu_id: u32) -> Option<u32> {
        (0..2_u32).find(|&console| self.qemu_id(console) == qemu_id)
    }

    /// Records a valid scanout size for pointer and touch scaling.
    pub fn set_size(&self, console: u32, width: u32, height: u32) {
        if let Some(slot) = slot(console) {
            self.widths[slot].store(width, Ordering::Release);
            self.heights[slot].store(height, Ordering::Release);
        }
    }

    /// Current `(width, height)`, or `(0, 0)` before the first scanout.
    pub fn size(&self, console: u32) -> (u32, u32) {
        slot(console).map_or((0, 0), |slot| {
            (
                self.widths[slot].load(Ordering::Acquire),
                self.heights[slot].load(Ordering::Acquire),
            )
        })
    }

    /// Records QEMU's `Mouse.IsAbsolute` property.
    pub fn set_absolute(&self, console: u32, absolute: bool) {
        if let Some(slot) = slot(console) {
            self.absolute[slot].store(absolute, Ordering::Release);
        }
    }

    /// Whether pointer input uses `SetAbsPosition` (true) or `RelMotion` (false).
    pub fn is_absolute(&self, console: u32) -> bool {
        slot(console).is_none_or(|slot| self.absolute[slot].load(Ordering::Acquire))
    }

    /// Records whether an attached console exports `org.qemu.Display1.Keyboard`.
    pub fn set_keyboard(&self, console: u32, available: bool) {
        if let Some(slot) = slot(console) {
            self.keyboard[slot].store(available, Ordering::Release);
        }
    }

    /// Whether keys can be delivered directly to this console.
    pub fn has_keyboard(&self, console: u32) -> bool {
        slot(console).is_some_and(|slot| self.keyboard[slot].load(Ordering::Acquire))
    }

    /// Records whether an attached console exports `org.qemu.Display1.MultiTouch`.
    pub fn set_multitouch(&self, console: u32, available: bool) {
        if let Some(slot) = slot(console) {
            self.multitouch[slot].store(available, Ordering::Release);
        }
    }

    /// Records whether an attached console exports `org.qemu.Display1.UIInfo`.
    pub fn set_ui_info(&self, console: u32, available: bool) {
        if let Some(slot) = slot(console) {
            self.ui_info[slot].store(available, Ordering::Release);
        }
    }

    /// Whether the console takes its screen's refresh rate, which `SetUIInfo` has no room for.
    pub fn has_ui_info(&self, console: u32) -> bool {
        slot(console).is_some_and(|slot| self.ui_info[slot].load(Ordering::Acquire))
    }

    /// Records whether the guest's Caps Lock light is on, from `Keyboard.Modifiers`.
    pub fn set_caps_lock(&self, console: u32, on: bool) {
        if let Some(slot) = slot(console) {
            self.caps_lock[slot].store(on, Ordering::Release);
        }
    }

    /// Whether the guest last reported Caps Lock on, with no Caps Lock key sent since.
    pub fn caps_lock(&self, console: u32) -> bool {
        slot(console).is_some_and(|slot| self.caps_lock[slot].load(Ordering::Acquire))
    }

    /// Whether multi-touch events can be delivered to this console.
    pub fn has_multitouch(&self, console: u32) -> bool {
        slot(console).is_some_and(|slot| self.multitouch[slot].load(Ordering::Acquire))
    }
}

fn slot(console: u32) -> Option<usize> {
    usize::try_from(console).ok().filter(|slot| *slot < 2)
}

/// A listener method failure, encoded in QEMU's own error namespace.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.qemu.Display1.Error")]
pub enum ListenerError {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The peer supplied an invalid or currently undeliverable scanout.
    Failed(String),
}

impl ListenerError {
    fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

/// The base display listener, including inline, legacy DMA-BUF, and cursor methods.
pub struct DisplayListener {
    console: u32,
    sender: DisplaySender,
    state: Arc<ConsoleState>,
    interfaces: Vec<String>,
}

impl DisplayListener {
    /// Creates a listener for `console`, advertising the enabled zero-copy extension interfaces.
    pub fn new(
        console: u32,
        sender: DisplaySender,
        state: Arc<ConsoleState>,
        shared_map: bool,
        dmabuf: bool,
    ) -> Self {
        let mut interfaces = Vec::with_capacity(2);
        if shared_map {
            interfaces.push(MAP_INTERFACE.to_owned());
        }
        if dmabuf {
            interfaces.push(DMABUF2_INTERFACE.to_owned());
        }
        Self {
            console,
            sender,
            state,
            interfaces,
        }
    }
}

/// The pixels of an inline `Scanout`, `Update`, or `CursorDefine`, decoded as one byte buffer.
///
/// A `Vec<u8>` parameter goes through serde's sequence path, which zvariant decodes one element
/// at a time, growing the vector as it goes: tens of milliseconds for a full-screen frame, on the
/// thread that serves the listener. Asking the deserializer for a byte buffer takes zvariant's bulk
/// path for `ay`, one copy. The D-Bus signature stays `ay`, so QEMU sees the same interface.
struct Pixels(Vec<u8>);

impl zbus::zvariant::Type for Pixels {
    const SIGNATURE: &'static zbus::Signature = <Vec<u8> as zbus::zvariant::Type>::SIGNATURE;
}

impl<'de> serde::Deserialize<'de> for Pixels {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Takes the buffer zvariant hands over, owned or borrowed from the message.
        struct Bytes;
        impl serde::de::Visitor<'_> for Bytes {
            type Value = Pixels;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a byte array")
            }
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Pixels, E> {
                Ok(Pixels(v.to_vec()))
            }
            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Pixels, E> {
                Ok(Pixels(v))
            }
        }
        deserializer.deserialize_byte_buf(Bytes)
    }
}

#[zbus::interface(name = "org.qemu.Display1.Listener", spawn = false)]
impl DisplayListener {
    fn scanout(
        &self,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        data: Pixels,
    ) -> Result<(), ListenerError> {
        let event = inline_scanout(self.console, width, height, stride, pixman_format, data.0)
            .map_err(ListenerError::failed)?;
        self.send(event)?;
        self.state.set_size(self.console, width, height);
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU's Listener.Update signature is fixed"
    )]
    async fn update(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        pixman_format: u32,
        data: Pixels,
    ) -> Result<(), ListenerError> {
        let event = inline_update(
            self.console,
            (x, y, width, height),
            stride,
            pixman_format,
            data.0,
        )
        .map_err(ListenerError::failed)?;
        if self.sender.push_waiting(event).await {
            Ok(())
        } else {
            Err(ListenerError::failed("the display session ended"))
        }
    }

    #[zbus(name = "ScanoutDMABUF")]
    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU's Listener.ScanoutDMABUF signature is fixed"
    )]
    fn scanout_dmabuf(
        &self,
        dmabuf: zbus::OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    ) -> Result<(), ListenerError> {
        validate_dimensions(width, height).map_err(ListenerError::failed)?;
        if stride == 0 {
            return Err(ListenerError::failed("DMA-BUF stride is zero"));
        }
        let fds = vec![OwnedFd::from(dmabuf)];
        validate_planes(&fds, &[0], &[stride], height).map_err(ListenerError::failed)?;
        let event = DisplayEvent::ScanoutDmabuf {
            console: self.console,
            fds,
            offsets: vec![0],
            strides: vec![stride],
            x: 0,
            y: 0,
            width,
            height,
            backing_width: width,
            backing_height: height,
            fourcc,
            modifier,
            y0_top,
        };
        self.send(event)?;
        self.state.set_size(self.console, width, height);
        Ok(())
    }

    #[zbus(name = "UpdateDMABUF")]
    fn update_dmabuf(&self, x: i32, y: i32, width: i32, height: i32) {
        self.push(DisplayEvent::UpdateDmabuf {
            console: self.console,
            damage: (x, y, width, height),
        });
    }

    fn disable(&self) {
        self.push(DisplayEvent::Disable {
            console: self.console,
        });
    }

    fn mouse_set(&self, _x: i32, _y: i32, on: i32) {
        self.push(DisplayEvent::CursorVisible {
            console: self.console,
            visible: on != 0,
        });
    }

    fn cursor_define(
        &self,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: Pixels,
    ) -> Result<(), ListenerError> {
        let Pixels(data) = data;
        validate_cursor(width, height, &data).map_err(ListenerError::failed)?;
        self.send(DisplayEvent::CursorDefine {
            console: self.console,
            width,
            height,
            hot_x,
            hot_y,
            data,
        })
    }

    #[zbus(property, name = "Interfaces")]
    fn interfaces(&self) -> Vec<String> {
        self.interfaces.clone()
    }
}

impl DisplayListener {
    fn send(&self, event: DisplayEvent) -> Result<(), ListenerError> {
        if self.sender.push(event) {
            Ok(())
        } else {
            Err(ListenerError::failed("display queue is full"))
        }
    }

    fn push(&self, event: DisplayEvent) {
        let _ = self.sender.push(event);
    }
}

/// The zero-copy shared-memory listener extension.
pub struct MapListener {
    console: u32,
    sender: DisplaySender,
    state: Arc<ConsoleState>,
}

impl MapListener {
    /// Creates a shared-memory listener for `console`.
    pub fn new(console: u32, sender: DisplaySender, state: Arc<ConsoleState>) -> Self {
        Self {
            console,
            sender,
            state,
        }
    }
}

#[zbus::interface(name = "org.qemu.Display1.Listener.Unix.Map", spawn = false)]
impl MapListener {
    fn scanout_map(
        &self,
        handle: zbus::OwnedFd,
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
    ) -> Result<(), ListenerError> {
        let event = shared_scanout(
            self.console,
            OwnedFd::from(handle),
            offset,
            width,
            height,
            stride,
            pixman_format,
        )
        .map_err(ListenerError::failed)?;
        if self.sender.push(event) {
            self.state.set_size(self.console, width, height);
            Ok(())
        } else {
            Err(ListenerError::failed("display queue is full"))
        }
    }

    fn update_map(&self, x: i32, y: i32, width: i32, height: i32) {
        let _ = self.sender.push(DisplayEvent::UpdateMap {
            console: self.console,
            damage: (x, y, width, height),
        });
    }
}

/// The multi-plane zero-copy DMA-BUF listener extension.
pub struct Dmabuf2Listener {
    console: u32,
    sender: DisplaySender,
    state: Arc<ConsoleState>,
}

impl Dmabuf2Listener {
    /// Creates a multi-plane DMA-BUF listener for `console`.
    pub fn new(console: u32, sender: DisplaySender, state: Arc<ConsoleState>) -> Self {
        Self {
            console,
            sender,
            state,
        }
    }
}

#[zbus::interface(name = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2", spawn = false)]
impl Dmabuf2Listener {
    #[zbus(name = "ScanoutDMABUF2")]
    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU's ScanoutDMABUF2 signature is fixed"
    )]
    fn scanout_dmabuf2(
        &self,
        dmabuf: Vec<zbus::OwnedFd>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        backing_width: u32,
        backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) -> Result<(), ListenerError> {
        let planes = usize::try_from(num_planes)
            .map_err(|_| ListenerError::failed("plane count overflow"))?;
        validate_dimensions(width, height).map_err(ListenerError::failed)?;
        validate_dimensions(backing_width, backing_height).map_err(ListenerError::failed)?;
        if planes == 0
            || planes > 4
            || dmabuf.len() != planes
            || offset.len() != planes
            || stride.len() != planes
        {
            return Err(ListenerError::failed(format!(
                "DMA-BUF plane mismatch: planes={planes}, fds={}, offsets={}, strides={}",
                dmabuf.len(),
                offset.len(),
                stride.len()
            )));
        }
        if stride.contains(&0) {
            return Err(ListenerError::failed("DMA-BUF plane stride is zero"));
        }
        let right = x
            .checked_add(width)
            .ok_or_else(|| ListenerError::failed("DMA-BUF x overflow"))?;
        let bottom = y
            .checked_add(height)
            .ok_or_else(|| ListenerError::failed("DMA-BUF y overflow"))?;
        if right > backing_width || bottom > backing_height {
            return Err(ListenerError::failed(format!(
                "DMA-BUF crop {x},{y} {width}x{height} exceeds backing {backing_width}x{backing_height}"
            )));
        }
        let fds: Vec<_> = dmabuf.into_iter().map(OwnedFd::from).collect();
        validate_planes(&fds, &offset, &stride, backing_height).map_err(ListenerError::failed)?;
        if self.sender.push(DisplayEvent::ScanoutDmabuf {
            console: self.console,
            fds,
            offsets: offset,
            strides: stride,
            x,
            y,
            width,
            height,
            backing_width,
            backing_height,
            fourcc,
            modifier,
            y0_top,
        }) {
            self.state.set_size(self.console, width, height);
            Ok(())
        } else {
            Err(ListenerError::failed("display queue is full"))
        }
    }
}

/// Validates a shared descriptor and returns its zero-copy display event.
pub fn shared_scanout(
    console: u32,
    fd: OwnedFd,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
) -> Result<DisplayEvent, String> {
    validate_dimensions(width, height)?;
    validate_stride(width, stride)?;
    if !is_native_shm_format(format) {
        return Err(format!(
            "pixman format {format:#x} has no zero-copy wl_shm equivalent"
        ));
    }
    let file = std::fs::File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|error| format!("fstat scanout: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err("scanout descriptor is not a regular file".to_owned());
    }
    // A console may show part of a framebuffer that holds more: two screens side by side start
    // within a row. Its rows must not run into the next ones, and the last of them ends with the
    // framebuffer's own row. Refused, QEMU sends the pixels inline instead, and reads the whole
    // last row from the offset on, past the framebuffer's end.
    let left = scanout_left_bytes(offset, width, stride);
    if u64::from(left) + u64::from(width) * 4 > u64::from(stride) || !offset.is_multiple_of(4) {
        return Err(format!(
            "{width} pixels at offset {offset} do not fit rows of {stride} bytes"
        ));
    }
    let end = u64::from(offset - left) + u64::from(height) * u64::from(stride);
    if end > metadata.len() || end > u64::try_from(i32::MAX).expect("positive i32 fits u64") {
        return Err(format!(
            "scanout needs {end} bytes, backing has {}",
            metadata.len()
        ));
    }
    Ok(DisplayEvent::ScanoutMap {
        console,
        fd: file.into(),
        backing_id: (metadata.dev(), metadata.ino()),
        offset,
        width,
        height,
        stride,
        format,
        damage: None,
    })
}

/// Validates an inline full-frame scanout.
pub fn inline_scanout(
    console: u32,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    data: Vec<u8>,
) -> Result<DisplayEvent, String> {
    validate_dimensions(width, height)?;
    validate_inline(width, height, stride, format, &data)?;
    Ok(DisplayEvent::ScanoutInline {
        console,
        width,
        height,
        stride,
        format,
        data,
    })
}

/// Validates an inline damage rectangle and its tightly described rows.
pub fn inline_update(
    console: u32,
    damage: (i32, i32, i32, i32),
    stride: u32,
    format: u32,
    data: Vec<u8>,
) -> Result<DisplayEvent, String> {
    let (_, _, width, height) = damage;
    if width <= 0 || height <= 0 {
        return Err(format!("invalid inline damage {width}x{height}"));
    }
    let width = u32::try_from(width).map_err(|_| "inline width overflow".to_owned())?;
    let height = u32::try_from(height).map_err(|_| "inline height overflow".to_owned())?;
    validate_dimensions(width, height)?;
    validate_inline(width, height, stride, format, &data)?;
    Ok(DisplayEvent::UpdateInline {
        console,
        damage,
        stride,
        format,
        data,
    })
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_DISPLAY_SIDE || height > MAX_DISPLAY_SIDE {
        return Err(format!("invalid display dimensions {width}x{height}"));
    }
    Ok(())
}

/// Whether the planes of a DMA-BUF lie within it, the first with all its rows and the others, which
/// may have fewer, with one. A compositor ends the connection over one that does not, and the
/// session with it. A descriptor that does not tell its size is left to the import.
fn validate_planes(
    fds: &[OwnedFd],
    offsets: &[u32],
    strides: &[u32],
    height: u32,
) -> Result<(), String> {
    for (plane, ((fd, &offset), &stride)) in fds.iter().zip(offsets).zip(strides).enumerate() {
        let Ok(size) = seek(fd, SeekFrom::End(0)) else {
            continue;
        };
        let _ = seek(fd, SeekFrom::Start(0));
        let rows = if plane == 0 { height } else { 1 };
        let end = u64::from(offset) + u64::from(stride) * u64::from(rows);
        if end > size || end > u64::from(u32::MAX) {
            return Err(format!(
                "DMA-BUF plane {plane} needs {end} bytes, its buffer has {size}"
            ));
        }
    }
    Ok(())
}

fn validate_stride(width: u32, stride: u32) -> Result<(), String> {
    let minimum = u64::from(width) * 4;
    if u64::from(stride) < minimum {
        return Err(format!("stride {stride} is smaller than {minimum}"));
    }
    Ok(())
}

fn validate_inline(
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    data: &[u8],
) -> Result<(), String> {
    validate_stride(width, stride)?;
    if !is_supported_inline_format(format) {
        return Err(format!("unsupported inline pixman format {format:#x}"));
    }
    let needed = usize::try_from(height)
        .ok()
        .and_then(|height| {
            usize::try_from(stride)
                .ok()
                .and_then(|stride| height.checked_mul(stride))
        })
        .ok_or_else(|| "inline buffer size overflow".to_owned())?;
    if data.len() < needed {
        return Err(format!(
            "inline buffer has {} bytes, needs {needed}",
            data.len()
        ));
    }
    Ok(())
}

fn validate_cursor(width: i32, height: i32, data: &[u8]) -> Result<(), String> {
    if width < 0 || height < 0 || width > 1024 || height > 1024 {
        return Err(format!("invalid cursor dimensions {width}x{height}"));
    }
    if width == 0 || height == 0 {
        return Ok(());
    }
    let needed = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "cursor size overflow".to_owned())?;
    if data.len() != needed {
        return Err(format!(
            "cursor has {} bytes, needs exactly {needed}",
            data.len()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::PIXMAN_X8R8G8B8;
    use std::io::Write;

    #[test]
    fn inline_pixels_decode_to_the_bytes_sent_under_the_same_signature() {
        use zbus::wire::{LE, serialized::Context, to_bytes};
        use zbus::zvariant::Type;
        assert_eq!(Pixels::SIGNATURE, <Vec<u8> as Type>::SIGNATURE);
        let sent: Vec<u8> = (0..=255).cycle().take(64 * 48 * 4).collect();
        let message = to_bytes(
            Context::new(LE, 0),
            &(64u32, 48u32, 256u32, PIXMAN_X8R8G8B8, &sent[..]),
        )
        .unwrap();
        let ((width, height, stride, format, Pixels(received)), _): (
            (u32, u32, u32, u32, Pixels),
            usize,
        ) = message.deserialize().unwrap();
        assert_eq!(
            (width, height, stride, format),
            (64, 48, 256, PIXMAN_X8R8G8B8)
        );
        assert_eq!(received, sent);
    }

    #[test]
    fn a_gpu_buffer_smaller_than_its_planes_is_refused() {
        let buffer = |bytes| {
            let file = tempfile::tempfile().unwrap();
            file.set_len(bytes).unwrap();
            OwnedFd::from(file)
        };
        let whole = |fds: &[OwnedFd], offsets: &[u32], strides: &[u32], height| {
            validate_planes(fds, offsets, strides, height).is_ok()
        };
        let one = [buffer(8192)];
        assert!(whole(&one, &[0], &[256], 32));
        assert!(!whole(&one, &[1], &[256], 32));
        assert!(!whole(&one, &[0], &[256], 33));
        assert!(!whole(&one, &[u32::MAX], &[u32::MAX], 16_384));
        // The second plane has fewer rows than the first, and its size does not say how many.
        let two = [buffer(8192), buffer(300)];
        assert!(whole(&two, &[0, 44], &[256, 256], 32));
        assert!(!whole(&two, &[0, 45], &[256, 256], 32));
    }

    #[test]
    fn shared_scanout_checks_format_stride_and_file_bounds() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0x5a; 8192]).unwrap();
        let event = shared_scanout(0, file.into(), 4096, 16, 16, 64, PIXMAN_X8R8G8B8).unwrap();
        assert!(matches!(
            event,
            DisplayEvent::ScanoutMap {
                offset: 4096,
                width: 16,
                height: 16,
                ..
            }
        ));

        let mut short = tempfile::tempfile().unwrap();
        short.write_all(&[0; 64]).unwrap();
        assert!(shared_scanout(0, short.into(), 4096, 16, 16, 64, PIXMAN_X8R8G8B8).is_err());
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0; 8192]).unwrap();
        assert!(shared_scanout(0, file.into(), 0, 16, 16, 32, PIXMAN_X8R8G8B8).is_err());
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0; 8192]).unwrap();
        assert!(shared_scanout(0, file.into(), 0, 16, 16, 64, 0).is_err());
    }

    #[test]
    fn a_packed_scanout_needs_aligned_pixels_and_room_for_the_last_row() {
        let scanout = |offset, size| {
            let file = tempfile::tempfile().unwrap();
            file.set_len(size).unwrap();
            shared_scanout(
                0,
                file.into(),
                offset,
                1920,
                1080,
                1920 * 4,
                PIXMAN_X8R8G8B8,
            )
        };
        let end = 4096 + 1920 * 4 * 1080;
        assert!(scanout(4096, end).is_ok());
        assert!(scanout(4096, end - 1).is_err());
        assert!(scanout(4095, end).is_err());
    }

    /// A guest with its two screens side by side in one framebuffer: the second one starts within
    /// the first row, and the buffer ends with the last pixel shown.
    #[test]
    fn the_right_half_of_a_shared_framebuffer_is_a_valid_scanout() {
        let framebuffer = || {
            let file = tempfile::tempfile().unwrap();
            file.set_len(2560 * 4 * 720).unwrap();
            OwnedFd::from(file)
        };
        let scanout = |offset, width| {
            shared_scanout(
                0,
                framebuffer(),
                offset,
                width,
                720,
                2560 * 4,
                PIXMAN_X8R8G8B8,
            )
        };
        assert!(scanout(0, 1280).is_ok());
        assert!(scanout(1280 * 4, 1280).is_ok());
        assert!(scanout(1280 * 4, 1281).is_err(), "rows run into the next");
        assert!(scanout(2560 * 4, 1280).is_err(), "a row past the end");
    }

    #[test]
    fn inline_scanout_and_update_validate_payload_lengths() {
        assert!(inline_scanout(0, 2, 2, 8, PIXMAN_X8R8G8B8, vec![0; 16]).is_ok());
        assert!(inline_scanout(0, 2, 2, 8, PIXMAN_X8R8G8B8, vec![0; 15]).is_err());
        assert!(inline_update(0, (-1, -1, 2, 2), 8, PIXMAN_X8R8G8B8, vec![0; 16]).is_ok());
        assert!(inline_update(0, (0, 0, 0, 2), 8, PIXMAN_X8R8G8B8, vec![0; 16]).is_err());
    }

    #[test]
    fn cursor_dimensions_and_exact_data_are_checked() {
        assert!(validate_cursor(2, 2, &[0; 16]).is_ok());
        assert!(validate_cursor(0, 0, &[]).is_ok());
        assert!(validate_cursor(-1, 2, &[]).is_err());
        assert!(validate_cursor(2, 2, &[0; 15]).is_err());
    }
}
