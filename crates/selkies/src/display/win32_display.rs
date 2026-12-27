/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Win32 display enumeration and mode setting for the Windows session. Only active outputs of the
//! compatible dynamic driver participate in browser-driven mode changes; an ordinary physical
//! `DISPLAY_DEVICEW` stays untouched. Original layouts are restored through the same API after a
//! dynamic engagement. This module owns no driver handle; actual-mode verification comes back
//! through [`outputs`].
//!
//! All calls are made on whichever thread asks — `ChangeDisplaySettingsExW` is a blocking
//! system call already, and the server reaches these entry points through `spawn_blocking`.

use std::cell::Cell;
use std::os::windows::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use log::{debug, info, warn};
use parking_lot::{Mutex, ReentrantMutex};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICEW,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    EnumDisplayDevicesW, EnumDisplaySettingsExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_DISPLAYCHANGE,
};
use windows::core::PCWSTR;

use super::{Layout, Layouts};
use crate::input::windows_link::input_is_out_of_reach;

/// The key of the second display, whose monitor is the first after the primary.
const SECOND_DISPLAY: &str = "display2";

/// How often [`keep_layout`] looks at the displays.
const LAYOUT_LOOK: Duration = Duration::from_secs(1);

/// This server's hold on the saved layout ([`hold_layout`]).
static LAYOUT_HOLD: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Whether a display agent snapshot on disk belongs to this session's promotion (or a prior
/// server's), so restoring it when the session ends puts the user's saved layout back.
static VIRTUAL_SNAPSHOT_OWNED: AtomicBool = AtomicBool::new(false);

/// Held by whoever changes the displays, from the first look at them to the last step: what pages
/// ask for and [`keep_layout`] take turns, and neither finds the other's work half done. A thread
/// that has it may take it again. It tells whether [`keep_layout`] runs.
pub(super) static KEEPER: ReentrantMutex<Cell<bool>> = ReentrantMutex::new(Cell::new(false));

/// One enumerated display: its Win32 device name and current mode.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    /// The adapter description Windows reports for this output (for example the driver name).
    pub adapter: String,
    pub width: i32,
    pub height: i32,
    pub refresh: f64,
    /// Position of this output in the virtual desktop, in pixels.
    pub x: i32,
    pub y: i32,
    /// Whether this is the primary display.
    pub primary: bool,
}

/// The current mode of the display `name`; `None` where it shows nothing.
fn current_settings(name: &str) -> Option<DEVMODEW> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR::from_raw(wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
            Default::default(),
        )
    }
    .as_bool()
    .then_some(mode)
}

/// The displays Windows currently offers, as the capture counts them (`pixelflux::displays`): the
/// primary first, then the Virtual Display Driver's outputs, then any other. The display id in
/// CaptureSettings, the layout keys, and the place input goes to are all counted in that one list,
/// so a second browser screen shows the monitor it is laid out on and clicks land there. Where a
/// display's settings cannot be read, it keeps its place in the list with the monitor's rectangle.
pub fn outputs() -> Vec<Output> {
    pixelflux::displays()
        .into_iter()
        .map(|display| {
            let (x, y, width, height) = display.bounds;
            let shown = Output {
                name: display.name,
                adapter: display.adapter,
                width,
                height,
                refresh: 0.0,
                x,
                y,
                primary: display.primary,
            };
            match current_settings(&shown.name) {
                Some(mode) => Output {
                    width: mode.dmPelsWidth as i32,
                    height: mode.dmPelsHeight as i32,
                    refresh: f64::from(mode.dmDisplayFrequency),
                    // SAFETY: a display's settings carry its position, a printer's the other.
                    x: unsafe { mode.Anonymous1.Anonymous2.dmPosition.x },
                    // SAFETY: as above.
                    y: unsafe { mode.Anonymous1.Anonymous2.dmPosition.y },
                    ..shown
                },
                None => shown,
            }
        })
        .collect()
}

/// The current realized mode of `name`, matched as a Win32 device name.
pub fn current_mode(name: &str) -> Option<Output> {
    outputs()
        .into_iter()
        .find(|output| output.name.eq_ignore_ascii_case(name))
}

/// The modes a display offers, as `WxH` strings, deduplicated in enumeration order.
pub fn modes(name: Option<&str>) -> Vec<String> {
    let name = name.map(str::to_string).unwrap_or_else(|| {
        outputs()
            .first()
            .map(|o| o.name.clone())
            .unwrap_or_default()
    });
    if name.is_empty() {
        return Vec::new();
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut seen = Vec::new();
    for index in 0..4096u32 {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR::from_raw(wide.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                Default::default(),
            )
        }
        .as_bool()
        {
            break;
        }
        let entry = format!("{}x{}", mode.dmPelsWidth, mode.dmPelsHeight);
        if !seen.contains(&entry) {
            seen.push(entry);
        }
    }
    seen
}

