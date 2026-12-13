// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! xdg-toplevel presentation, scanout buffers, output resize, and hardware cursor state.
//!
//! Each console is an opaque fullscreen surface on its corresponding `wl_output`, allowing the
//! compositor to pass an unscaled DMA-BUF to a GPU encoder or read a `wl_shm` pool in place.
//! Damage updates are batched into one commit per console; a new scanout always damages the full
//! buffer when earlier damage was superseded.

use std::os::fd::{AsFd, OwnedFd};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

use crate::event::{Damage, DisplayEvent, InputEvent};
use crate::wayland::buffer::{
    InlineShmBuffer, ScanoutBufferKey, ScanoutMapPool, ShmMapping, blit_rows, clamp_damage,
    inline_wl_format, native_wl_format, pool_size, premultiply_cursor,
};
use crate::wayland::seat::{InputOutbox, SeatInputState};

/// Complete state dispatched on one Wayland connection.
pub(crate) struct WaylandState {
    pub(crate) compositor: Option<WlCompositor>,
    pub(crate) shm: Option<WlShm>,
    pub(crate) wm_base: Option<XdgWmBase>,
    pub(crate) seat: Option<WlSeat>,
    pub(crate) outputs: Vec<(u32, WlOutput)>,
    pub(crate) dmabuf: Option<ZwpLinuxDmabufV1>,
    pub(crate) viewporter: Option<WpViewporter>,
    pub(crate) relative_pointer_manager: Option<ZwpRelativePointerManagerV1>,
    pub(crate) surfaces: [Option<DisplaySurface>; 2],
    pending_buffers: [Option<ActiveBuffer>; 2],
    scanout_pools: [Option<ScanoutMapPool>; 2],
    deferred_damage: [Vec<Damage>; 2],
    console_count: u32,
    secondary_output: Option<u32>,
    secondary_closed: bool,
    pub(crate) closed: bool,
    dmabuf_warned: bool,
    pub(crate) cursor_surface: Option<WlSurface>,
    cursor_buffer: Option<InlineShmBuffer>,
    cursor_hotspot: (i32, i32),
    cursor_position: (i32, i32),
    cursor_visible: bool,
    pub(crate) pointer: Option<WlPointer>,
    pub(crate) relative_pointer: Option<ZwpRelativePointerV1>,
    pub(crate) keyboard: Option<WlKeyboard>,
    pub(crate) pointer_enter_serial: Option<u32>,
    pub(crate) focused_console: u32,
    pub(crate) input_tx: mpsc::Sender<InputEvent>,
    pub(crate) input_outbox: InputOutbox,
    pub(crate) seat_state: SeatInputState,
}

