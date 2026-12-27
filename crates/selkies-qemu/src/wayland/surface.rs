// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! xdg-toplevel presentation, scanout buffers, output resize, and hardware cursor state.
//!
//! Each console is an opaque fullscreen surface on its corresponding `wl_output` with an explicit
//! `wl_region` opaque region covering the buffer, allowing the compositor to pass an unscaled
//! DMA-BUF (including `ARGB8888`/`ABGR8888`) to a GPU encoder or read a `wl_shm` pool in place
//! without compositing. Damage updates are batched into one commit per console; a new scanout
//! always damages the full buffer when earlier damage was superseded.

use std::collections::HashSet;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::Ordering;

use log::{debug, info, warn};
use tokio::sync::mpsc;
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::protocol::wl_touch::WlTouch;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

use crate::event::{
    Damage, DisplayEvent, InputEvent, MAX_DISPLAY_SIDE, Screen, scanout_left_bytes,
};
use crate::seldom::Seldom;
use crate::wayland::buffer::{
    BufferBusy, InlineShmBuffer, InlineShmPair, ScanoutBufferKey, ScanoutMapPool, blit_rows,
    clamp_damage, inline_wl_format, native_wl_format, new_buffer_busy, pool_size,
    premultiply_cursor,
};
use crate::wayland::clipboard::WaylandClipboard;
use crate::wayland::seat::{InputOutbox, SeatInputState};

pub(crate) struct OutputInfo {
    pub(crate) name: u32,
    pub(crate) output: WlOutput,
    pub(crate) scale: i32,
    /// The current mode: its size and, in millihertz, its refresh rate.
    mode: Option<(u32, u32, u32)>,
    /// The width in millimetres, where the compositor gives one.
    width_mm: u32,
}

impl OutputInfo {
    /// The screen's pixels per inch: from its size where that is one a screen has, else from the
    /// scale the compositor gives its clients; 0 where neither says.
    fn dpi(&self) -> u32 {
        let sized = self
            .mode
            .and_then(|(width, ..)| (width * 254).checked_div(self.width_mm * 10))
            .filter(|dpi| (50..=600).contains(dpi));
        let scale = u32::try_from(self.scale).unwrap_or(1);
        sized.unwrap_or(if scale > 1 { 96 * scale } else { 0 })
    }
}

/// A DMA-BUF scanout as QEMU described it.
struct DmabufScanout {
    fds: Vec<OwnedFd>,
    offsets: Vec<u32>,
    strides: Vec<u32>,
    /// The part of the buffer the console shows: `(x, y, width, height)`.
    shown: (u32, u32, u32, u32),
    backing: (i32, i32),
    fourcc: u32,
    modifier: u64,
    y0_top: bool,
}

impl DmabufScanout {
    fn cropped(&self) -> bool {
        let (x, y, width, height) = self.shown;
        (x, y) != (0, 0)
            || (i32::try_from(width), i32::try_from(height))
                != (Ok(self.backing.0), Ok(self.backing.1))
    }
}

/// One console's DMA-BUFs on their way to a `wl_buffer`: one import at a time, and the newest
/// scanout behind it, so a guest that flips faster than the compositor imports is shown at the
/// compositor's pace and leaves no backlog.
#[derive(Default)]
struct DmabufImports {
    importing: Option<(u64, DmabufScanout)>,
    waiting: Option<DmabufScanout>,
    /// The newest scanout was refused, so damage to it belongs to no buffer on the surface.
    refused: bool,
}

/// What a console shows for the pointer. A guest with two screens hides the cursor of the one the
/// pointer left and shows it on the other, in either order, so neither says anything of the other.
#[derive(Default)]
struct GuestCursor {
    surface: Option<WlSurface>,
    buffer: Option<InlineShmBuffer>,
    hotspot: (i32, i32),
    visible: bool,
}

/// Complete state dispatched on one Wayland connection.
pub(crate) struct WaylandState {
    pub(crate) compositor: Option<WlCompositor>,
    pub(crate) shm: Option<WlShm>,
    pub(crate) wm_base: Option<XdgWmBase>,
    pub(crate) seat: Option<WlSeat>,
    pub(crate) outputs: Vec<OutputInfo>,
    pub(crate) dmabuf: Option<ZwpLinuxDmabufV1>,
    dmabuf_formats: HashSet<u32>,
    dmabuf_modifiers: HashSet<(u32, u64)>,
    next_dmabuf_id: u64,
    dmabuf_imports: [DmabufImports; 2],
    pub(crate) viewporter: Option<WpViewporter>,
    pub(crate) subcompositor: Option<WlSubcompositor>,
    pub(crate) single_pixel: Option<WpSinglePixelBufferManagerV1>,
    black_buffer: Option<BackdropBuffer>,
    pub(crate) relative_pointer_manager: Option<ZwpRelativePointerManagerV1>,
    pub(crate) clipboard: WaylandClipboard,
    pub(crate) surfaces: [Option<DisplaySurface>; 2],
    pending_buffers: [Option<ActiveBuffer>; 2],
    scanout_pools: [Option<ScanoutMapPool>; 2],
    deferred_damage: [Vec<Damage>; 2],
    console_count: u32,
    secondary_output: Option<u32>,
    secondary_closed: bool,
    /// Pixels per inch of each console's screen as the server knows them, or 0.
    pub(crate) densities: [u32; 2],
    pub(crate) closed: bool,
    dmabuf_warned: String,
    cursors: [GuestCursor; 2],
    pub(crate) pointer: Option<WlPointer>,
    pub(crate) relative_pointer: Option<ZwpRelativePointerV1>,
    pub(crate) keyboard: Option<WlKeyboard>,
    pub(crate) touch: Option<WlTouch>,
    pub(crate) pointer_enter_serial: Option<u32>,
    pub(crate) pointer_surface_is_toplevel: bool,
    pub(crate) has_pointer_frame: bool,
    pub(crate) keyboard_console: u32,
    pub(crate) pointer_console: u32,
    pub(crate) input_tx: mpsc::Sender<InputEvent>,
    pub(crate) input_outbox: InputOutbox,
    pub(crate) seat_state: SeatInputState,
}

