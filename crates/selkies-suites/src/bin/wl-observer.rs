/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A Wayland client that reports what the seat tells it.
//!
//! `wl-observer SOCKET` maps an xdg_toplevel, fullscreen on one of the compositor's outputs, and
//! prints a JSON line per seat event it receives: `ptr_enter`/`ptr_motion` with the
//! surface-local position, `ptr_leave`, `ptr_button`, `ptr_axis`, `ptr_axis_source`,
//! `ptr_axis_stop`, `kbd_enter`, `kbd_leave`, `kbd_key`, `kbd_mods`, `keymap` with the path
//! of a copy of the keymap (removed when it ends), and a tablet tool's `tool_added` (its type),
//! `tool_proximity_in`, `tool_proximity_out`, `tool_down`, `tool_up`, `tool_motion`,
//! `tool_pressure` (0 to 65535), `tool_tilt`, `tool_rotation`, `tool_button` and
//! `tool_removed`, each with the tool's type, and `output_scale` with the integer scale its output
//! announces. `mapped` (its size, and whether the compositor chose it) is printed once the
//! surface shows, `done` when it ends.
//!
//! - `WLOBS_DURATION` seconds it runs (25), ending early on SIGTERM.
//! - `WLOBS_OUTPUT` the output, in announcement order, it goes fullscreen on (0).
//! - `WLOBS_MAXIMIZE=1` asks for a maximized window instead.
//! - `WLOBS_FILL` an ARGB8888 color (hex) the surface is painted; unset leaves it transparent.
//! - `WLOBS_BLOCK` rectangles painted over the fill, `x,y,w,h,argb` each, `;` between them, so
//!   the picture carries further known colors.
//! - `WLOBS_SCALE` how many pixels of its buffer make one of the surface, a whole number (1): 2
//!   paints a HiDPI output pixel for pixel, the blocks' rectangles then in the buffer's pixels.
//! - `WLOBS_FILL2` and `WLOBS_BLINK_MS` a second fill the surface alternates with on that period,
//!   so a damage-driven capture keeps receiving frames from an otherwise still screen.
//! - `WLOBS_TABLET=0` binds no tablet, as a client a pen reaches only as the pointer.
//! - `WLOBS_FRACTIONAL=1` puts a 16x16 subsurface on the window and a fractional scale object on
//!   each, as Firefox binds one on a subsurface, and prints `preferred_scale` (in 120ths) with the
//!   `surface` (`toplevel` or `subsurface`) it reached; `late` adds the subsurface and its object
//!   once the window shows, as a client adds a subsurface for a video.
//! - `WLOBS_CURSOR` a cursor it sets on pointer enter, `SIZE` or `SIZExSCALE`: a black SIZE-pixel
//!   square drawn from a buffer SCALE times as large, so the compositor shows this client's cursor
//!   rather than its own (Mutter shows none over a surface that sets none).
//! - `WLOBS_COPY` a text it copies at its first pointer press, as an application does, through
//!   `wl_data_device` and so with the press's serial. It prints `copied`, and a `selection` with
//!   the `text` of every plain-text selection it is offered, its own among them.
//!   `WLOBS_COPY_SECRET=1` marks that copy as a password manager marks one, with the
//!   `x-kde-passwordManagerHint` type beside the text, and takes it back once the text has been
//!   fetched, as such a manager clears its copy: it prints `dropped` then, and a `selection` only
//!   for what is offered after that.

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::Component;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::Value;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2, zwp_tablet_pad_v2, zwp_tablet_seat_v2, zwp_tablet_tool_v2, zwp_tablet_v2,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use selkies_suites::wayland::{self, emit};

#[derive(Default)]
struct Observer {
    configured: bool,
    asked: (i32, i32),
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    keymaps: Vec<std::path::PathBuf>,
    /// The cursor surface set on every pointer enter, with its buffer kept alive beside it.
    cursor: Option<(wl_surface::WlSurface, wl_buffer::WlBuffer)>,
    /// Each tablet tool's type, by the tool's protocol id.
    tools: std::collections::HashMap<u32, u32>,
    clipboard: Option<Clipboard>,
}