/// The advertised mode best suited to a client request of `width`x`height`: the largest that
/// fits, or the smallest when none does. Virtual displays offer fixed modes, so an exact
/// browser size is rarely available; choosing among the real modes is what makes a resize work.
/// The stream's frame rate does not constrain that choice: it is independent of monitor refresh.
pub fn fit_mode(name: &str, width: i32, height: i32, _refresh: Option<f64>) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut best: Option<(u64, u32, u32)> = None;
    let mut smallest: Option<(u64, u32, u32)> = None;
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    for index in 0..4096u32 {
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR::from_raw(wide.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                Default::default(),
            )
        }
        .as_bool()
        {
            break;
        }
        let (w, h) = (mode.dmPelsWidth, mode.dmPelsHeight);
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
            continue;
        }
        let area = u64::from(w) * u64::from(h);
        if w <= width as u32 && h <= height as u32 && best.is_none_or(|b| area > b.0) {
            best = Some((area, w, h));
        }
        if smallest.is_none_or(|s| area < s.0) {
            smallest = Some((area, w, h));
        }
    }
    best.or(smallest).map(|(_, w, h)| (w as i32, h as i32))
}

/// Whether `name` is an output of a dynamic virtual-display backend whose mode a browser may
/// change: the monitor SudoVDA made for this server (`sudovda_device`), or one of the
/// [Virtual Display Driver]'s ([`is_driver_output`]).
///
/// [Virtual Display Driver]: https://github.com/VirtualDrivers/Virtual-Display-Driver
///
/// The driver is never installed or bundled by Selkies; its signed package is the operator's
/// to install, and only the outputs it already created are claimed. Every browser-driven setter
/// refuses an output this answers `false` for, physical and other drivers' alike, a monitor
/// SudoVDA made for another program among them.
pub fn is_dynamic_output(name: &str) -> bool {
    super::sudovda_device::owns(name) || is_driver_output(name)
}

/// Whether `name` is an output of the user-installed Virtual Display Driver, identified by its
/// adapter hardware id: one of those its settings list.
pub fn is_driver_output(name: &str) -> bool {
    adapter_hardware_id(name).is_some_and(|id| is_virtual_display_driver_id(&id))
}

/// Whether `name` is Windows' fallback Microsoft Basic Display Driver output, a synthetic
/// adapter rather than a physical monitor driver.
pub fn is_basic_display_output(name: &str) -> bool {
    adapter_hardware_id(name)
        .is_some_and(|id| id.to_ascii_lowercase().starts_with("root\\basicdisplay"))
}

/// The adapter hardware id Win32 reports for the GDI device `name`, where one enumerates.
fn adapter_hardware_id(name: &str) -> Option<String> {
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        if same_device_name(&String::from_utf16_lossy(&device.DeviceName), name) {
            return Some(
                String::from_utf16_lossy(&device.DeviceID)
                    .trim_end_matches('\0')
                    .to_string(),
            );
        }
    }
    None
}

/// Whether a reported `DeviceName` and the name [`outputs`] carries are the same device:
/// the fixed-size field arrives NUL-padded, the carried name is trimmed, and identity is
/// case-insensitive.
fn same_device_name(reported: &str, name: &str) -> bool {
    reported
        .trim_end_matches('\0')
        .eq_ignore_ascii_case(name.trim_end_matches('\0'))
}

/// Whether an adapter hardware id is the Virtual Display Driver's (`Root\MttVDD`): the
/// signed indirect-display driver whose advertised modes a browser resize snaps among.
fn is_virtual_display_driver_id(id: &str) -> bool {
    id.to_ascii_lowercase().starts_with("root\\mttvdd")
}

/// Try a browser-sized mode directly on a compatible dynamic output, accepting only its realized
/// geometry. A driver that refuses or snaps to another size sends the caller to its ordinary
/// fallback. `CDS_FULLSCREEN` makes an accepted mode temporary.
pub fn set_client_mode_transient(
    name: &str,
    width: i32,
    height: i32,
    refresh: Option<f64>,
) -> bool {
    if !is_dynamic_output(name) {
        return false;
    }
    if width <= 0 || height <= 0 || width % 2 != 0 || height % 2 != 0 {
        return false;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let Some(mut mode) = current_settings(name) else {
        debug!(target: "display", "Current mode for {name} could not be read before {width}x{height}");
        return false;
    };
    mode.dmPelsWidth = width as u32;
    mode.dmPelsHeight = height as u32;
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
    if let Some(hz) = refresh {
        mode.dmDisplayFrequency = hz as u32;
        mode.dmFields |= DM_DISPLAYFREQUENCY;
    }
    let status = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR::from_raw(wide.as_ptr()),
            Some(&mode),
            None,
            CDS_FULLSCREEN,
            Some(std::ptr::null()),
        )
    };
    if status != DISP_CHANGE_SUCCESSFUL {
        debug!(target: "display", "Win32 refused the client-sized mode {width}x{height} on {name}: {status:?}");
        return false;
    }
    match current_mode(name) {
        Some(actual) if actual.width == width && actual.height == height => {
            log::info!(target: "display", "Driver applied a client-sized display mode: {width}x{height}");
            true
        }
        Some(actual) => {
            debug!(target: "display", "Win32 reported success for {width}x{height} on {name}, but realized {}x{}", actual.width, actual.height);
            false
        }
        None => {
            debug!(target: "display", "Win32 reported success for {width}x{height}, but {name} no longer enumerates");
            false
        }
    }
}