impl WaylandState {
    pub(crate) fn new(
        console_count: u32,
        input_tx: mpsc::Sender<InputEvent>,
        clipboard: bool,
        pictures: bool,
    ) -> Self {
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            outputs: Vec::new(),
            dmabuf: None,
            dmabuf_formats: HashSet::new(),
            dmabuf_modifiers: HashSet::new(),
            next_dmabuf_id: 0,
            dmabuf_imports: Default::default(),
            viewporter: None,
            subcompositor: None,
            single_pixel: None,
            black_buffer: None,
            relative_pointer_manager: None,
            clipboard: WaylandClipboard::new(clipboard, pictures),
            surfaces: std::array::from_fn(|_| None),
            pending_buffers: std::array::from_fn(|_| None),
            scanout_pools: std::array::from_fn(|_| None),
            deferred_damage: std::array::from_fn(|_| Vec::new()),
            console_count,
            secondary_output: None,
            secondary_closed: false,
            densities: [0; 2],
            closed: false,
            dmabuf_warned: String::new(),
            cursors: Default::default(),
            pointer: None,
            relative_pointer: None,
            keyboard: None,
            touch: None,
            pointer_enter_serial: None,
            pointer_surface_is_toplevel: false,
            has_pointer_frame: true,
            keyboard_console: 0,
            pointer_console: 0,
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

    pub(crate) fn has_clipboard(&self) -> bool {
        self.clipboard.device.is_some()
    }

    pub(crate) fn init_primary(&mut self, queue: &QueueHandle<Self>) -> Result<(), String> {
        if self.compositor.is_none() || self.shm.is_none() || self.wm_base.is_none() {
            return Err(
                "compositor must advertise wl_compositor, wl_shm, and xdg_wm_base".to_owned(),
            );
        }
        let first_output = self
            .outputs
            .first()
            .map(|info| (info.output.clone(), info.scale));
        let (output, scale) = match first_output {
            Some((output, scale)) => (Some(output), scale),
            None => (None, 1),
        };
        self.surfaces[0] = Some(self.create_surface(0, output, scale, queue)?);
        self.maybe_init_secondary(queue)?;
        self.ensure_data_control(queue);
        Ok(())
    }

    fn create_surface(
        &self,
        console: u32,
        output: Option<WlOutput>,
        output_scale: i32,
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
        let surface = compositor.create_surface(queue, console);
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
            viewport_cropped: false,
            backdrop_size: None,
            letterbox: None,
            opaque_size: None,
            output_scale: output_scale.max(1),
            active_buffer_scale: 1,
            active_y_invert: false,
            configured: false,
            pending_width: 0,
            pending_height: 0,
            configured_width: 0,
            configured_height: 0,
            announced: None,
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
        let Some((name, output, scale)) = self
            .outputs
            .get(1)
            .map(|info| (info.name, info.output.clone(), info.scale))
        else {
            return Ok(());
        };
        let mut display = self.create_surface(1, Some(output), scale, queue)?;
        if let Some(buffer) = self.pending_buffers[1].take() {
            display.needs_commit = true;
            display.active = Some(buffer);
        }
        self.surfaces[1] = Some(display);
        self.secondary_output = Some(name);
        info!(
            target: "wayland",
            "QEMU Console_1 fullscreen surface active on output {name}"
        );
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

    /// Identifies which console a Wayland surface belongs to and whether it is the toplevel
    /// surface (rather than a letterboxed child content surface).
    pub(crate) fn surface_target(&self, surface: &WlSurface) -> Option<(u32, bool)> {
        for (slot, display) in self.surfaces.iter().enumerate() {
            let Some(display) = display.as_ref() else {
                continue;
            };
            let console = u32::try_from(slot).ok()?;
            if display.content_surface_matches(surface) {
                return Some((console, false));
            }
            if display.surface.id() == surface.id() {
                return Some((console, true));
            }
        }
        None
    }

    pub(crate) fn surface_console(&self, surface: &WlSurface) -> Option<u32> {
        self.surface_target(surface).map(|(console, _)| console)
    }

    /// Maps Wayland surface-local coordinates into the active guest content coordinate space
    /// `(x, y, width, height)`, translating and clamping backdrop coordinates when letterboxed.
    pub(crate) fn map_surface_coords(
        &self,
        console: u32,
        is_toplevel: bool,
        x: f64,
        y: f64,
    ) -> (f64, f64, u32, u32) {
        let Some(display) = self.surface(console) else {
            return (x, y, 0, 0);
        };
        if let Some(layer) = display.letterbox.as_ref() {
            let (dst_x, dst_y, dst_w, dst_h) = layer.rect;
            if is_toplevel {
                let mapped_x = (x - f64::from(dst_x)).clamp(0.0, f64::from(dst_w));
                let mapped_y = (y - f64::from(dst_y)).clamp(0.0, f64::from(dst_h));
                return (mapped_x, mapped_y, dst_w, dst_h);
            }
            return (x, y, dst_w, dst_h);
        }
        let (width, height) = if let Some(active) = display.active.as_ref() {
            let (bw, bh) = active.dimensions();
            let scale = choose_buffer_scale(bw, bh, display.output_scale);
            let scale = u32::try_from(scale).unwrap_or(1);
            (bw / scale, bh / scale)
        } else {
            (display.pending_width, display.pending_height)
        };
        (x, y, width, height)
    }

    /// Logical content dimensions for relative-pointer delta scaling on `console`.
    pub(crate) fn pointer_surface_dimensions(&self, console: u32) -> (u32, u32) {
        let (_, _, width, height) =
            self.map_surface_coords(console, self.pointer_surface_is_toplevel, 0.0, 0.0);
        (width, height)
    }

    /// Forgets the console's imports: what they would show has been replaced.
    fn drop_dmabuf_imports(&mut self, console: u32) {
        if let Some(slot) = console_slot(console) {
            self.dmabuf_imports[slot] = DmabufImports::default();
        }
    }

    /// Whether damage to the console's DMA-BUF is for a buffer the surface does not hold: one
    /// still being imported, which is then shown whole, or one that was refused.
    fn dmabuf_update_blocked(&self, console: u32) -> bool {
        console_slot(console).is_some_and(|slot| {
            let imports = &self.dmabuf_imports[slot];
            imports.refused || imports.importing.is_some()
        })
    }

    /// The damage of an `UpdateDMABUF`. QEMU passes on the rectangle the guest flushed, for a
    /// virgl resource in the whole buffer's coordinates, to every console that shows a part of
    /// it, and for a blob in the console's own; a buffer stored bottom up counts its rows from
    /// the other end. Only where the console shows all of a buffer stored top down do they
    /// agree: any other is damaged whole.
    fn dmabuf_damage(&self, console: u32, damage: Damage) -> Damage {
        match self
            .surface(console)
            .and_then(|display| display.active.as_ref())
        {
            Some(active) if active.crop().is_some() || active.is_y_inverted() => {
                let (width, height) = active.dimensions();
                (0, 0, width as i32, height as i32)
            }
            _ => damage,
        }
    }

    fn dmabuf_format_supported(&self, fourcc: u32, modifier: u64) -> bool {
        if !self.dmabuf_modifiers.is_empty() {
            return self.dmabuf_modifiers.contains(&(fourcc, modifier));
        }
        if !self.dmabuf_formats.is_empty() {
            return self.dmabuf_formats.contains(&fourcc);
        }
        // Fallback when no format/modifier events arrived (e.g. compositor bound below v3 or
        // mocked in tests): defer acceptance to asynchronous `params.create()`.
        true
    }

    fn surface(&self, console: u32) -> Option<&DisplaySurface> {
        console_slot(console).and_then(|slot| self.surfaces[slot].as_ref())
    }

    fn surface_mut(&mut self, console: u32) -> Option<&mut DisplaySurface> {
        console_slot(console).and_then(|slot| self.surfaces[slot].as_mut())
    }

    fn output_of(&self, console: u32) -> Option<&OutputInfo> {
        match console {
            0 => self.outputs.first(),
            _ => {
                let name = self.secondary_output?;
                self.outputs.iter().find(|info| info.name == name)
            }
        }
    }

    /// Tells the guest of every screen that is another than it was last told of.
    pub(crate) fn announce_screens(&mut self) {
        self.announce_screen(0);
        self.announce_screen(1);
    }

    /// Tells the guest of the console's screen where it is another than it was last told of.
    fn announce_screen(&mut self, console: u32) {
        let told = console_slot(console).map_or(0, |slot| self.densities[slot]);
        let output = self.output_of(console);
        let dpi = match told {
            0 => output.map_or(0, OutputInfo::dpi),
            told => told,
        };
        let refresh = output.and_then(|info| info.mode).map_or(0, |mode| mode.2);
        let Some(display) = self.surface_mut(console) else {
            return;
        };
        let (width, height) = display.requested_physical_size();
        let screen = Screen {
            width,
            height,
            dpi,
            refresh,
        };
        if display.configured && width > 0 && height > 0 && display.announced != Some(screen) {
            display.announced = Some(screen);
            self.emit_input(InputEvent::Resize { console, screen });
        }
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
                self.drop_dmabuf_imports(console);
                let damage = self.take_scanout_damage(console, damage);
                self.handle_scanout_map(
                    console, fd, backing_id, offset, width, height, stride, format, damage, queue,
                );
            }
            DisplayEvent::UpdateMap { console, damage } => {
                self.damage_active(console, damage, true, queue);
            }
            DisplayEvent::ScanoutInline {
                console,
                width,
                height,
                stride,
                format,
                data,
            } => {
                self.drop_dmabuf_imports(console);
                self.clear_damage(console);
                self.handle_scanout_inline(console, width, height, stride, format, &data, queue);
            }
            DisplayEvent::UpdateInline {
                console,
                damage,
                stride,
                format,
                data,
            } => self.handle_update_inline(console, damage, stride, format, &data, queue),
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
                let (Ok(backing_width), Ok(backing_height)) =
                    (i32::try_from(backing_width), i32::try_from(backing_height))
                else {
                    return;
                };
                self.handle_dmabuf(
                    console,
                    DmabufScanout {
                        fds,
                        offsets,
                        strides,
                        shown: (x, y, width, height),
                        backing: (backing_width, backing_height),
                        fourcc,
                        modifier,
                        y0_top,
                    },
                    queue,
                );
            }
            DisplayEvent::UpdateDmabuf { console, damage } => {
                if !self.dmabuf_update_blocked(console) {
                    let damage = self.dmabuf_damage(console, damage);
                    self.damage_active(console, damage, true, queue);
                }
            }
            DisplayEvent::CursorDefine {
                console,
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => {
                let Some(slot) = console_slot(console) else {
                    return;
                };
                self.define_cursor(slot, (width, height), (hot_x, hot_y), &data, queue);
                self.apply_cursor_of(console);
            }
            DisplayEvent::CursorVisible { console, visible } => {
                if let Some(slot) = console_slot(console) {
                    self.cursors[slot].visible = visible;
                    self.apply_cursor_of(console);
                }
            }
            DisplayEvent::Disable { console } => self.disable(console),
        }
    }