/// The seat's clipboard, and the text the first pointer press copies to it.
struct Clipboard {
    manager: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    text: String,
    copied: bool,
    /// The copy is marked a secret, and taken back once its text has been fetched.
    secret: bool,
    /// The source of the copy, until it is taken back.
    source: Option<wl_data_source::WlDataSource>,
    /// The secret copy was taken back.
    dropped: bool,
}

const TEXT_MIME: &str = "text/plain;charset=utf-8";
/// The type that marks a copy as a password manager's secret.
const SECRET_MIME: &str = "x-kde-passwordManagerHint";

impl Dispatch<wl_data_device::WlDataDevice, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::Selection { id: Some(offer) } = event {
            if state
                .clipboard
                .as_ref()
                .is_some_and(|c| c.secret && !c.dropped)
            {
                return;
            }
            let Ok((mut read, write)) = std::io::pipe() else {
                return;
            };
            offer.receive(TEXT_MIME.into(), write.as_fd());
            let _ = conn.flush();
            drop(write);
            // Off this thread, which serves the text where the selection is the observer's own.
            std::thread::spawn(move || {
                let mut text = String::new();
                if read.read_to_string(&mut text).is_ok() && !text.is_empty() {
                    emit("selection", &[("text", Value::from(text))]);
                }
            });
        }
    }

    wayland_client::event_created_child!(Observer, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for Observer {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let Some(clipboard) = state.clipboard.as_mut() else {
                    return;
                };
                let data = if mime_type == SECRET_MIME {
                    "secret"
                } else {
                    clipboard.text.as_str()
                };
                let _ = std::fs::File::from(fd).write_all(data.as_bytes());
                if clipboard.secret && !clipboard.dropped && mime_type == TEXT_MIME {
                    clipboard.dropped = true;
                    if let Some(source) = clipboard.source.take() {
                        source.destroy();
                    }
                    emit("dropped", &[]);
                }
            }
            wl_data_source::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
}