/// Give every active Virtual Display Driver output a sensible default mode after a driver
/// reload, placing them left to right beside the non-dynamic outputs. Windows otherwise leaves
/// a newly added virtual monitor on its 640x480 fallback or wherever it last appeared. Client
/// layouts are applied afterwards by each transport.
pub fn default_dynamic_outputs() {
    let _turn = KEEPER.lock();
    let outputs = outputs();
    let dynamic: Vec<&Output> = outputs
        .iter()
        .filter(|output| is_driver_output(&output.name))
        .collect();
    if dynamic.is_empty() {
        return;
    }
    let (target_w, target_h) = fit_mode(&dynamic[0].name, 1920, 1080, None)
        .unwrap_or((dynamic[0].width, dynamic[0].height));
    if target_w <= 0 || target_h <= 0 {
        return;
    }
    let base_x = outputs
        .iter()
        .filter(|output| !is_driver_output(&output.name))
        .map(|output| output.x + output.width)
        .max()
        .unwrap_or(0);
    let mut changed = false;
    for (index, output) in dynamic.iter().enumerate() {
        let slot = i32::try_from(index).unwrap_or(0);
        let x = base_x + slot * target_w;
        if layout_realized(output, target_w, target_h, x, 0) {
            continue;
        }
        if set_mode_transient(&output.name, target_w, target_h, None, Some(x), Some(0)) {
            changed = true;
        } else {
            debug!(
                target: "display",
                "Default mode {target_w}x{target_h} at ({x}, 0) for '{}' was not realized.",
                output.name
            );
        }
    }
    if changed {
        announce_change();
    }
}

/// Apply one `WxH` mode, and optionally an x/y position, to a compatible dynamic display
/// ([`set_mode_transient`]).
/// Physical outputs are not changed implicitly by browser-driven refresh or layout operations.
pub fn set_mode(
    name: &str,
    width: i32,
    height: i32,
    refresh: Option<f64>,
    x: Option<i32>,
    y: Option<i32>,
) -> bool {
    let _turn = KEEPER.lock();
    is_dynamic_output(name) && set_mode_transient(name, width, height, refresh, x, y)
}

/// Which of the `rates` a size is offered at suits a stream of `wanted` frames a second: the lowest
/// that shows each of them, or the highest where none does, and the first where no rate is asked
/// for. Windows tells whole numbers, 59 for 59.94, so the wanted rate is one as well.
fn best_rate(rates: &[u32], wanted: Option<f64>) -> Option<usize> {
    let Some(wanted) = wanted.filter(|hz| *hz > 0.0) else {
        return (!rates.is_empty()).then_some(0);
    };
    (0..rates.len()).min_by_key(|&at| {
        let rate = rates[at];
        let short = f64::from(rate) < wanted.floor();
        (short, if short { u32::MAX - rate } else { rate })
    })
}

/// Apply an advertised mode, at the rate [`best_rate`] picks, for this session: Windows restores the
/// user's mode when the session exits, even on a crash. One written to the registry would have
/// Windows arrange every monitor as the user has them, and a page's is not the primary display then.
pub fn set_mode_transient(
    name: &str,
    width: i32,
    height: i32,
    refresh: Option<f64>,
    x: Option<i32>,
    y: Option<i32>,
) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let mut offered = Vec::new();
    for index in 0..4096u32 {
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR::from_raw(wide.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode,
                Default::default(),
            )
        }
        .as_bool()
        {
            break;
        }
        if mode.dmPelsWidth == width as u32 && mode.dmPelsHeight == height as u32 {
            offered.push(mode);
        }
    }
    let rates: Vec<u32> = offered.iter().map(|mode| mode.dmDisplayFrequency).collect();
    let Some(mut mode) = best_rate(&rates, refresh).map(|at| offered[at]) else {
        return false;
    };
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
    if refresh.is_some() {
        mode.dmFields |= DM_DISPLAYFREQUENCY;
    }
    if x.is_some() || y.is_some() {
        mode.dmFields |= DM_POSITION;
    }
    if let Some(px) = x {
        mode.Anonymous1.Anonymous2.dmPosition.x = px;
    }
    if let Some(py) = y {
        mode.Anonymous1.Anonymous2.dmPosition.y = py;
    }
    let status = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR::from_raw(wide.as_ptr()),
            Some(&mode),
            None,
            CDS_FULLSCREEN,
            Some(std::ptr::null()),
        )
    };
    status == DISP_CHANGE_SUCCESSFUL && mode_is_realized(name, width, height, x, y)
}

/// Whether `output` already sits at the rectangle a layout asks for, so applying it again can
/// skip the system mode-set and the desktop-change broadcast that briefly blocks a live stream.
fn layout_realized(output: &Output, width: i32, height: i32, x: i32, y: i32) -> bool {
    output.width == width && output.height == height && output.x == x && output.y == y
}