    fn ensure_black_buffer(&mut self, queue: &QueueHandle<Self>) {
        if self.black_buffer.is_some() {
            return;
        }
        if let Some(single_pixel) = self.single_pixel.as_ref() {
            let buffer =
                single_pixel.create_u32_rgba_buffer(0, 0, 0, u32::MAX, queue, new_buffer_busy());
            self.black_buffer = Some(BackdropBuffer::SinglePixel(buffer));
            return;
        }
        if let Some(shm) = self.shm.as_ref()
            && let Ok(mut buffer) =
                InlineShmBuffer::allocate(shm, 1, 1, wl_shm::Format::Xrgb8888, queue)
        {
            buffer.mapping.as_mut_slice().fill(0);
            self.black_buffer = Some(BackdropBuffer::Shm(buffer));
        }
    }

    fn commit_console(&mut self, console: u32, damage: &[Damage], queue: &QueueHandle<Self>) {
        let Some(slot) = console_slot(console) else {
            return;
        };
        let needs_black = self.surfaces[slot]
            .as_ref()
            .is_some_and(DisplaySurface::needs_letterbox);
        if needs_black {
            self.ensure_black_buffer(queue);
        }
        let compositor = self.compositor.as_ref();
        let subcompositor = self.subcompositor.as_ref();
        let viewporter = self.viewporter.as_ref();
        let black_buffer = self.black_buffer.as_ref().map(BackdropBuffer::wl_buffer);
        if let Some(display) = self.surfaces[slot].as_mut() {
            display.commit_damage(
                damage,
                CommitEnv {
                    console,
                    compositor,
                    subcompositor,
                    viewporter,
                    black_buffer,
                },
                queue,
            );
        }
    }