impl WaylandState {
    pub(crate) fn new(console_count: u32, input_tx: mpsc::Sender<InputEvent>) -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            outputs: Vec::new(),
            dmabuf: None,
            viewporter: None,
            relative_pointer_manager: None,
            surfaces: std::array::from_fn(|_| None),
            pending_buffers: std::array::from_fn(|_| None),
            scanout_pools: std::array::from_fn(|_| None),
            deferred_damage: std::array::from_fn(|_| Vec::new()),
            console_count,
            secondary_output: None,
            secondary_closed: false,
            closed: false,
            dmabuf_warned: false,
            cursor_surface: None,
            cursor_buffer: None,
            cursor_hotspot: (0, 0),
            cursor_position: (0, 0),
            cursor_visible: false,
            pointer: None,
            relative_pointer: None,
            keyboard: None,
            pointer_enter_serial: None,
            focused_console: 0,
            input_tx,
            input_outbox: InputOutbox::default(),
            seat_state: SeatInputState::default(),
        }
    }

    pub(crate) fn active_console_count(&self) -> u32 {
        u32::try_from(
            self.surfaces
                .iter()
                .filter(|surface| surface.is_some())
                .count(),
        )
        .unwrap_or(0)
    }

    pub(crate) fn has_dmabuf(&self) -> bool {
        self.dmabuf
            .as_ref()
            .is_some_and(|proxy| proxy.version() >= 2)
    }

    pub(crate) fn has_relative_pointer(&self) -> bool {
        self.relative_pointer.is_some()
    }

    pub(crate) fn init_primary(&mut self, queue: &QueueHandle<Self>) -> Result<(), String> {
        if self.compositor.is_none() || self.shm.is_none() || self.wm_base.is_none() {
            return Err(
                "compositor must advertise wl_compositor, wl_shm, and xdg_wm_base".to_owned(),
            );
        }
        let output = self.outputs.first().map(|(_, output)| output.clone());
        self.surfaces[0] = Some(self.create_surface(0, output, queue)?);
        self.maybe_init_secondary(queue)?;
        Ok(())
    }

    fn create_surface(
        &self,
        console: u32,
        output: Option<WlOutput>,
        queue: &QueueHandle<Self>,
    ) -> Result<DisplaySurface, String> {
        let compositor = self
            .compositor
            .as_ref()
            .ok_or_else(|| "wl_compositor is unavailable".to_owned())?;
        let wm_base = self
            .wm_base
            .as_ref()
            .ok_or_else(|| "xdg_wm_base is unavailable".to_owned())?;
        let surface = compositor.create_surface(queue, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, queue, console);
        let toplevel = xdg_surface.get_toplevel(queue, console);
        toplevel.set_title(if console == 0 {
            "QEMU".to_owned()
        } else {
            format!("QEMU Console {console}")
        });
        toplevel.set_app_id("selkies-qemu".to_owned());
        toplevel.set_fullscreen(output.as_ref());
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, queue, ()));
        surface.commit();
        Ok(DisplaySurface {
            surface,
            xdg_surface,
            toplevel,
            viewport,
            configured: false,
            pending_width: 0,
            pending_height: 0,
            configured_width: 0,
            configured_height: 0,
            last_resize: None,
            needs_commit: false,
            active: None,
        })
    }

    fn maybe_init_secondary(&mut self, queue: &QueueHandle<Self>) -> Result<(), String> {
        if self.console_count < 2
            || self.secondary_closed
            || self.surfaces[1].is_some()
            || self.surfaces[0].is_none()
        {
            return Ok(());
        }
        let Some((name, output)) = self
            .outputs
            .get(1)
            .map(|(name, output)| (*name, output.clone()))
        else {
            return Ok(());
        };
        let mut display = self.create_surface(1, Some(output), queue)?;
        if let Some(buffer) = self.pending_buffers[1].take() {
            display.needs_commit = true;
            display.active = Some(buffer);
        }
        self.surfaces[1] = Some(display);
        self.secondary_output = Some(name);
        info!(target: "wayland", output = name, "QEMU Console_1 fullscreen surface active");
        Ok(())
    }

    pub(crate) fn ensure_relative_pointer(&mut self, queue: &QueueHandle<Self>) {
        if self.relative_pointer.is_none()
            && let (Some(manager), Some(pointer)) = (
                self.relative_pointer_manager.as_ref(),
                self.pointer.as_ref(),
            )
        {
            self.relative_pointer = Some(manager.get_relative_pointer(pointer, queue, ()));
        }
    }

    pub(crate) fn surface_console(&self, surface: &WlSurface) -> Option<u32> {
        self.surfaces
            .iter()
            .position(|display| {
                display
                    .as_ref()
                    .is_some_and(|display| display.surface.id() == surface.id())
            })
            .and_then(|slot| u32::try_from(slot).ok())
    }

    pub(crate) fn dimensions_for(&self, console: u32) -> (u32, u32) {
        self.surface(console)
            .map(|display| {
                display
                    .active
                    .as_ref()
                    .map(ActiveBuffer::dimensions)
                    .unwrap_or((display.pending_width, display.pending_height))
            })
            .unwrap_or((0, 0))
    }

    fn surface(&self, console: u32) -> Option<&DisplaySurface> {
        console_slot(console).and_then(|slot| self.surfaces[slot].as_ref())
    }

    fn surface_mut(&mut self, console: u32) -> Option<&mut DisplaySurface> {
        console_slot(console).and_then(|slot| self.surfaces[slot].as_mut())
    }

    pub(crate) fn emit_input(&mut self, event: InputEvent) {
        self.input_outbox.emit(&self.input_tx, event);
    }

    pub(crate) fn flush_input(&mut self) {
        self.input_outbox.flush(&self.input_tx);
    }

    /// Applies one display event, deferring update commits until `flush_damage`.
    pub(crate) fn handle_display(&mut self, event: DisplayEvent, queue: &QueueHandle<Self>) {
        match event {
            DisplayEvent::ScanoutMap {
                console,
                fd,
                backing_id,
                offset,
                width,
                height,
                stride,
                format,
                damage,
            } => {
                let damage = self.take_scanout_damage(console, damage);
                self.handle_scanout_map(
                    console, fd, backing_id, offset, width, height, stride, format, damage, queue,
                );
            }
            DisplayEvent::UpdateMap { console, damage } => {
                self.damage_active(console, damage, true);
            }
            DisplayEvent::ScanoutInline {
                console,
                width,
                height,
                stride,
                format,
                data,
            } => {
                self.clear_damage(console);
                self.handle_scanout_inline(console, width, height, stride, format, &data, queue);
            }
            DisplayEvent::UpdateInline {
                console,
                damage,
                stride,
                format,
                data,
            } => self.handle_update_inline(console, damage, stride, format, &data),
            DisplayEvent::ScanoutDmabuf {
                console,
                fds,
                offsets,
                strides,
                x,
                y,
                width,
                height,
                backing_width,
                backing_height,
                fourcc,
                modifier,
                y0_top,
            } => {
                self.clear_damage(console);
                self.handle_dmabuf(
                    console,
                    fds,
                    offsets,
                    strides,
                    (x, y, width, height),
                    (backing_width, backing_height),
                    fourcc,
                    modifier,
                    y0_top,
                    queue,
                );
            }
            DisplayEvent::UpdateDmabuf { console, damage } => {
                self.damage_active(console, damage, true);
            }
            DisplayEvent::CursorDefine {
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => self.handle_cursor(width, height, hot_x, hot_y, &data, queue),
            DisplayEvent::CursorPosition { x, y, visible } => {
                self.cursor_position = (x, y);
                self.cursor_visible = visible;
                self.apply_cursor();
            }
            DisplayEvent::Disable { console } => self.disable(console),
        }
    }

    /// Commits all damage collected during one fairly selected display batch.
    pub(crate) fn flush_damage(&mut self) {
        for console in 0..2_u32 {
            let Some(slot) = console_slot(console) else {
                continue;
            };
            let damage = std::mem::take(&mut self.deferred_damage[slot]);
            if damage.is_empty() {
                continue;
            }
            if let Some(display) = self.surface_mut(console) {
                display.commit_damage(&damage);
            }
        }
    }

    fn take_scanout_damage(&mut self, console: u32, damage: Option<Damage>) -> Option<Damage> {
        let pending = console_slot(console)
            .map(|slot| !self.deferred_damage[slot].is_empty())
            .unwrap_or(false);
        self.clear_damage(console);
        if pending { None } else { damage }
    }

    fn clear_damage(&mut self, console: u32) {
        if let Some(slot) = console_slot(console) {
            self.deferred_damage[slot].clear();
        }
    }

    fn damage_active(&mut self, console: u32, damage: Damage, defer: bool) {
        let Some(slot) = console_slot(console) else {
            return;
        };
        let Some(display) = self.surfaces[slot].as_mut() else {
            return;
        };
        let Some(active) = display.active.as_ref() else {
            return;
        };
        let (width, height) = active.dimensions();
        let Some(damage) = clamp_damage(damage, width, height) else {
            return;
        };
        if defer {
            if !self.deferred_damage[slot].contains(&damage) {
                self.deferred_damage[slot].push(damage);
            }
        } else {
            display.commit_damage(&[damage]);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU scanout geometry is passed directly without a per-frame wrapper allocation"
    )]
    fn handle_scanout_map(
        &mut self,
        console: u32,
        fd: OwnedFd,
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        damage: Option<Damage>,
        queue: &QueueHandle<Self>,
    ) {
        let Some(slot) = console_slot(console) else {
            return;
        };
        let (Some(format), Some(size)) =
            (native_wl_format(format), pool_size(offset, height, stride))
        else {
            return;
        };
        let (Ok(offset), Ok(width_i32), Ok(height_i32), Ok(stride)) = (
            i32::try_from(offset),
            i32::try_from(width),
            i32::try_from(height),
            i32::try_from(stride),
        ) else {
            return;
        };
        let Some(shm) = self.shm.clone() else {
            return;
        };
        let key = ScanoutBufferKey {
            offset,
            width: width_i32,
            height: height_i32,
            stride,
            format,
        };
        if let Some(pool) = self.scanout_pools[slot]
            .as_mut()
            .filter(|pool| pool.backing_id == backing_id)
        {
            let buffer = pool.buffer_for(key, size, queue);
            self.install_buffer(
                console,
                ActiveBuffer::Map {
                    buffer,
                    width,
                    height,
                },
                damage,
            );
            return;
        }
        let pool = shm.create_pool(fd.as_fd(), size, queue, ());
        let mut cached = ScanoutMapPool::new(fd, backing_id, pool, size);
        let buffer = cached.buffer_for(key, size, queue);
        self.install_buffer(
            console,
            ActiveBuffer::Map {
                buffer,
                width,
                height,
            },
            damage,
        );
        if let Some(old) = self.scanout_pools[slot].replace(cached) {
            old.destroy();
        }
        debug!(target: "wayland", console, width, height, "shared-memory scanout pool attached");
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "inline scanout geometry stays on the stack on the pixel path"
    )]
    fn handle_scanout_inline(
        &mut self,
        console: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        data: &[u8],
        queue: &QueueHandle<Self>,
    ) {
        let Some(wl_format) = inline_wl_format(format) else {
            return;
        };
        if let Some(display) = self.surface_mut(console)
            && let Some(ActiveBuffer::Inline(buffer)) = display.active.as_mut()
            && buffer.matches(width, height, wl_format)
        {
            blit_rows(
                format,
                data,
                stride as usize,
                buffer.mapping.as_mut_slice(),
                buffer.stride as usize,
                0,
                0,
                width as usize,
                height as usize,
            );
            display.commit_damage(&[(0, 0, width as i32, height as i32)]);
            return;
        }
        let Some(destination_stride) = width.checked_mul(4) else {
            return;
        };
        let Some(length) = usize::try_from(destination_stride).ok().and_then(|stride| {
            usize::try_from(height)
                .ok()
                .and_then(|height| stride.checked_mul(height))
        }) else {
            return;
        };
        let mut mapping = match ShmMapping::new(length) {
            Ok(mapping) => mapping,
            Err(error) => {
                warn!(target: "wayland", console, %error, "inline scanout allocation failed");
                return;
            }
        };
        blit_rows(
            format,
            data,
            stride as usize,
            mapping.as_mut_slice(),
            destination_stride as usize,
            0,
            0,
            width as usize,
            height as usize,
        );
        let Some(shm) = self.shm.as_ref() else {
            return;
        };
        let pool = shm.create_pool(mapping.as_fd(), length as i32, queue, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            destination_stride as i32,
            wl_format,
            queue,
            (),
        );
        self.install_buffer(
            console,
            ActiveBuffer::Inline(InlineShmBuffer {
                mapping,
                pool,
                buffer,
                width,
                height,
                stride: destination_stride,
                format: wl_format,
            }),
            None,
        );
    }

    fn handle_update_inline(
        &mut self,
        console: u32,
        damage: Damage,
        stride: u32,
        format: u32,
        data: &[u8],
    ) {
        let Some(display) = self.surface_mut(console) else {
            return;
        };
        let Some(ActiveBuffer::Inline(buffer)) = display.active.as_mut() else {
            return;
        };
        let Some((x, y, width, height)) = clamp_damage(damage, buffer.width, buffer.height) else {
            return;
        };
        let source_x = usize::try_from((x - damage.0).max(0)).unwrap_or(0) * 4;
        let source_y = usize::try_from((y - damage.1).max(0)).unwrap_or(0);
        let Some(source_start) = source_y
            .checked_mul(stride as usize)
            .and_then(|offset| offset.checked_add(source_x))
        else {
            return;
        };
        let Some(source) = data.get(source_start..) else {
            return;
        };
        blit_rows(
            format,
            source,
            stride as usize,
            buffer.mapping.as_mut_slice(),
            buffer.stride as usize,
            x as usize,
            y as usize,
            width as usize,
            height as usize,
        );
        if let Some(slot) = console_slot(console)
            && !self.deferred_damage[slot].contains(&(x, y, width, height))
        {
            self.deferred_damage[slot].push((x, y, width, height));
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "QEMU scanout geometry is passed directly without a per-frame wrapper allocation"
    )]
    fn handle_dmabuf(
        &mut self,
        console: u32,
        fds: Vec<OwnedFd>,
        offsets: Vec<u32>,
        strides: Vec<u32>,
        crop: (u32, u32, u32, u32),
        backing: (u32, u32),
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
        queue: &QueueHandle<Self>,
    ) {
        let Some(dmabuf) = self.dmabuf.as_ref().filter(|proxy| proxy.version() >= 2) else {
            if !self.dmabuf_warned {
                self.dmabuf_warned = true;
                warn!(target: "wayland", "compositor has no zwp_linux_dmabuf_v1 v2; DMA-BUF scanout ignored");
            }
            return;
        };
        let cropped = crop.0 != 0 || crop.1 != 0 || crop.2 != backing.0 || crop.3 != backing.1;
        if cropped && self.viewporter.is_none() {
            warn!(target: "wayland", console, "cropped DMA-BUF requires wp_viewporter");
            return;
        }
        let (Ok(backing_width), Ok(backing_height)) =
            (i32::try_from(backing.0), i32::try_from(backing.1))
        else {
            return;
        };
        let params = dmabuf.create_params(queue, ());
        let modifier_high = (modifier >> 32) as u32;
        let modifier_low = modifier as u32;
        for (plane, fd) in fds.iter().enumerate() {
            let Ok(plane_index) = u32::try_from(plane) else {
                params.destroy();
                return;
            };
            params.add(
                fd.as_fd(),
                plane_index,
                offsets[plane],
                strides[plane],
                modifier_high,
                modifier_low,
            );
        }
        let flags = if y0_top {
            zwp_linux_buffer_params_v1::Flags::empty()
        } else {
            zwp_linux_buffer_params_v1::Flags::YInvert
        };
        let buffer = params.create_immed(backing_width, backing_height, fourcc, flags, queue, ());
        params.destroy();
        self.install_buffer(
            console,
            ActiveBuffer::Dmabuf {
                _fds: fds,
                buffer,
                width: crop.2,
                height: crop.3,
                crop: cropped.then_some(crop),
            },
            None,
        );
        debug!(target: "wayland", console, width = crop.2, height = crop.3, cropped, "DMA-BUF scanout attached");
    }

    fn install_buffer(&mut self, console: u32, buffer: ActiveBuffer, damage: Option<Damage>) {
        let (width, height) = buffer.dimensions();
        let Some(display) = self.surface_mut(console) else {
            if let Some(slot) = console_slot(console) {
                if let Some(old) = self.pending_buffers[slot].replace(buffer) {
                    old.destroy();
                }
            } else {
                buffer.destroy();
            }
            return;
        };
        let same_geometry = display
            .active
            .as_ref()
            .is_some_and(|active| active.dimensions() == (width, height));
        let damage = if same_geometry {
            damage.and_then(|damage| clamp_damage(damage, width, height))
        } else {
            None
        };
        if let Some(old) = display.active.replace(buffer) {
            old.destroy();
        }
        display.commit_damage(&[damage.unwrap_or((0, 0, width as i32, height as i32))]);
    }

    fn disable(&mut self, console: u32) {
        self.clear_damage(console);
        if let Some(slot) = console_slot(console) {
            if let Some(buffer) = self.pending_buffers[slot].take() {
                buffer.destroy();
            }
            if let Some(pool) = self.scanout_pools[slot].take() {
                pool.destroy();
            }
        }
        if let Some(display) = self.surface_mut(console) {
            if let Some(active) = display.active.take() {
                active.destroy();
            }
            if display.configured {
                display.surface.attach(None, 0, 0);
                display.surface.commit();
            }
        }
    }

    fn handle_cursor(
        &mut self,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: &[u8],
        queue: &QueueHandle<Self>,
    ) {
        if width <= 0 || height <= 0 {
            if let Some(old) = self.cursor_buffer.take() {
                old.destroy();
            }
            self.cursor_visible = false;
            self.apply_cursor();
            return;
        }
        let (Ok(width_u32), Ok(height_u32)) = (u32::try_from(width), u32::try_from(height)) else {
            return;
        };
        let Some(length) = usize::try_from(width_u32)
            .ok()
            .and_then(|width| {
                usize::try_from(height_u32)
                    .ok()
                    .and_then(|height| width.checked_mul(height))
            })
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        if let Some(buffer) = self.cursor_buffer.as_mut()
            && buffer.matches(width_u32, height_u32, wl_shm::Format::Argb8888)
        {
            premultiply_cursor(data, buffer.mapping.as_mut_slice());
            if let Some(surface) = self.cursor_surface.as_ref() {
                surface.attach(Some(&buffer.buffer), 0, 0);
                surface.damage_buffer(0, 0, width, height);
                surface.commit();
            }
        } else {
            let (Some(compositor), Some(shm)) = (self.compositor.as_ref(), self.shm.as_ref())
            else {
                return;
            };
            let mut mapping = match ShmMapping::new(length) {
                Ok(mapping) => mapping,
                Err(error) => {
                    warn!(target: "wayland", %error, "cursor allocation failed");
                    return;
                }
            };
            premultiply_cursor(data, mapping.as_mut_slice());
            let pool = shm.create_pool(mapping.as_fd(), length as i32, queue, ());
            let buffer = pool.create_buffer(
                0,
                width,
                height,
                width * 4,
                wl_shm::Format::Argb8888,
                queue,
                (),
            );
            let surface = self
                .cursor_surface
                .get_or_insert_with(|| compositor.create_surface(queue, ()));
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, width, height);
            surface.commit();
            if let Some(old) = self.cursor_buffer.replace(InlineShmBuffer {
                mapping,
                pool,
                buffer,
                width: width_u32,
                height: height_u32,
                stride: width_u32 * 4,
                format: wl_shm::Format::Argb8888,
            }) {
                old.destroy();
            }
        }
        self.cursor_hotspot = (hot_x.clamp(0, width - 1), hot_y.clamp(0, height - 1));
        self.cursor_visible = true;
        self.apply_cursor();
    }

    pub(crate) fn apply_cursor(&self) {
        let (Some(pointer), Some(serial)) = (self.pointer.as_ref(), self.pointer_enter_serial)
        else {
            return;
        };
        if self.cursor_visible && self.cursor_buffer.is_some() {
            pointer.set_cursor(
                serial,
                self.cursor_surface.as_ref(),
                self.cursor_hotspot.0,
                self.cursor_hotspot.1,
            );
        } else {
            pointer.set_cursor(serial, None, 0, 0);
        }
    }

    fn close_secondary(&mut self) {
        self.secondary_closed = true;
        if let Some(display) = self.surfaces[1].take() {
            display.destroy();
        }
        if let Some(buffer) = self.pending_buffers[1].take() {
            buffer.destroy();
        }
        if let Some(pool) = self.scanout_pools[1].take() {
            pool.destroy();
        }
        self.secondary_output = None;
        if self.focused_console == 1 {
            self.focused_console = 0;
        }
        self.emit_input(InputEvent::DisableOutput { console: 1 });
    }
}