/// Check the geometry Windows actually realized after a successful mode-set call.
fn mode_is_realized(name: &str, width: i32, height: i32, x: Option<i32>, y: Option<i32>) -> bool {
    let Some(actual) = current_mode(name) else {
        debug!(target: "display", "Windows applied {width}x{height}, but {name} no longer enumerates");
        return false;
    };
    let matches = actual.width == width
        && actual.height == height
        && x.is_none_or(|expected| actual.x == expected)
        && y.is_none_or(|expected| actual.y == expected);
    if !matches {
        debug!(target: "display", "Windows reported success for {width}x{height} on {name}, but realized {}x{} at ({}, {})", actual.width, actual.height, actual.x, actual.y);
    }
    matches
}

/// Tell running applications the display set changed.
pub fn announce_change() {
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_DISPLAYCHANGE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            1000,
            Some(&mut 0usize),
        );
    }
}

/// Parse a `WxH` string into a size.
pub fn parse_res(text: &str) -> Option<(i32, i32)> {
    let (w, h) = text.trim().split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// The Windows monitor a layout key names: a logical display id (`primary`, `display2`, ...)
/// or a Win32 device name, in the primary-first order [`outputs`] enumerates.
fn layout_monitor<'a>(outputs: &'a [Output], key: &str) -> Option<&'a Output> {
    outputs
        .iter()
        .find(|output| output.name.eq_ignore_ascii_case(key))
        .or_else(|| {
            let index = usize::try_from(super::monitor_index(key)).unwrap_or(usize::MAX);
            outputs.get(index)
        })
}

/// The rectangle a display id names as Windows currently realizes it. Primary and secondary
/// ids resolve in the same primary-first order [`outputs`] uses.
pub fn output_layout(display_id: &str) -> Option<Layout> {
    let outputs = outputs();
    let output = layout_monitor(&outputs, display_id)?;
    Some(Layout::new(output.x, output.y, output.width, output.height))
}

/// Apply `layouts` to the Windows monitors their keys name. Each layout's key is a logical
/// display id (`primary` is the primary monitor, `display2` the second, and `displayN` the
/// Nth) or a Win32 device name; its rectangle is `(x, y, w, h)` in desktop coordinates.
/// The primary is a monitor of its size where SudoVDA makes one (`sudovda_device`), and so is the
/// second display where the host has no monitor for it.
/// Dynamic outputs ([`is_dynamic_output`]) take the fitted advertised mode and position and report
/// their realized rectangle back in `layouts`; physical outputs are never moved or mode-set
/// and report the geometry Windows already has them at. Both are counted from the primary, which
/// Windows has at the origin.
pub fn apply_layout(layouts: &mut Layouts, refresh: Option<f64>) -> bool {
    let _turn = KEEPER.lock();
    leave_clone_topology();
    if let Some(primary) = layouts.get(crate::core::PRIMARY_DISPLAY) {
        super::sudovda_device::fit_primary(primary.w, primary.h, refresh);
    }
    let second = layouts.get(SECOND_DISPLAY);
    fit_second_display(second.map(|second| (second.w, second.h)), refresh);
    let outputs = outputs();
    if outputs.is_empty() || layouts.is_empty() {
        return false;
    }
    super::geometry::count_from_primary(layouts);
    let mut all_ok = true;
    let mut changed = false;
    let mut keys: Vec<String> = layouts.keys().cloned().collect();
    keys.sort_by_key(|key| (key.as_str() != crate::core::PRIMARY_DISPLAY, key.clone()));
    for key in keys {
        let Some(layout) = layouts.get(&key).copied() else {
            continue;
        };
        let matched = layout_monitor(&outputs, &key).cloned();
        let Some(output) = matched else {
            debug!(target: "display", "Layout key '{key}' names no Windows monitor.");
            all_ok = false;
            continue;
        };
        let realized = if is_dynamic_output(&output.name) {
            let (fit_w, fit_h) =
                fit_mode(&output.name, layout.w, layout.h, refresh).unwrap_or((layout.w, layout.h));
            if layout_realized(&output, fit_w, fit_h, layout.x, layout.y) {
                Layout::new(layout.x, layout.y, fit_w, fit_h)
            } else if set_mode_transient(
                &output.name,
                fit_w,
                fit_h,
                refresh,
                Some(layout.x),
                Some(layout.y),
            ) {
                changed = true;
                Layout::new(layout.x, layout.y, fit_w, fit_h)
            } else {
                debug!(
                    target: "display",
                    "Layout key '{key}': '{}' refused {fit_w}x{fit_h} at ({}, {}).",
                    output.name, layout.x, layout.y
                );
                all_ok = false;
                continue;
            }
        } else {
            Layout::new(output.x, output.y, output.width, output.height)
        };
        if let Some(entry) = layouts.get_mut(&key) {
            *entry = realized;
        }
    }
    if all_ok && changed {
        announce_change();
    }
    all_ok
}

/// Whether the second display's monitor is this server's to make, or made by it: the host has none
/// but the primary.
fn second_is_to_be_made(outputs: &[Output]) -> bool {
    layout_monitor(outputs, SECOND_DISPLAY)
        .is_none_or(|output| super::sudovda_device::owns(&output.name))
}