fn raw<T: Into<u32>>(value: WEnum<T>) -> u32 {
    match value {
        WEnum::Value(v) => v.into(),
        WEnum::Unknown(u) => u,
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Observer {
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

impl Dispatch<wl_seat::WlSeat, ()> for Observer {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Devices are taken only for the capabilities the seat announces, and when it announces
        // one later: a seat without a keyboard refuses get_keyboard with a protocol error, and
        // KWin's seat gains its pointer only once an emulated device joins.
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if state.keyboard.is_none() && caps.contains(wl_seat::Capability::Keyboard) {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if state.pointer.is_none() && caps.contains(wl_seat::Capability::Pointer) {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Observer {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            serial,
            state: WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = event
            && let Some(clipboard) = state.clipboard.as_mut().filter(|c| !c.copied)
        {
            let source = clipboard.manager.create_data_source(qh, ());
            source.offer(TEXT_MIME.into());
            if clipboard.secret {
                source.offer(SECRET_MIME.into());
            }
            clipboard.device.set_selection(Some(&source), serial);
            clipboard.source = Some(source);
            clipboard.copied = true;
            emit("copied", &[]);
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some((cursor, _)) = state.cursor.as_ref() {
                    pointer.set_cursor(serial, Some(cursor), 0, 0);
                }
                emit(
                    "ptr_enter",
                    &[("x", Value::from(surface_x)), ("y", Value::from(surface_y))],
                );
            }
            wl_pointer::Event::Leave { .. } => emit("ptr_leave", &[]),
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => emit(
                "ptr_motion",
                &[("x", Value::from(surface_x)), ("y", Value::from(surface_y))],
            ),
            wl_pointer::Event::Button { button, state, .. } => emit(
                "ptr_button",
                &[
                    ("button", Value::from(button)),
                    ("state", Value::from(raw(state))),
                ],
            ),
            wl_pointer::Event::Axis { axis, value, .. } => emit(
                "ptr_axis",
                &[
                    ("axis", Value::from(raw(axis))),
                    ("value", Value::from(value)),
                ],
            ),
            wl_pointer::Event::AxisSource { axis_source } => {
                emit(
                    "ptr_axis_source",
                    &[("source", Value::from(raw(axis_source)))],
                );
            }
            wl_pointer::Event::AxisStop { axis, .. } => {
                emit("ptr_axis_stop", &[("axis", Value::from(raw(axis)))]);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // The keymap the seat hands out is saved and its path reported: resolving a delivered
            // keycode the way an application does needs that text with the key and modifier
            // events that follow it.
            wl_keyboard::Event::Keymap { format, fd, size } => {
                let mut text = Vec::new();
                let _ = std::fs::File::from(fd)
                    .take(u64::from(size))
                    .read_to_end(&mut text);
                while text.last() == Some(&0) {
                    text.pop();
                }
                if size > 0 {
                    let dir = std::env::temp_dir();
                    let path = dir.join(format!(
                        "wlobs-keymap-{}-{}.xkb",
                        std::process::id(),
                        state.keymaps.len()
                    ));
                    if !(path.is_absolute()
                        && !path.components().any(|c| c == Component::ParentDir))
                    {
                        return;
                    }
                    if std::fs::write(&path, &text).is_ok() {
                        emit(
                            "keymap",
                            &[
                                ("format", Value::from(raw(format))),
                                ("path", Value::from(path.to_string_lossy().into_owned())),
                                ("size", Value::from(text.len())),
                            ],
                        );
                        state.keymaps.push(path);
                    }
                }
            }
            wl_keyboard::Event::Enter { .. } => emit("kbd_enter", &[]),
            wl_keyboard::Event::Leave { .. } => emit("kbd_leave", &[]),
            wl_keyboard::Event::Key {
                key, state: down, ..
            } => emit(
                "kbd_key",
                &[("key", Value::from(key)), ("state", Value::from(raw(down)))],
            ),
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => emit(
                "kbd_mods",
                &[
                    ("dep", Value::from(mods_depressed)),
                    ("lat", Value::from(mods_latched)),
                    ("lock", Value::from(mods_locked)),
                    ("group", Value::from(group)),
                ],
            ),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Observer {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Mutter takes an unanswered ping as a hung client and stops sending it pointer input.
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Observer {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event
            && width > 0
            && height > 0
        {
            state.asked = (width, height);
        }
    }
}

delegate_noop!(Observer: ignore wl_compositor::WlCompositor);
delegate_noop!(Observer: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Observer: ignore wl_data_offer::WlDataOffer);
delegate_noop!(Observer: ignore wl_surface::WlSurface);
delegate_noop!(Observer: ignore wl_shm::WlShm);
delegate_noop!(Observer: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Observer: ignore wl_buffer::WlBuffer);
impl Dispatch<wl_output::WlOutput, ()> for Observer {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            emit("output_scale", &[("factor", Value::from(factor))]);
        }
    }
}
delegate_noop!(Observer: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Observer: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Observer: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, &'static str> for Observer {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &&'static str,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            emit(
                "preferred_scale",
                &[
                    ("surface", Value::from(*surface)),
                    ("scale", Value::from(scale)),
                ],
            );
        }
    }
}
delegate_noop!(Observer: ignore zwp_tablet_manager_v2::ZwpTabletManagerV2);
delegate_noop!(Observer: ignore zwp_tablet_v2::ZwpTabletV2);
delegate_noop!(Observer: ignore zwp_tablet_pad_v2::ZwpTabletPadV2);

impl Dispatch<zwp_tablet_seat_v2::ZwpTabletSeatV2, ()> for Observer {
    fn event(
        _: &mut Self,
        _: &zwp_tablet_seat_v2::ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(Observer, zwp_tablet_seat_v2::ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (zwp_tablet_v2::ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (zwp_tablet_tool_v2::ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (zwp_tablet_pad_v2::ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<zwp_tablet_tool_v2::ZwpTabletToolV2, ()> for Observer {
    fn event(
        state: &mut Self,
        tool: &zwp_tablet_tool_v2::ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::Event;
        let id = wayland_client::Proxy::id(tool).protocol_id();
        if let Event::Type { tool_type } = event {
            let kind = raw(tool_type);
            state.tools.insert(id, kind);
            emit("tool_added", &[("tool", Value::from(kind))]);
            return;
        }
        let tool = (
            "tool",
            Value::from(state.tools.get(&id).copied().unwrap_or(0)),
        );
        match event {
            Event::ProximityIn { .. } => emit("tool_proximity_in", &[tool]),
            Event::ProximityOut => emit("tool_proximity_out", &[tool]),
            Event::Removed => emit("tool_removed", &[tool]),
            Event::Down { .. } => emit("tool_down", &[tool]),
            Event::Up => emit("tool_up", &[tool]),
            Event::Motion { x, y } => emit(
                "tool_motion",
                &[tool, ("x", Value::from(x)), ("y", Value::from(y))],
            ),
            Event::Pressure { pressure } => emit(
                "tool_pressure",
                &[tool, ("pressure", Value::from(pressure))],
            ),
            Event::Tilt { tilt_x, tilt_y } => {
                emit(
                    "tool_tilt",
                    &[tool, ("x", Value::from(tilt_x)), ("y", Value::from(tilt_y))],
                );
            }
            Event::Rotation { degrees } => {
                emit("tool_rotation", &[tool, ("degrees", Value::from(degrees))])
            }
            Event::Button {
                button,
                state: pressed,
                ..
            } => emit(
                "tool_button",
                &[
                    tool,
                    ("button", Value::from(button)),
                    ("state", Value::from(raw(pressed))),
                ],
            ),
            _ => {}
        }
    }
}

fn env_number(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn run(socket: &str) -> Result<(), String> {
    let duration = env_number("WLOBS_DURATION", 25.0);
    let output_index = std::env::var("WLOBS_OUTPUT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let fill = std::env::var("WLOBS_FILL")
        .ok()
        .and_then(|v| u32::from_str_radix(v.trim(), 16).ok())
        .unwrap_or(0);
    let conn = wayland::connect(socket)?;
    let (globals, mut queue) = registry_queue_init::<Observer>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let mut state = Observer::default();
    let Ok(seat) = globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=7, ()) else {
        emit("fatal", &[("error", Value::from("no wl_seat"))]);
        return Err("no wl_seat".into());
    };
    if std::env::var("WLOBS_TABLET").as_deref() != Ok("0")
        && let Ok(tablets) =
            globals.bind::<zwp_tablet_manager_v2::ZwpTabletManagerV2, _, _>(&qh, 1..=1, ())
    {
        tablets.get_tablet_seat(&seat, &qh, ());
    }
    if let Ok(text) = std::env::var("WLOBS_COPY")
        && !text.is_empty()
    {
        let manager: wl_data_device_manager::WlDataDeviceManager = globals
            .bind(&qh, 1..=3, ())
            .map_err(|e| format!("wl_data_device_manager: {e}"))?;
        let device = manager.get_data_device(&seat, &qh, ());
        state.clipboard = Some(Clipboard {
            manager,
            device,
            text,
            copied: false,
            secret: std::env::var("WLOBS_COPY_SECRET").as_deref() == Ok("1"),
            source: None,
            dropped: false,
        });
    }
    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 1..=4, ())
        .map_err(|e| format!("wl_compositor: {e}"))?;
    let shm: wl_shm::WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("wl_shm: {e}"))?;
    let wm: xdg_wm_base::XdgWmBase = globals
        .bind(&qh, 1..=6, ())
        .map_err(|e| format!("xdg_wm_base: {e}"))?;
    let output = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .nth(output_index)
            .map(|g| (g.name, g.version))
    });
    let output = output.map(|(name, version)| {
        globals
            .registry()
            .bind::<wl_output::WlOutput, _, _>(name, version.min(4), &qh, ())
    });
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

    if let Ok(spec) = std::env::var("WLOBS_CURSOR")
        && !spec.trim().is_empty()
    {
        let (edge, scale) = spec.trim().split_once('x').unwrap_or((spec.trim(), "1"));
        let scale: i32 = scale.parse().unwrap_or(1).max(1);
        let px = edge.parse::<i32>().unwrap_or(24) * scale;
        let buffer = wayland::solid_buffer(&shm, &qh, px, px, 0xff00_0000)?;
        let cursor = compositor.create_surface(&qh, ());
        cursor.set_buffer_scale(scale);
        cursor.attach(Some(&buffer), 0, 0);
        cursor.commit();
        state.cursor = Some((cursor, buffer));
    }

    let surface = compositor.create_surface(&qh, ());
    let xdg = wm.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("selkies-wl-observer".into());
    // Fullscreen so pointer motion lands on it wherever the compositor would place it.
    if std::env::var("WLOBS_MAXIMIZE").as_deref() == Ok("1") {
        toplevel.set_maximized();
    } else {
        toplevel.set_fullscreen(output.as_ref());
    }
    surface.commit();
    for _ in 0..100 {
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        if state.configured {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The buffer takes the configured size: a mismatched buffer is scaled or clipped by the
    // compositor, which skews every surface-local coordinate reported. The fallback covers a
    // compositor that leaves the size to the client.
    let (width, height) = if state.asked.0 > 0 {
        state.asked
    } else {
        (1280, 2160)
    };
    // As the Python observer did, the blocks are painted over a fill only, never over a
    // transparent surface.
    let blocks = std::env::var("WLOBS_BLOCK")
        .ok()
        .and_then(|spec| wayland::Block::parse_all(&spec))
        .unwrap_or_default();
    let scale = env_number("WLOBS_SCALE", 1.0).max(1.0) as i32;
    if scale > 1 {
        surface.set_buffer_scale(scale);
    }
    let painted = |color: u32| {
        wayland::painted_buffer(
            &shm,
            &qh,
            width * scale,
            height * scale,
            color,
            if color == 0 { &[] } else { &blocks },
        )
    };
    let blink = Duration::from_millis(
        std::env::var("WLOBS_BLINK_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0),
    );
    let fill2 = std::env::var("WLOBS_FILL2")
        .ok()
        .and_then(|v| u32::from_str_radix(v.trim(), 16).ok())
        .unwrap_or(0);
    let mut buffers = vec![painted(fill)?];
    if !blink.is_zero() {
        buffers.push(painted(fill2)?);
    }
    let buffer = &buffers[0];
    let fractional = std::env::var("WLOBS_FRACTIONAL").unwrap_or_default();
    let scales = if fractional.is_empty() {
        None
    } else {
        let scales: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("wp_fractional_scale_manager_v1: {e}"))?;
        scales.get_fractional_scale(&surface, &qh, "toplevel");
        Some(scales)
    };
    let add_subsurface =
        |scales: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1| -> Result<(), String> {
            let subcompositor: wl_subcompositor::WlSubcompositor = globals
                .bind(&qh, 1..=1, ())
                .map_err(|e| format!("wl_subcompositor: {e}"))?;
            let child = compositor.create_surface(&qh, ());
            subcompositor.get_subsurface(&child, &surface, &qh, ());
            child.attach(Some(&wayland::solid_buffer(&shm, &qh, 16, 16, 0xff00_00ff)?), 0, 0);
            child.commit();
            scales.get_fractional_scale(&child, &qh, "subsurface");
            surface.commit();
            Ok(())
        };
    if let Some(scales) = scales.as_ref().filter(|_| fractional == "1") {
        add_subsurface(scales)?;
    }
    surface.attach(Some(buffer), 0, 0);
    surface.commit();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    emit(
        "mapped",
        &[
            ("w", Value::from(width)),
            ("h", Value::from(height)),
            ("configured", Value::from(state.asked.0 > 0)),
        ],
    );
    if let Some(scales) = scales.as_ref().filter(|_| fractional == "late") {
        add_subsurface(scales)?;
    }
    let deadline = Instant::now() + Duration::from_secs_f64(duration.max(0.0));
    let ended = if blink.is_zero() {
        wayland::dispatch_until(&mut queue, &mut state, deadline)
    } else {
        // The two buffers alternate on the blink period, the seat's events dispatched between.
        let mut shown = 0;
        let mut next = Instant::now() + blink;
        loop {
            if let Err(e) = wayland::dispatch_until(&mut queue, &mut state, next.min(deadline)) {
                break Err(e);
            }
            if Instant::now() >= deadline || wayland::terminated() {
                break Ok(());
            }
            shown ^= 1;
            surface.attach(Some(&buffers[shown]), 0, 0);
            surface.damage_buffer(0, 0, width * scale, height * scale);
            surface.commit();
            next += blink;
        }
    };
    emit("done", &[]);
    for path in &state.keymaps {
        let _ = std::fs::remove_file(path);
    }
    ended
}

fn main() -> ExitCode {
    wayland::watch_for_termination();
    let socket = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "wayland-1".into());
    match run(&socket) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wl-observer: {e}");
            ExitCode::FAILURE
        }
    }
}