    /// Commits all damage collected during one fairly selected display batch.
    pub(crate) fn flush_damage(&mut self, queue: &QueueHandle<Self>) {
        for console in 0..2_u32 {
            let Some(slot) = console_slot(console) else {
                continue;
            };
            let damage = std::mem::take(&mut self.deferred_damage[slot]);
            if damage.is_empty() {
                continue;
            }
            self.commit_console(console, &damage, queue);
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

    fn damage_active(
        &mut self,
        console: u32,
        damage: Damage,
        defer: bool,
        queue: &QueueHandle<Self>,
    ) {
        let Some(slot) = console_slot(console) else {
            return;
        };
        let Some(display) = self.surfaces[slot].as_ref() else {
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
            self.commit_console(console, &[damage], queue);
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
        // A frame that starts within a row is part of a wider framebuffer. The buffer then takes
        // whole rows, which is all a pool holds of them, and the viewport shows the part.
        let left = scanout_left_bytes(offset, width, stride);
        let (offset, buffer_width, crop) = if left == 0 {
            (offset, width, None)
        } else {
            (
                offset - left,
                stride / 4,
                Some((left / 4, 0, width, height)),
            )
        };
        if crop.is_some() && self.viewporter.is_none() {
            warn!(
                target: "wayland",
                "console {console} shares its framebuffer and requires wp_viewporter"
            );
            return;
        }
        let (Some(format), Some(size)) =
            (native_wl_format(format), pool_size(offset, height, stride))
        else {
            return;
        };
        let (Ok(offset), Ok(buffer_width), Ok(height_i32), Ok(stride)) = (
            i32::try_from(offset),
            i32::try_from(buffer_width),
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
            width: buffer_width,
            height: height_i32,
            stride,
            format,
        };
        if let Some(pool) = self.scanout_pools[slot]
            .as_mut()
            .filter(|pool| pool.backing_id == backing_id)
        {
            let (buffer, busy) = pool.buffer_for(key, size, queue);
            self.install_buffer(
                console,
                ActiveBuffer::Map {
                    buffer,
                    busy,
                    width,
                    height,
                    crop,
                },
                damage,
                queue,
            );
            return;
        }
        let pool = shm.create_pool(fd.as_fd(), size, queue, ());
        let mut cached = ScanoutMapPool::new(fd, backing_id, pool, size);
        let (buffer, busy) = cached.buffer_for(key, size, queue);
        self.install_buffer(
            console,
            ActiveBuffer::Map {
                buffer,
                busy,
                width,
                height,
                crop,
            },
            damage,
            queue,
        );
        if let Some(old) = self.scanout_pools[slot].replace(cached) {
            old.destroy();
        }
        debug!(
            target: "wayland",
            "console {console} shared-memory scanout pool attached ({width}x{height})"
        );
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
        let Some(shm) = self.shm.clone() else {
            return;
        };
        if let Some(display) = self.surface_mut(console)
            && let Some(ActiveBuffer::Inline(pair)) = display.active.as_mut()
            && pair.matches(width, height, wl_format)
        {
            blit_rows(
                format,
                data,
                stride as usize,
                pair.writable(Some(&shm), queue, false),
                width as usize * 4,
                0,
                0,
                width as usize,
                height as usize,
            );
            if !pair.is_pending() {
                self.commit_console(console, &[(0, 0, width as i32, height as i32)], queue);
            }
            return;
        }
        let mut buffer = match InlineShmBuffer::allocate(&shm, width, height, wl_format, queue) {
            Ok(buffer) => buffer,
            Err(error) => {
                warn!(
                    target: "wayland",
                    "console {console} inline scanout allocation failed: {error}"
                );
                return;
            }
        };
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
        self.install_buffer(
            console,
            ActiveBuffer::Inline(Box::new(InlineShmPair::new(buffer))),
            None,
            queue,
        );
    }

    fn handle_update_inline(
        &mut self,
        console: u32,
        damage: Damage,
        stride: u32,
        format: u32,
        data: &[u8],
        queue: &QueueHandle<Self>,
    ) {
        let shm = self.shm.clone();
        let Some(slot) = console_slot(console) else {
            return;
        };
        let shown = match self.surfaces[slot].as_mut() {
            Some(display) => display.active.as_mut(),
            None => self.pending_buffers[slot].as_mut(),
        };
        let Some(ActiveBuffer::Inline(pair)) = shown else {
            return;
        };
        let (buf_w, buf_h) = pair.dimensions();
        let Some((x, y, width, height)) = clamp_damage(damage, buf_w, buf_h) else {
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
            pair.writable(shm.as_ref(), queue, true),
            buf_w as usize * 4,
            x as usize,
            y as usize,
            width as usize,
            height as usize,
        );
        if !pair.is_pending() && !self.deferred_damage[slot].contains(&(x, y, width, height)) {
            self.deferred_damage[slot].push((x, y, width, height));
        }
    }

    fn handle_dmabuf(&mut self, console: u32, scanout: DmabufScanout, queue: &QueueHandle<Self>) {
        let Some(slot) = console_slot(console) else {
            return;
        };
        self.dmabuf_imports[slot].refused = true;
        if !self.has_dmabuf() {
            self.warn_refused("the compositor takes none");
            return;
        }
        if !self.dmabuf_format_supported(scanout.fourcc, scanout.modifier) {
            self.warn_refused(&format!(
                "the compositor does not take format 0x{:08x} with modifier 0x{:016x}",
                scanout.fourcc, scanout.modifier
            ));
            return;
        }
        if scanout.cropped() && self.viewporter.is_none() {
            self.warn_refused("a part of one needs the compositor's wp_viewporter");
            return;
        }
        self.dmabuf_imports[slot].refused = false;
        if self.dmabuf_imports[slot].importing.is_some() {
            self.dmabuf_imports[slot].waiting = Some(scanout);
        } else {
            self.import_dmabuf(slot, scanout, queue);
        }
    }

    /// Says that the guest's GPU buffers are not shown and why, once for each reason: a guest hands
    /// one over with every frame it draws.
    fn warn_refused(&mut self, why: &str) {
        static SAID: Seldom = Seldom::new();
        if self.dmabuf_warned != why && SAID.may() {
            why.clone_into(&mut self.dmabuf_warned);
            warn!(
                target: "wayland",
                "the guest's GPU buffers are not shown: {why}. Name the render node of QEMU's \
                 display in SELKIES_RENDER_DRI and SELKIES_ENCODE_DRI, or run it with gl=off"
            );
        }
    }

    /// Asks the compositor for a `wl_buffer` of the scanout. `create` rather than
    /// `create_immed`, so a refused DMA-BUF is answered `failed` and never attached.
    fn import_dmabuf(&mut self, slot: usize, scanout: DmabufScanout, queue: &QueueHandle<Self>) {
        let Some(dmabuf) = self.dmabuf.as_ref() else {
            return;
        };
        self.next_dmabuf_id = self.next_dmabuf_id.wrapping_add(1);
        let params = dmabuf.create_params(queue, self.next_dmabuf_id);
        let planes = scanout
            .fds
            .iter()
            .zip(&scanout.offsets)
            .zip(&scanout.strides);
        for (index, ((fd, &offset), &stride)) in (0..).zip(planes) {
            params.add(
                fd.as_fd(),
                index,
                offset,
                stride,
                (scanout.modifier >> 32) as u32,
                scanout.modifier as u32,
            );
        }
        // `y0_top` becomes a buffer transform on the surface, which direct scanout checks see;
        // the `y_invert` flag is one few compositors take.
        params.create(
            scanout.backing.0,
            scanout.backing.1,
            scanout.fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        self.dmabuf_imports[slot].importing = Some((self.next_dmabuf_id, scanout));
    }

    /// The console and scanout of a finished import, unless something replaced it meanwhile.
    /// The scanout waiting behind it is sent on its way.
    fn finish_dmabuf_import(
        &mut self,
        id: u64,
        queue: &QueueHandle<Self>,
    ) -> Option<(usize, DmabufScanout)> {
        let slot = self
            .dmabuf_imports
            .iter()
            .position(|imports| imports.importing.as_ref().is_some_and(|(i, _)| *i == id))?;
        let (_, scanout) = self.dmabuf_imports[slot].importing.take()?;
        if let Some(next) = self.dmabuf_imports[slot].waiting.take() {
            self.import_dmabuf(slot, next, queue);
        }
        Some((slot, scanout))
    }

    fn install_buffer(
        &mut self,
        console: u32,
        buffer: ActiveBuffer,
        damage: Option<Damage>,
        queue: &QueueHandle<Self>,
    ) {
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
        self.commit_console(
            console,
            &[damage.unwrap_or((0, 0, width as i32, height as i32))],
            queue,
        );
    }

    fn disable(&mut self, console: u32) {
        self.drop_dmabuf_imports(console);
        self.clear_damage(console);
        if let Some(slot) = console_slot(console) {
            if let Some(buffer) = self.pending_buffers[slot].take() {
                buffer.destroy();
            }
            if let Some(pool) = self.scanout_pools[slot].take() {
                pool.destroy();
            }
        }
        let output = self
            .outputs
            .get(usize::try_from(console).unwrap_or(0))
            .map(|o| o.output.clone());
        if let Some(display) = self.surface_mut(console) {
            if let Some(layer) = display.letterbox.take() {
                layer.destroy();
            }
            if let Some(active) = display.active.take() {
                active.destroy();
            }
            display.opaque_size = None;
            display.backdrop_size = None;
            display.viewport_cropped = false;
            if display.configured {
                // Per xdg-shell, committing a null buffer unmaps the toplevel and resets its
                // configure state. Request a fresh configure immediately so the next scanout
                // (such as a guest VGA -> KMS mode switch) re-maps only after ack_configure.
                display.configured = false;
                display.needs_commit = false;
                if let Some(viewport) = display.viewport.as_ref() {
                    viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                    viewport.set_destination(-1, -1);
                }
                display.surface.attach(None, 0, 0);
                display.surface.commit();
                display.toplevel.set_fullscreen(output.as_ref());
                display.surface.commit();
            }
        }
    }

    fn define_cursor(
        &mut self,
        slot: usize,
        (width, height): (i32, i32),
        (hot_x, hot_y): (i32, i32),
        data: &[u8],
        queue: &QueueHandle<Self>,
    ) {
        let cursor = &mut self.cursors[slot];
        let (Ok(width_u32), Ok(height_u32)) = (u32::try_from(width), u32::try_from(height)) else {
            return;
        };
        if width_u32 == 0 || height_u32 == 0 {
            if let Some(old) = cursor.buffer.take() {
                old.destroy();
            }
            cursor.visible = false;
            return;
        }
        let (Some(compositor), Some(shm)) = (self.compositor.as_ref(), self.shm.as_ref()) else {
            return;
        };
        let format = wl_shm::Format::Argb8888;
        if !cursor
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.matches(width_u32, height_u32, format))
        {
            match InlineShmBuffer::allocate(shm, width_u32, height_u32, format, queue) {
                Ok(buffer) => {
                    if let Some(old) = cursor.buffer.replace(buffer) {
                        old.destroy();
                    }
                }
                Err(error) => {
                    warn!(target: "wayland", "cursor allocation failed: {error}");
                    return;
                }
            }
        }
        let Some(buffer) = cursor.buffer.as_mut() else {
            return;
        };
        premultiply_cursor(data, buffer.mapping.as_mut_slice());
        let surface = cursor
            .surface
            .get_or_insert_with(|| compositor.create_surface(queue, u32::MAX));
        surface.attach(Some(&buffer.buffer), 0, 0);
        damage_surface(surface, 0, 0, width, height);
        surface.commit();
        cursor.hotspot = (hot_x.clamp(0, width - 1), hot_y.clamp(0, height - 1));
        cursor.visible = true;
    }

    /// Shows the cursor of `console` where the pointer is on it.
    fn apply_cursor_of(&self, console: u32) {
        if console == self.pointer_console {
            self.apply_cursor();
        }
    }

    /// Shows the cursor of the console the pointer is on.
    pub(crate) fn apply_cursor(&self) {
        let (Some(pointer), Some(serial), Some(slot)) = (
            self.pointer.as_ref(),
            self.pointer_enter_serial,
            console_slot(self.pointer_console),
        ) else {
            return;
        };
        let cursor = &self.cursors[slot];
        if cursor.visible && cursor.buffer.is_some() {
            let (x, y) = cursor.hotspot;
            pointer.set_cursor(serial, cursor.surface.as_ref(), x, y);
        } else {
            pointer.set_cursor(serial, None, 0, 0);
        }
    }

    /// The console's picture stays for when a display is back: a guest that went on drawing
    /// announces nothing new then.
    fn close_secondary(&mut self) {
        if let Some(mut display) = self.surfaces[1].take() {
            if let Some(buffer) = display.active.take()
                && let Some(old) = self.pending_buffers[1].replace(buffer)
            {
                old.destroy();
            }
            display.destroy();
        }
        self.secondary_output = None;
        if self.keyboard_console == 1 {
            self.keyboard_console = 0;
        }
        if self.pointer_console == 1 {
            self.pointer_console = 0;
        }
        self.emit_input(InputEvent::DisableOutput { console: 1 });
    }
}

impl Drop for WaylandState {
    fn drop(&mut self) {
        self.clipboard.destroy();
        if let Some(pointer) = self.relative_pointer.take() {
            pointer.destroy();
        }
        if let Some(touch) = self.touch.take() {
            touch.release();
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
        for buffer in self.cursors.iter_mut().flat_map(|c| c.buffer.take()) {
            buffer.destroy();
        }
        if let Some(black) = self.black_buffer.take() {
            black.destroy();
        }
    }
}

enum BackdropBuffer {
    SinglePixel(WlBuffer),
    Shm(InlineShmBuffer),
}

impl BackdropBuffer {
    fn wl_buffer(&self) -> &WlBuffer {
        match self {
            Self::SinglePixel(buffer) => buffer,
            Self::Shm(buffer) => &buffer.buffer,
        }
    }

    fn destroy(self) {
        match self {
            Self::SinglePixel(buffer) => buffer.destroy(),
            Self::Shm(buffer) => buffer.destroy(),
        }
    }
}

struct CommitEnv<'a> {
    console: u32,
    compositor: Option<&'a WlCompositor>,
    subcompositor: Option<&'a WlSubcompositor>,
    viewporter: Option<&'a WpViewporter>,
    black_buffer: Option<&'a WlBuffer>,
}

/// Child subsurface used only when the guest buffer dimensions differ from the configured
/// Wayland output size, keeping the guest centered with aspect-preserving letterboxing.
struct LetterboxLayer {
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: WpViewport,
    rect: (i32, i32, u32, u32),
    viewport_cropped: bool,
    opaque_size: Option<(i32, i32)>,
    active_y_invert: bool,
}

impl LetterboxLayer {
    fn destroy(self) {
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

/// One xdg-toplevel and its current buffer.
pub(crate) struct DisplaySurface {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    viewport: Option<WpViewport>,
    viewport_cropped: bool,
    backdrop_size: Option<(u32, u32)>,
    letterbox: Option<LetterboxLayer>,
    opaque_size: Option<(i32, i32)>,
    output_scale: i32,
    active_buffer_scale: i32,
    active_y_invert: bool,
    configured: bool,
    pending_width: u32,
    pending_height: u32,
    configured_width: u32,
    configured_height: u32,
    /// The screen the guest was last told of.
    announced: Option<Screen>,
    needs_commit: bool,
    active: Option<ActiveBuffer>,
}

impl DisplaySurface {
    fn content_surface_matches(&self, surface: &WlSurface) -> bool {
        self.letterbox
            .as_ref()
            .is_some_and(|layer| layer.surface.id() == surface.id())
    }

    fn needs_letterbox(&self) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        if !self.configured || self.configured_width == 0 || self.configured_height == 0 {
            return false;
        }
        let (buf_w, buf_h) = active.dimensions();
        let scale =
            u32::try_from(choose_buffer_scale(buf_w, buf_h, self.output_scale)).unwrap_or(1);
        buf_w / scale != self.configured_width || buf_h / scale != self.configured_height
    }

    fn requested_physical_size(&self) -> (u32, u32) {
        let scale = u32::try_from(self.output_scale.max(1)).unwrap_or(1);
        (
            self.configured_width.saturating_mul(scale),
            self.configured_height.saturating_mul(scale),
        )
    }

    fn commit_damage(
        &mut self,
        damage: &[Damage],
        env: CommitEnv<'_>,
        queue: &QueueHandle<WaylandState>,
    ) {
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
        let (buf_w, buf_h) = active.dimensions();
        let y_invert = active.is_y_inverted();
        let target_scale = choose_buffer_scale(buf_w, buf_h, self.output_scale);
        let scale_u32 = u32::try_from(target_scale).unwrap_or(1);
        let logical_w = buf_w / scale_u32;
        let logical_h = buf_h / scale_u32;

        let want_letterbox = self.configured_width > 0
            && self.configured_height > 0
            && (logical_w != self.configured_width || logical_h != self.configured_height)
            && self.viewport.is_some()
            && env.compositor.is_some()
            && env.subcompositor.is_some()
            && env.viewporter.is_some()
            && env.black_buffer.is_some();

        if want_letterbox {
            self.commit_letterboxed(damage, env, buf_w, buf_h, y_invert, queue);
            return;
        }

        let leaving_letterbox = self.letterbox.take().map(LetterboxLayer::destroy).is_some();
        if leaving_letterbox {
            self.backdrop_size = None;
            self.opaque_size = None;
            if let Some(viewport) = self.viewport.as_ref() {
                viewport.set_destination(-1, -1);
            }
        }

        if y_invert != self.active_y_invert {
            self.surface.set_buffer_transform(if y_invert {
                wl_output::Transform::Flipped180
            } else {
                wl_output::Transform::Normal
            });
            self.active_y_invert = y_invert;
        }
        // A buffer scale divides the whole buffer, which it need not fit, and the viewport's
        // source with it; the viewport's destination scales a cropped one alone.
        let buffer_scale = if active.crop().is_some() {
            1
        } else {
            target_scale
        };
        if buffer_scale != self.active_buffer_scale {
            self.surface.set_buffer_scale(buffer_scale);
            self.active_buffer_scale = buffer_scale;
            self.opaque_size = None;
        }
        let logical_w_i32 = i32::try_from(logical_w).unwrap_or(0);
        let logical_h_i32 = i32::try_from(logical_h).unwrap_or(0);

        if let Some(viewport) = self.viewport.as_ref() {
            if let Some((x, y, width, height)) = active.crop() {
                let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
                    i32::try_from(x),
                    i32::try_from(y),
                    i32::try_from(width),
                    i32::try_from(height),
                ) else {
                    return;
                };
                viewport.set_source(
                    f64::from(x),
                    f64::from(y),
                    f64::from(width),
                    f64::from(height),
                );
                viewport.set_destination(logical_w_i32.max(1), logical_h_i32.max(1));
                self.viewport_cropped = true;
            } else if self.viewport_cropped {
                // wp_viewport requires all four coordinates to be -1.0 to unset source.
                viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                viewport.set_destination(-1, -1);
                self.viewport_cropped = false;
            }
        }

        // Explicitly mark the surface opaque so compositors can direct-scanout ARGB/ABGR
        // DMA-BUFs and SHM buffers without compositing.
        if logical_w_i32 > 0
            && logical_h_i32 > 0
            && self.opaque_size != Some((logical_w_i32, logical_h_i32))
            && let Some(compositor) = env.compositor
        {
            let region = compositor.create_region(queue, ());
            region.add(0, 0, logical_w_i32, logical_h_i32);
            self.surface.set_opaque_region(Some(&region));
            region.destroy();
            self.opaque_size = Some((logical_w_i32, logical_h_i32));
        }

        let (buffer, busy) = active.buffer_and_busy();
        let (crop_x, crop_y) = active.crop_origin();
        busy.store(true, Ordering::Release);
        self.surface.attach(Some(buffer), 0, 0);
        for &(x, y, width, height) in damage {
            damage_surface(
                &self.surface,
                x.saturating_add(crop_x),
                y.saturating_add(crop_y),
                width,
                height,
            );
        }
        self.surface.commit();
    }

    fn commit_letterboxed(
        &mut self,
        damage: &[Damage],
        env: CommitEnv<'_>,
        buf_w: u32,
        buf_h: u32,
        y_invert: bool,
        queue: &QueueHandle<WaylandState>,
    ) {
        let (
            Some(active),
            Some(parent_viewport),
            Some(compositor),
            Some(subcompositor),
            Some(viewporter),
            Some(black_buffer),
        ) = (
            self.active.as_ref(),
            self.viewport.as_ref(),
            env.compositor,
            env.subcompositor,
            env.viewporter,
            env.black_buffer,
        )
        else {
            return;
        };

        let out_w = self.configured_width;
        let out_h = self.configured_height;
        let rect = fit_rect(buf_w, buf_h, out_w, out_h);
        let (dst_x, dst_y, dst_w, dst_h) = rect;
        let dst_w_i32 = i32::try_from(dst_w).unwrap_or(1).max(1);
        let dst_h_i32 = i32::try_from(dst_h).unwrap_or(1).max(1);
        let out_w_i32 = i32::try_from(out_w).unwrap_or(1).max(1);
        let out_h_i32 = i32::try_from(out_h).unwrap_or(1).max(1);

        let mut parent_dirty = self.backdrop_size != Some((out_w, out_h));
        let layer = self.letterbox.get_or_insert_with(|| {
            parent_dirty = true;
            let surface = compositor.create_surface(queue, env.console);
            let subsurface = subcompositor.get_subsurface(&surface, &self.surface, queue, ());
            subsurface.set_desync();
            let viewport = viewporter.get_viewport(&surface, queue, ());
            LetterboxLayer {
                surface,
                subsurface,
                viewport,
                rect: (0, 0, 0, 0),
                viewport_cropped: false,
                opaque_size: None,
                active_y_invert: false,
            }
        });

        if layer.rect != rect {
            layer.subsurface.set_position(dst_x, dst_y);
            layer.rect = rect;
            parent_dirty = true;
        }
        if y_invert != layer.active_y_invert {
            layer.surface.set_buffer_transform(if y_invert {
                wl_output::Transform::Flipped180
            } else {
                wl_output::Transform::Normal
            });
            layer.active_y_invert = y_invert;
        }
        if let Some((x, y, width, height)) = active.crop() {
            if let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
                i32::try_from(x),
                i32::try_from(y),
                i32::try_from(width),
                i32::try_from(height),
            ) {
                layer.viewport.set_source(
                    f64::from(x),
                    f64::from(y),
                    f64::from(width),
                    f64::from(height),
                );
                layer.viewport_cropped = true;
            }
        } else if layer.viewport_cropped {
            layer.viewport.set_source(-1.0, -1.0, -1.0, -1.0);
            layer.viewport_cropped = false;
        }
        layer.viewport.set_destination(dst_w_i32, dst_h_i32);

        if layer.opaque_size != Some((dst_w_i32, dst_h_i32)) {
            let region = compositor.create_region(queue, ());
            region.add(0, 0, dst_w_i32, dst_h_i32);
            layer.surface.set_opaque_region(Some(&region));
            region.destroy();
            layer.opaque_size = Some((dst_w_i32, dst_h_i32));
        }

        let (buffer, busy) = active.buffer_and_busy();
        let (crop_x, crop_y) = active.crop_origin();
        busy.store(true, Ordering::Release);
        layer.surface.attach(Some(buffer), 0, 0);
        for &(x, y, width, height) in damage {
            damage_surface(
                &layer.surface,
                x.saturating_add(crop_x),
                y.saturating_add(crop_y),
                width,
                height,
            );
        }
        layer.surface.commit();

        if parent_dirty {
            if self.active_y_invert {
                self.surface
                    .set_buffer_transform(wl_output::Transform::Normal);
                self.active_y_invert = false;
            }
            if self.active_buffer_scale != 1 {
                self.surface.set_buffer_scale(1);
                self.active_buffer_scale = 1;
            }
            if self.viewport_cropped {
                parent_viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                self.viewport_cropped = false;
            }
            parent_viewport.set_destination(out_w_i32, out_h_i32);
            if self.opaque_size != Some((out_w_i32, out_h_i32)) {
                let region = compositor.create_region(queue, ());
                region.add(0, 0, out_w_i32, out_h_i32);
                self.surface.set_opaque_region(Some(&region));
                region.destroy();
                self.opaque_size = Some((out_w_i32, out_h_i32));
            }
            self.surface.attach(Some(black_buffer), 0, 0);
            damage_surface(&self.surface, 0, 0, 1, 1);
            self.surface.commit();
            self.backdrop_size = Some((out_w, out_h));
        }
    }

    fn destroy(mut self) {
        if let Some(layer) = self.letterbox.take() {
            layer.destroy();
        }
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

/// Computes the centered, aspect-preserving destination rectangle `(x, y, width, height)` for a
/// guest framebuffer of `(src_w, src_h)` inside a Wayland output of `(out_w, out_h)`.
pub(crate) fn fit_rect(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> (i32, i32, u32, u32) {
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return (0, 0, out_w, out_h);
    }
    let lhs = u64::from(src_w) * u64::from(out_h);
    let rhs = u64::from(out_w) * u64::from(src_h);
    let (dst_w, dst_h) = if lhs >= rhs {
        let h = ((u64::from(out_w) * u64::from(src_h) + u64::from(src_w) / 2) / u64::from(src_w))
            .clamp(1, u64::from(out_h)) as u32;
        (out_w, h)
    } else {
        let w = ((u64::from(out_h) * u64::from(src_w) + u64::from(src_h) / 2) / u64::from(src_h))
            .clamp(1, u64::from(out_w)) as u32;
        (w, out_h)
    };
    let x = i32::try_from(out_w.saturating_sub(dst_w) / 2).unwrap_or(0);
    let y = i32::try_from(out_h.saturating_sub(dst_h) / 2).unwrap_or(0);
    (x, y, dst_w, dst_h)
}

/// Picks `output_scale` only when the guest buffer dimensions are evenly divisible by it,
/// matching Wayland's `wl_surface.set_buffer_scale` requirement.
pub(crate) fn choose_buffer_scale(width: u32, height: u32, output_scale: i32) -> i32 {
    let scale = output_scale.max(1);
    let scale_u32 = u32::try_from(scale).unwrap_or(1);
    if scale > 1 && width.is_multiple_of(scale_u32) && height.is_multiple_of(scale_u32) {
        scale
    } else {
        1
    }
}

enum ActiveBuffer {
    Map {
        buffer: WlBuffer,
        busy: BufferBusy,
        width: u32,
        height: u32,
        crop: Option<(u32, u32, u32, u32)>,
    },
    Inline(Box<InlineShmPair>),
    Dmabuf {
        _fds: Vec<OwnedFd>,
        buffer: WlBuffer,
        busy: BufferBusy,
        width: u32,
        height: u32,
        crop: Option<(u32, u32, u32, u32)>,
        /// The rows of the whole buffer.
        backing_height: u32,
        y0_top: bool,
    },
}

impl ActiveBuffer {
    /// QEMU's `y0_top` follows its OpenGL blit convention (`ui/gtk-egl.c`): `y0_top == false`
    /// stores row 0 at the top of the DMA-BUF (standard Wayland/DRM top-down, no flip), while
    /// `y0_top == true` stores row 0 at the bottom and needs `wl_output::Transform::Flipped180`.
    fn is_y_inverted(&self) -> bool {
        matches!(self, Self::Dmabuf { y0_top: true, .. })
    }
    fn buffer_and_busy(&self) -> (&WlBuffer, &BufferBusy) {
        match self {
            Self::Map { buffer, busy, .. } | Self::Dmabuf { buffer, busy, .. } => (buffer, busy),
            Self::Inline(pair) => pair.front_buffer(),
        }
    }

    /// The part of the buffer the console shows, where that is not all of it.
    fn crop(&self) -> Option<(u32, u32, u32, u32)> {
        match self {
            Self::Map { crop, .. } | Self::Dmabuf { crop, .. } => *crop,
            Self::Inline(_) => None,
        }
    }

    /// Where that part begins in the buffer as it lies in memory, as damage is counted: from the
    /// other end where the buffer is stored bottom up, whose crop is of the picture turned over.
    fn crop_origin(&self) -> (i32, i32) {
        self.crop().map_or((0, 0), |(x, y, _, height)| {
            let row = match self {
                Self::Dmabuf {
                    y0_top: true,
                    backing_height,
                    ..
                } => backing_height.saturating_sub(y.saturating_add(height)),
                _ => y,
            };
            let place = |at| i32::try_from(at).unwrap_or(0);
            (place(x), place(row))
        })
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Map { width, height, .. } | Self::Dmabuf { width, height, .. } => {
                (*width, *height)
            }
            Self::Inline(pair) => pair.dimensions(),
        }
    }

    fn destroy(self) {
        match self {
            Self::Map { .. } => {}
            Self::Inline(pair) => pair.destroy(),
            Self::Dmabuf { buffer, .. } => buffer.destroy(),
        }
    }
}

fn damage_surface(surface: &WlSurface, x: i32, y: i32, width: i32, height: i32) {
    if surface.version() >= 4 {
        surface.damage_buffer(x, y, width, height);
    } else {
        surface.damage(x, y, width, height);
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
                    let seat_version = version.min(9);
                    state.has_pointer_frame = seat_version >= 5;
                    state.seat = Some(registry.bind(name, seat_version, queue, ()));
                    state.ensure_data_control(queue);
                }
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), queue, name);
                    state.outputs.push(OutputInfo {
                        name,
                        output,
                        scale: 1,
                        mode: None,
                        width_mm: 0,
                    });
                    if let Err(error) = state.maybe_init_secondary(queue) {
                        warn!(
                            target: "wayland",
                            "secondary surface initialization failed: {error}"
                        );
                    }
                }
                "zwp_linux_dmabuf_v1" => {
                    // Bind at v3 max so both v3 and v4+ compositors emit legacy `format`/`modifier`
                    // events on bind, populating our format filter without requiring v4 feedback
                    // memfd table parsing.
                    state.dmabuf = Some(registry.bind(name, version.min(3), queue, ()));
                }
                "wp_viewporter" => {
                    state.viewporter = Some(registry.bind(name, version.min(1), queue, ()));
                }
                "wl_subcompositor" => {
                    state.subcompositor = Some(registry.bind(name, version.min(1), queue, ()));
                }
                "wp_single_pixel_buffer_manager_v1" => {
                    state.single_pixel = Some(registry.bind(name, version.min(1), queue, ()));
                }
                "zwp_relative_pointer_manager_v1" if state.relative_pointer_manager.is_none() => {
                    state.relative_pointer_manager =
                        Some(registry.bind(name, version.min(1), queue, ()));
                    state.ensure_relative_pointer(queue);
                }
                "ext_data_control_manager_v1"
                    if state.clipboard.is_enabled() && state.clipboard.manager.is_none() =>
                {
                    state.clipboard.manager = Some(registry.bind(name, version.min(1), queue, ()));
                    state.ensure_data_control(queue);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(index) = state.outputs.iter().position(|info| info.name == name) {
                    let info = state.outputs.remove(index);
                    if info.output.version() >= 3 {
                        info.output.release();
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

impl Dispatch<WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _output: &WlOutput,
        event: wl_output::Event,
        output_name: &u32,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        let Some(info) = state
            .outputs
            .iter_mut()
            .find(|info| info.name == *output_name)
        else {
            return;
        };
        match event {
            wl_output::Event::Scale { factor } => info.scale = factor.max(1),
            wl_output::Event::Geometry {
                physical_width,
                make,
                ..
            } => {
                // Selkies' own compositor has no screen, and gives the pixels its output began with.
                let width = if make == "Pixelflux" {
                    0
                } else {
                    physical_width
                };
                info.width_mm = u32::try_from(width).unwrap_or(0).min(100_000);
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                let side = |side: i32| u32::try_from(side).unwrap_or(0).min(MAX_DISPLAY_SIDE);
                let refresh = u32::try_from(refresh).unwrap_or(0);
                info.mode = Some((side(width), side(height), refresh));
            }
            wl_output::Event::Done => {
                let (scale, mode) = (info.scale, info.mode);
                let console = if state.output_of(0).is_some_and(|o| o.name == *output_name) {
                    0
                } else if state.secondary_output == Some(*output_name) {
                    1
                } else {
                    return;
                };
                let Some(display) = state.surface_mut(console) else {
                    return;
                };
                let scaled = std::mem::replace(&mut display.output_scale, scale) != scale;
                // A new size comes with the configure that follows, and what else changed too.
                let (width, height) = display.requested_physical_size();
                if scaled || mode.is_none_or(|(w, h, _)| (w, h) == (width, height)) {
                    state.announce_screen(console);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _surface: &WlSurface,
        event: wl_surface::Event,
        console: &u32,
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::Enter { output } = event
            && let Some(info) = state
                .outputs
                .iter()
                .find(|info| info.output.id() == output.id())
        {
            let scale = info.scale;
            if let Some(display) = state.surface_mut(*console) {
                display.output_scale = scale;
            }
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
        queue: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        proxy.ack_configure(serial);
        let console = *console;
        let mut recommit = None;
        if let Some(display) = state.surface_mut(console) {
            let first = !display.configured;
            display.configured = true;
            let changed = display.pending_width != display.configured_width
                || display.pending_height != display.configured_height;
            if display.pending_width > 0 && display.pending_height > 0 {
                display.configured_width = display.pending_width;
                display.configured_height = display.pending_height;
            }
            if (first || changed || display.needs_commit)
                && let Some(active) = display.active.as_ref()
            {
                let (width, height) = active.dimensions();
                display.needs_commit = false;
                recommit = Some((0, 0, width as i32, height as i32));
            }
        }
        if let Some(damage) = recommit {
            state.commit_console(console, &[damage], queue);
        }
        state.announce_screen(console);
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
            xdg_toplevel::Event::Close => {
                state.secondary_closed = true;
                state.close_secondary();
            }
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

impl Dispatch<WlBuffer, BufferBusy> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        busy: &BufferBusy,
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            busy.store(false, Ordering::Release);
            for console in 0..2 {
                if let Some(display) = state.surface_mut(console)
                    && let Some(ActiveBuffer::Inline(pair)) = display.active.as_mut()
                    && pair.resume_on(buffer)
                {
                    let (width, height) = pair.dimensions();
                    state.commit_console(console, &[(0, 0, width as i32, height as i32)], queue);
                    break;
                }
            }
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.dmabuf_formats.insert(format);
            }
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
                state.dmabuf_formats.insert(format);
                state.dmabuf_modifiers.insert((format, modifier));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, u64> for WaylandState {
    fn event(
        state: &mut Self,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        request_id: &u64,
        _connection: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        params.destroy();
        let finished = state.finish_dmabuf_import(*request_id, queue);
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                let Some((slot, scanout)) = finished else {
                    buffer.destroy();
                    return;
                };
                let busy = buffer
                    .data::<BufferBusy>()
                    .cloned()
                    .unwrap_or_else(new_buffer_busy);
                let (_, _, width, height) = scanout.shown;
                let crop = scanout.cropped().then_some(scanout.shown);
                debug!(
                    target: "wayland",
                    "console {slot} DMA-BUF scanout imported ({width}x{height}, cropped={})",
                    crop.is_some()
                );
                state.install_buffer(
                    slot as u32,
                    ActiveBuffer::Dmabuf {
                        _fds: scanout.fds,
                        buffer,
                        busy,
                        width,
                        height,
                        crop,
                        backing_height: u32::try_from(scanout.backing.1).unwrap_or(0),
                        y0_top: scanout.y0_top,
                    },
                    None,
                    queue,
                );
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                if let Some((slot, _)) = finished
                    && state.dmabuf_imports[slot].importing.is_none()
                {
                    state.dmabuf_imports[slot].refused = true;
                }
                state.warn_refused("the compositor could not import one");
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, new_buffer_busy()),
    ]);
}

delegate_noop!(WaylandState: ignore WlCompositor);
delegate_noop!(WaylandState: ignore WlRegion);
delegate_noop!(WaylandState: ignore WlShmPool);
delegate_noop!(WaylandState: ignore WlSubcompositor);
delegate_noop!(WaylandState: ignore WlSubsurface);
delegate_noop!(WaylandState: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(WaylandState: ignore WpViewporter);
delegate_noop!(WaylandState: ignore WpViewport);
delegate_noop!(WaylandState: ignore ZwpRelativePointerManagerV1);
delegate_noop!(WaylandState: ignore ExtDataControlManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_scale_only_applies_when_guest_dimensions_are_divisible() {
        assert_eq!(choose_buffer_scale(1920, 1080, 2), 2);
        assert_eq!(choose_buffer_scale(1921, 1080, 2), 1);
        assert_eq!(choose_buffer_scale(640, 480, 1), 1);
        assert_eq!(choose_buffer_scale(640, 480, 0), 1);
    }

    #[test]
    fn dmabuf_y0_top_matches_qemu_memory_orientation() {
        use wayland_client::Proxy;
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let connection = wayland_client::Connection::from_socket(stream).unwrap();
        let top_down = ActiveBuffer::Dmabuf {
            _fds: Vec::new(),
            buffer: WlBuffer::inert(connection.backend().downgrade()),
            busy: new_buffer_busy(),
            width: 1280,
            height: 800,
            crop: None,
            backing_height: 800,
            y0_top: false,
        };
        let bottom_up = ActiveBuffer::Dmabuf {
            _fds: Vec::new(),
            buffer: WlBuffer::inert(connection.backend().downgrade()),
            busy: new_buffer_busy(),
            width: 1280,
            height: 800,
            crop: None,
            backing_height: 800,
            y0_top: true,
        };
        assert!(!top_down.is_y_inverted());
        assert!(bottom_up.is_y_inverted());
    }

    #[test]
    fn fit_rect_preserves_aspect_ratio_and_centers_mismatched_guests() {
        assert_eq!(fit_rect(1920, 1080, 2560, 1280), (142, 0, 2276, 1280));
        assert_eq!(fit_rect(640, 480, 1920, 1080), (240, 0, 1440, 1080));
        assert_eq!(fit_rect(1920, 1080, 1920, 1200), (0, 60, 1920, 1080));
        assert_eq!(fit_rect(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
        // A width the guest's agent cut to a multiple of 8 is not stretched.
        assert_eq!(fit_rect(1496, 900, 1500, 900), (2, 0, 1496, 900));
    }

    #[test]
    fn dmabuf_format_filter_respects_advertised_modifiers_and_allows_v4_feedback_only() {
        let (sender, _receiver) = mpsc::channel(4);
        let mut state = WaylandState::new(1, sender, false, false);
        const XRGB8888: u32 = 0x3432_5258;
        const ARGB8888: u32 = 0x3432_5241;
        const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
        // Empty table (no legacy events received): defer rejection to async params.create().
        assert!(state.dmabuf_format_supported(XRGB8888, 0));

        // Once compositor advertises v3 modifiers, require exact (fourcc, modifier) match
        // (`DRM_FORMAT_MOD_INVALID` is implicit modifier, not a wildcard).
        state.dmabuf_formats.insert(XRGB8888);
        state.dmabuf_modifiers.insert((XRGB8888, 0));
        assert!(state.dmabuf_format_supported(XRGB8888, 0));
        assert!(!state.dmabuf_format_supported(XRGB8888, DRM_FORMAT_MOD_INVALID));
        assert!(!state.dmabuf_format_supported(XRGB8888, 1));
        assert!(!state.dmabuf_format_supported(ARGB8888, 0));

        state
            .dmabuf_modifiers
            .insert((XRGB8888, DRM_FORMAT_MOD_INVALID));
        assert!(state.dmabuf_format_supported(XRGB8888, DRM_FORMAT_MOD_INVALID));
    }

    #[test]
    fn update_dmabuf_is_suppressed_while_pending_or_after_rejection() {
        let (sender, _receiver) = mpsc::channel(4);
        let mut state = WaylandState::new(2, sender, false, false);
        assert!(!state.dmabuf_update_blocked(0));
        let scanout = DmabufScanout {
            fds: Vec::new(),
            offsets: Vec::new(),
            strides: Vec::new(),
            shown: (0, 0, 1920, 1080),
            backing: (1920, 1080),
            fourcc: 0x3432_5258,
            modifier: 0,
            y0_top: false,
        };
        state.dmabuf_imports[0].importing = Some((1, scanout));
        assert!(state.dmabuf_update_blocked(0));
        assert!(!state.dmabuf_update_blocked(1));
        // Another kind of scanout replaces what was on its way.
        state.drop_dmabuf_imports(0);
        assert!(!state.dmabuf_update_blocked(0));
        // A refused scanout keeps its damage off the surface until the next one.
        state.dmabuf_imports[0].refused = true;
        assert!(state.dmabuf_update_blocked(0));
        assert!(!state.dmabuf_update_blocked(1));
        state.drop_dmabuf_imports(0);
        assert!(!state.dmabuf_update_blocked(0));
    }
}