/// Have a monitor of the size `second` for the second display where the host has none, or take the
/// one made for it away. Windows arranges the monitors as the user has them when one comes or goes,
/// so the page's is made the primary display again, before anybody reads their order.
pub(super) fn fit_second_display(second: Option<(i32, i32)>, refresh: Option<f64>) {
    let _turn = KEEPER.lock();
    let changed = match second {
        Some((width, height)) => {
            second_is_to_be_made(&outputs())
                && super::sudovda_device::fit_second(width, height, refresh)
        }
        None => super::sudovda_device::remove_second(),
    };
    if changed
        && primary_is_kept()
        && let Err(error) = keep_virtual_primary()
    {
        warn!(target: "display", "The page's virtual monitor is not the primary display: {error}");
    }
}

/// Leave clone topology for an extended layout when the session was duplicating displays. Windows
/// arranges them as the user has them, so the page's monitor is made the primary display again.
pub fn leave_clone_topology() -> bool {
    let _turn = KEEPER.lock();
    if !selkies_display_agent::win::is_cloned() {
        return true;
    }
    match selkies_display_agent::win::extend_topology() {
        Ok(()) => {
            debug!(target: "display", "Windows display topology left duplicate mode for an extended layout.");
            if primary_is_kept()
                && let Err(error) = keep_virtual_primary()
            {
                warn!(target: "display", "The page's virtual monitor is not the primary display: {error}");
            }
            announce_change();
            true
        }
        Err(error) => {
            warn!(target: "display", "Windows display topology could not leave duplicate mode: {error}");
            false
        }
    }
}

/// Duplicate the primary display on the session's monitors in one clone-topology apply. Every
/// layout entry takes the realized primary rectangle, since clone exposes one desktop for all
/// mirrored screens and the secondary captures the primary monitor.
pub fn apply_duplicate(layouts: &mut Layouts) -> bool {
    let _turn = KEEPER.lock();
    if let Err(error) = selkies_display_agent::win::clone_topology() {
        debug!(target: "display", "Windows duplicate display topology could not be applied: {error}");
        return false;
    }
    let list = outputs();
    let Some(primary) = list
        .iter()
        .find(|output| output.primary)
        .or_else(|| list.first())
    else {
        return false;
    };
    let rect = Layout::new(primary.x, primary.y, primary.width, primary.height);
    for layout in layouts.values_mut() {
        *layout = rect;
    }
    announce_change();
    true
}

/// Take this server's hold on the saved layout, a file of the state directory that one process at a
/// time has open and the system closes with it: a layout that is saved while nobody holds it was
/// left by a server that ended without putting it back. Whether this server has the hold.
#[expect(
    clippy::disallowed_methods,
    reason = "a file of a fixed name in the state directory"
)]
fn hold_layout() -> bool {
    let mut held = LAYOUT_HOLD.lock();
    if held.is_none() {
        *held = selkies_winsec::files::state_dir()
            .and_then(|state| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .share_mode(0)
                    .open(state.join("display-layout.lock"))
            })
            .ok();
    }
    held.is_some()
}

/// Run `command` here, or through a serving display agent where this process cannot.
fn agent(
    command: &str,
    here: impl FnOnce(&std::path::Path) -> Result<String, String>,
) -> Result<String, String> {
    use selkies_display_agent::win::{default_state_path, send_command};
    let direct = default_state_path().and_then(|state| here(&state));
    direct.or_else(|error| {
        send_command(command).map_err(|pipe| format!("{error}; agent pipe: {pipe}"))
    })
}

/// Whether a layout is saved that this server is to put back.
fn layout_saved() -> bool {
    selkies_display_agent::win::default_state_path().is_ok_and(|state| state.exists())
        && hold_layout()
}

/// Make the installed Virtual Display Driver output the primary display while a session has
/// clients. The display agent snapshots the prior physical layout when it first promotes; a host
/// with no VDD output, or whose promotion fails, keeps its existing primary untouched. It is
/// checked on every reconfiguration because a driver reload (for example after a settings save)
/// can return Windows' primary to the Basic Display; the snapshot is kept across that promotion.
/// Where SudoVDA makes a monitor of the page's size, that is the primary, once the size is known.
pub fn ensure_virtual_primary() {
    if super::sudovda_device::available() {
        return;
    }
    let keeper = KEEPER.lock();
    if outputs()
        .iter()
        .any(|output| output.primary && is_dynamic_output(&output.name))
    {
        if layout_saved() {
            VIRTUAL_SNAPSHOT_OWNED.store(true, Ordering::Release);
            start_keeper(&keeper);
        }
        return;
    }
    match promote_driver_output() {
        Ok(()) => start_keeper(&keeper),
        Err(error) if error.contains("no Virtual Display Driver output") => {
            debug!(target: "display", "No Virtual Display Driver output to promote ({error}).");
        }
        Err(error) => {
            warn!(target: "display", "Virtual Display Driver output could not be made primary: {error}");
        }
    }
}

/// Make the Virtual Display Driver's output the primary display.
///
/// # Errors
/// There is none, or Windows did not take it.
fn promote_driver_output() -> Result<(), String> {
    let reply = agent("use-virtual", selkies_display_agent::win::use_virtual)?;
    if reply.contains("already primary") {
        debug!(target: "display", "Virtual Display Driver output already primary ({reply}).");
    } else {
        hold_layout();
        VIRTUAL_SNAPSHOT_OWNED.store(true, Ordering::Release);
        info!(target: "display", "Virtual Display Driver output made primary: {reply}");
    }
    Ok(())
}