impl Drop for WaylandState {
    fn drop(&mut self) {
        if let Some(pointer) = self.relative_pointer.take() {
            pointer.destroy();
        }
        for display in self.surfaces.iter_mut().flat_map(Option::take) {
            display.destroy();
        }
        for buffer in self.pending_buffers.iter_mut().flat_map(Option::take) {
            buffer.destroy();
        }
        for pool in self.scanout_pools.iter_mut().flat_map(Option::take) {
            pool.destroy();
        }
        if let Some(buffer) = self.cursor_buffer.take() {
            buffer.destroy();
        }
    }
}

/// One xdg-toplevel and its current buffer.
pub(crate) struct DisplaySurface {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    viewport: Option<WpViewport>,
    configured: bool,
    pending_width: u32,
    pending_height: u32,
    configured_width: u32,
    configured_height: u32,
    last_resize: Option<(u32, u32)>,
    needs_commit: bool,
    active: Option<ActiveBuffer>,
}

impl DisplaySurface {
    fn commit_damage(&mut self, damage: &[Damage]) {
        if damage.is_empty() {
            return;
        }
        if !self.configured {
            self.needs_commit = true;
            return;
        }
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if let Some(viewport) = self.viewport.as_ref() {
            if let ActiveBuffer::Dmabuf {
                crop: Some((x, y, width, height)),
                ..
            } = active
            {
                let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
                    i32::try_from(*x),
                    i32::try_from(*y),
                    i32::try_from(*width),
                    i32::try_from(*height),
                ) else {
                    return;
                };
                viewport.set_source(
                    f64::from(x),
                    f64::from(y),
                    f64::from(width),
                    f64::from(height),
                );
                viewport.set_destination(width, height);
            } else {
                viewport.set_source(0.0, 0.0, -1.0, -1.0);
                viewport.set_destination(-1, -1);
            }
        }
        self.surface.attach(Some(active.buffer()), 0, 0);
        for &(x, y, width, height) in damage {
            self.surface.damage_buffer(x, y, width, height);
        }
        self.surface.commit();
    }

    fn destroy(mut self) {
        if let Some(active) = self.active.take() {
            active.destroy();
        }
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

enum ActiveBuffer {
    Map {
        buffer: WlBuffer,
        width: u32,
        height: u32,
    },
    Inline(InlineShmBuffer),
    Dmabuf {
        _fds: Vec<OwnedFd>,
        buffer: WlBuffer,
        width: u32,
        height: u32,
        crop: Option<(u32, u32, u32, u32)>,
    },
}

impl ActiveBuffer {
    fn buffer(&self) -> &WlBuffer {
        match self {
            Self::Map { buffer, .. } | Self::Dmabuf { buffer, .. } => buffer,
            Self::Inline(buffer) => &buffer.buffer,
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Map { width, height, .. } | Self::Dmabuf { width, height, .. } => {
                (*width, *height)
            }
            Self::Inline(buffer) => (buffer.width, buffer.height),
        }
    }

    fn destroy(self) {
        match self {
            Self::Map { .. } => {}
            Self::Inline(buffer) => buffer.destroy(),
            Self::Dmabuf { buffer, .. } => buffer.destroy(),
        }
    }
}

fn console_slot(console: u32) -> Option<usize> {
    usize::try_from(console).ok().filter(|slot| *slot < 2)
}

impl Dispatch<WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), queue, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(2), queue, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(7), queue, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(9), queue, ()));
                }
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), queue, ());
                    state.outputs.push((name, output));
                    if let Err(error) = state.maybe_init_secondary(queue) {
                        warn!(target: "wayland", %error, "secondary surface initialization failed");
                    }
                }
                "zwp_linux_dmabuf_v1" => {
                    state.dmabuf = Some(registry.bind(name, version.min(4), queue, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind(name, version.min(1), queue, ()));
                }
                "zwp_relative_pointer_manager_v1" if state.relative_pointer_manager.is_none() => {
                    state.relative_pointer_manager =
                        Some(registry.bind(name, version.min(1), queue, ()));
                    state.ensure_relative_pointer(queue);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(index) = state.outputs.iter().position(|(output, _)| *output == name) {
                    let (_, output) = state.outputs.remove(index);
                    if output.version() >= 3 {
                        output.release();
                    }
                    if state.secondary_output == Some(name) {
                        state.close_secondary();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        proxy: &XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            proxy.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, u32> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &XdgSurface,
        event: xdg_surface::Event,
        console: &u32,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        proxy.ack_configure(serial);
        let console = *console;
        let mut resize = None;
        if let Some(display) = state.surface_mut(console) {
            let first = !display.configured;
            display.configured = true;
            let changed = display.pending_width != display.configured_width
                || display.pending_height != display.configured_height;
            if display.pending_width > 0 && display.pending_height > 0 {
                display.configured_width = display.pending_width;
                display.configured_height = display.pending_height;
                let requested = (display.pending_width, display.pending_height);
                if (changed || (console == 1 && first)) && display.last_resize != Some(requested) {
                    display.last_resize = Some(requested);
                    resize = Some(requested);
                }
            }
            if (first || display.needs_commit)
                && let Some(active) = display.active.as_ref()
            {
                let (width, height) = active.dimensions();
                display.needs_commit = false;
                display.commit_damage(&[(0, 0, width as i32, height as i32)]);
            }
        }
        if let Some((width, height)) = resize {
            state.emit_input(InputEvent::Resize {
                console,
                width,
                height,
            });
        }
    }
}

impl Dispatch<XdgToplevel, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &XdgToplevel,
        event: xdg_toplevel::Event,
        console: &u32,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        let console = *console;
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if let Some(display) = state.surface_mut(console) {
                    if width > 0 {
                        display.pending_width = width as u32;
                    }
                    if height > 0 {
                        display.pending_height = height as u32;
                    }
                }
            }
            xdg_toplevel::Event::Close if console == 0 => state.closed = true,
            xdg_toplevel::Event::Close => state.close_secondary(),
            _ => {}
        }
    }
}

impl Dispatch<WlShm, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        _event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_linux_buffer_params_v1::Event::Failed) {
            warn!(target: "wayland", "compositor rejected a DMA-BUF scanout");
        }
    }
}

delegate_noop!(WaylandState: ignore WlCompositor);
delegate_noop!(WaylandState: ignore WlSurface);
delegate_noop!(WaylandState: ignore WlShmPool);
delegate_noop!(WaylandState: ignore WlOutput);
delegate_noop!(WaylandState: ignore WpViewporter);
delegate_noop!(WaylandState: ignore WpViewport);
delegate_noop!(WaylandState: ignore ZwpRelativePointerManagerV1);