/// Make `name`, a monitor made for this server, the primary display, saving the layout first where
/// `save` says that it is the user's.
///
/// # Errors
/// Windows did not take it.
pub fn make_primary(name: &str, save: bool) -> Result<(), String> {
    use selkies_display_agent::win::{default_state_path, make_primary};
    let keeper = KEEPER.lock();
    let state = default_state_path()?;
    // Where every other monitor is of this server's making too, there is no layout of the user's.
    let made = |output: &Output| {
        same_device_name(&output.name, name) || super::sudovda_device::owns(&output.name)
    };
    let save = save && !outputs().iter().all(made);
    if make_primary(name, save.then_some(state.as_path()))? {
        info!(target: "display", "Virtual monitor {name} is the primary display.");
        if save && layout_saved() {
            VIRTUAL_SNAPSHOT_OWNED.store(true, Ordering::Release);
        }
    }
    // Also where it was the primary already and nothing is saved, as on a computer without a monitor
    // of its own: the second page's monitor can take that from it.
    start_keeper(&keeper);
    Ok(())
}

/// Restore the physical layout snapshotted by [`ensure_virtual_primary`] after the last client
/// leaves, and take the monitor made for this server away, in one turn: the keeper would make that
/// one the primary display again.
pub fn restore_virtual_primary() {
    let _turn = KEEPER.lock();
    restore_saved_layout(true);
    super::sudovda_device::remove();
}

/// Put the saved layout back where this server is to. Windows lets no program of the user's change
/// it while it asks for a password, as the lock screen does after its first page, or for
/// administrator rights. The layout then waits for the user's desktop, in this server's hold, or
/// without `wait` is left to the next server.
fn restore_saved_layout(wait: bool) {
    let keeper = KEEPER.lock();
    let owned = VIRTUAL_SNAPSHOT_OWNED.swap(false, Ordering::AcqRel);
    if !owned {
        return;
    }
    leave_clone_topology();
    match agent("restore", selkies_display_agent::win::restore) {
        Ok(reply) => {
            info!(target: "display", "Virtual Display Driver session restored the saved layout: {reply}")
        }
        Err(error) if wait && input_is_out_of_reach() => {
            debug!(target: "display", "Windows refused the saved layout: {error}");
            info!(target: "display", "The saved display layout is put back once the user's desktop is on the screen.");
            start_keeper(&keeper);
            return;
        }
        Err(error) => warn!(
            target: "display",
            "Virtual Display Driver saved layout could not be restored: {error}"
        ),
    }
    LAYOUT_HOLD.lock().take();
}

/// Whether the primary display is this server's to look after: the user's layout is saved for the
/// time a page has a virtual monitor, or SudoVDA made the page's.
fn primary_is_kept() -> bool {
    VIRTUAL_SNAPSHOT_OWNED.load(Ordering::Acquire) || super::sudovda_device::has_primary()
}

/// How many monitors there are for the pages: those Windows shows, and those made for a page that
/// are gone, which its next layout makes again. `None` for a desktop that is not shown.
pub fn monitor_count() -> Option<usize> {
    // Not while they are being changed, as in `monitors_changed`.
    let _turn = KEEPER.lock();
    let outputs = outputs();
    let names: Vec<_> = outputs.iter().map(|output| output.name.as_str()).collect();
    (!names.is_empty()).then(|| names.len() + super::sudovda_device::missing(&names))
}

/// How often [`monitors_changed`] looks at the host's own monitors.
const MONITORS_LOOK: Duration = Duration::from_secs(2);

/// Return once a monitor of the host's own came, went, or has another turn or place, `watch` being
/// the same from call to call. Windows tells a program's windows of it, for every change of a mode
/// as well, and a capture that lost its monitor waits for it: neither is a word for the page that
/// shows it, or that has the pointer on it. The monitors made for the pages are the server's doing
/// and are not counted, but for one that is gone without it ([`super::sudovda_device::missing`]):
/// the pages are laid out anew then, which makes it again. To have one of them the primary display
/// moves the others, which is told once; laying the pages out where they are already moves none.
pub(crate) async fn monitors_changed(watch: &mut super::geometry::MonitorWatch) {
    loop {
        tokio::time::sleep(MONITORS_LOOK).await;
        let looked = tokio::task::spawn_blocking(|| {
            // Not while they are being changed: one that is just made has no name here yet.
            let _turn = KEEPER.lock();
            let shown = pixelflux::displays();
            let names: Vec<_> = shown.iter().map(|display| display.name.as_str()).collect();
            // While Windows asks for a password it lets no program arrange the displays.
            let misses = !names.is_empty()
                && !input_is_out_of_reach()
                && super::sudovda_device::missing(&names) > 0;
            let hosts = shown
                .iter()
                .filter(|display| !super::sudovda_device::owns(&display.name))
                .map(|display| (display.name.clone(), (display.bounds.0, display.bounds.1)))
                .collect();
            (hosts, misses)
        });
        if looked
            .await
            .is_ok_and(|(monitors, misses)| watch.changed(monitors, misses))
        {
            return;
        }
    }
}

/// Start [`keep_layout`] where it does not run.
fn start_keeper(running: &Cell<bool>) {
    if !running.replace(true) {
        std::thread::spawn(keep_layout);
    }
}

/// Look after the layout until it is put back. While a page has a virtual monitor, that is made the
/// primary display again where Windows arranged the monitors from its own database, which it does
/// as one comes or goes. A layout that waits for the user's desktop is put back on it.
fn keep_layout() {
    let mut refused = false;
    loop {
        std::thread::sleep(LAYOUT_LOOK);
        if input_is_out_of_reach() {
            continue;
        }
        let running = KEEPER.lock();
        if primary_is_kept() {
            let kept = keep_virtual_primary();
            if let Err(error) = &kept
                && !refused
            {
                warn!(target: "display", "The page's virtual monitor is not the primary display, and is tried again: {error}");
            }
            refused = kept.is_err();
        } else if LAYOUT_HOLD.lock().is_some() {
            VIRTUAL_SNAPSHOT_OWNED.store(true, Ordering::Release);
            restore_saved_layout(true);
        } else {
            running.set(false);
            return;
        }
    }
}

/// Have the page's virtual monitor be the primary display where it is not: the one SudoVDA made for
/// it, else the Virtual Display Driver's. A page that duplicates the displays has them as they are,
/// and so has a driver that is just reloading.
///
/// # Errors
/// Windows did not take it.
fn keep_virtual_primary() -> Result<(), String> {
    let mut virtuals = outputs();
    virtuals.retain(|output| is_dynamic_output(&output.name));
    let own = virtuals
        .iter()
        .find(|output| super::sudovda_device::owns_as_primary(&output.name));
    let stands = match own {
        Some(own) => own.primary,
        None => virtuals.is_empty() || virtuals.iter().any(|output| output.primary),
    };
    if stands || selkies_display_agent::win::is_cloned() {
        return Ok(());
    }
    match own {
        Some(own) => make_primary(&own.name, false),
        None => promote_driver_output(),
    }
}

/// At a start, put back the layout a server that crashed, or that Windows ended, left behind: the
/// user's own monitors would otherwise stay demoted until a client came and left. One another
/// server still holds is that server's. One that Windows refuses now is waited for only with `wait`,
/// by a program that stays.
pub fn restore_left_layout(wait: bool) {
    let _turn = KEEPER.lock();
    if layout_saved() {
        info!(target: "display", "The last server ended without putting the display layout back.");
        VIRTUAL_SNAPSHOT_OWNED.store(true, Ordering::Release);
        restore_saved_layout(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NUL-padded reported device name is the trimmed name [`outputs`] carries.
    #[test]
    fn a_padded_device_name_matches_the_trimmed_one() {
        assert!(same_device_name(
            "\\\\.\\DISPLAY12\0\0\0\0",
            "\\\\.\\DISPLAY12"
        ));
        assert!(same_device_name("\\\\.\\DISPLAY1", "\\\\.\\display1"));
        assert!(!same_device_name("\\\\.\\DISPLAY12\0", "\\\\.\\DISPLAY1"));
        assert!(!same_device_name("", "\\\\.\\DISPLAY12"));
    }

    #[test]
    fn a_monitor_runs_at_the_lowest_rate_that_shows_every_frame() {
        let rate = |rates: &[u32], wanted| best_rate(rates, wanted).map(|at| rates[at]);
        assert_eq!(rate(&[60, 90, 120], Some(75.0)), Some(90));
        assert_eq!(rate(&[30, 60, 120, 144], Some(60.0)), Some(60));
        assert_eq!(rate(&[144, 120, 60, 30], Some(61.0)), Some(120));
        assert_eq!(rate(&[59, 120], Some(59.94)), Some(59));
        assert_eq!(rate(&[30, 60, 50], Some(144.0)), Some(60), "none is enough");
        assert_eq!(rate(&[30, 60], None), Some(30));
        assert_eq!(rate(&[], Some(60.0)), None);
    }

    /// The Virtual Display Driver's hardware id, and no physical or other virtual adapter's,
    /// is the one whose outputs a browser may resize.
    #[test]
    fn only_the_virtual_display_drivers_hardware_id_is_dynamic() {
        assert!(is_virtual_display_driver_id("Root\\MttVDD"));
        assert!(is_virtual_display_driver_id("root\\mttvdd"));
        assert!(!is_virtual_display_driver_id(
            "PCI\\VEN_1002&DEV_1901&SUBSYS_8DD0103C&REV_CA"
        ));
        assert!(!is_virtual_display_driver_id("Root\\reemon"));
        assert!(!is_virtual_display_driver_id("Root\\OtherVdd"));
    }

    /// An output already at a layout's rectangle needs no mode-set or desktop-change broadcast.
    #[test]
    fn an_output_already_at_the_layout_rectangle_is_left_alone() {
        let output = Output {
            name: "\\\\.\\DISPLAY12".into(),
            adapter: "Virtual Display Driver".into(),
            width: 1280,
            height: 800,
            refresh: 60.0,
            x: 1440,
            y: 0,
            primary: false,
        };
        assert!(layout_realized(&output, 1280, 800, 1440, 0));
        assert!(!layout_realized(&output, 1280, 800, 0, 0));
        assert!(!layout_realized(&output, 1366, 768, 1440, 0));
        assert!(!layout_realized(&output, 1280, 800, 1440, 120));
    }

    /// Logical layout ids and raw Win32 names resolve to the same primary-first monitors.
    /// A monitor the host has is shown as it is, and none is made in its place.
    #[test]
    fn a_second_display_is_made_only_where_the_host_has_none() {
        let monitor = |name: &str, primary: bool| Output {
            name: name.to_string(),
            adapter: String::new(),
            width: 1920,
            height: 1080,
            refresh: 60.0,
            x: 0,
            y: 0,
            primary,
        };
        let primary = monitor(r"\\.\DISPLAY9", true);
        assert!(second_is_to_be_made(&[]));
        assert!(second_is_to_be_made(std::slice::from_ref(&primary)));
        let desk = monitor(r"\\.\DISPLAY1", false);
        assert!(!second_is_to_be_made(&[primary, desk]));
    }

    #[test]
    fn layout_keys_resolve_to_primary_first_windows_monitors() {
        let outputs = vec![
            Output {
                name: "\\\\.\\DISPLAY1".into(),
                adapter: "Virtual Display Driver".into(),
                width: 1920,
                height: 1080,
                refresh: 60.0,
                x: 0,
                y: 0,
                primary: true,
            },
            Output {
                name: "\\\\.\\DISPLAY12".into(),
                adapter: "Virtual Display Driver".into(),
                width: 1280,
                height: 720,
                refresh: 60.0,
                x: 1920,
                y: 0,
                primary: false,
            },
        ];
        assert_eq!(
            layout_monitor(&outputs, "primary").map(|o| o.name.as_str()),
            Some("\\\\.\\DISPLAY1")
        );
        assert_eq!(
            layout_monitor(&outputs, "display2").map(|o| o.name.as_str()),
            Some("\\\\.\\DISPLAY12")
        );
        assert_eq!(
            layout_monitor(&outputs, "\\\\.\\DISPLAY12").map(|o| o.name.as_str()),
            Some("\\\\.\\DISPLAY12")
        );
        assert!(layout_monitor(&outputs, "display3").is_none());
    }

    /// A Virtual Display Driver output takes a transient advertised mode and gives it back:
    /// the browser-resize path on hardware that has the driver installed.
    #[test]
    #[ignore = "requires the Virtual Display Driver (Root\\MttVDD) installed"]
    fn a_virtual_display_driver_output_accepts_and_restores_a_transient_mode() {
        crate::http::testing::ensure_settings();
        let list = outputs();
        let Some(original) = list.iter().find(|o| is_dynamic_output(&o.name)).cloned() else {
            eprintln!("skipped: no Virtual Display Driver output enumerates");
            return;
        };
        let (fit_w, fit_h) = fit_mode(&original.name, 2560, 1440, Some(60.0))
            .expect("the driver advertises a mode a 2560x1440 request fits");
        assert!(
            set_mode_transient(
                &original.name,
                fit_w,
                fit_h,
                Some(60.0),
                Some(original.x),
                Some(original.y)
            ),
            "transient {fit_w}x{fit_h} must realize on {}",
            original.name
        );
        let resized = current_mode(&original.name).expect("the output still enumerates");
        assert_eq!((resized.width, resized.height), (fit_w, fit_h));
        assert!(
            set_mode_transient(
                &original.name,
                original.width,
                original.height,
                Some(original.refresh),
                Some(original.x),
                Some(original.y)
            ),
            "the original mode must restore"
        );
        let restored = current_mode(&original.name).expect("the output still enumerates");
        assert_eq!(
            (restored.width, restored.height),
            (original.width, original.height)
        );
    }

    /// Every display id names the monitor its capture shows, in the same place: a click on a second
    /// screen lands on the monitor that screen shows.
    #[test]
    fn the_layout_counts_the_monitors_as_the_capture_does() {
        let captured = pixelflux::ScreenCapture::new().list_outputs().unwrap();
        let laid_out = outputs();
        assert_eq!(captured.len(), laid_out.len());
        for ((id, x, y, width, height, ..), output) in captured.into_iter().zip(&laid_out) {
            let at = (output.x, output.y, output.width, output.height);
            assert_eq!(at, (x, y, width, height), "monitor {id} is {}", output.name);
            let key = match id {
                0 => crate::core::PRIMARY_DISPLAY.to_string(),
                _ => format!("display{}", id + 1),
            };
            assert_eq!(output_layout(&key), Some(Layout::new(x, y, width, height)));
        }
    }

    /// Requires an interactive Windows desktop; run with `--ignored`.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn displays_are_enumerated() {
        let list = outputs();
        assert!(!list.is_empty(), "Windows must offer at least one display");
        assert!(
            list.iter().any(|o| o.primary),
            "one display must be primary"
        );
    }
}
