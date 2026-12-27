/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The desktop's monitors: their order, which one an ID names, and what the display configuration
//! says of each.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LPARAM, LUID, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, PCWSTR};

use super::{Physical, text};

/// One monitor as `(id, x, y, width, height, scale, capturing)`.
pub type OutputDesc = (u32, i32, i32, i32, i32, f64, bool);

/// One monitor of the desktop.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Monitor {
    pub handle: HMONITOR,
    /// Its place on the desktop, in its own pixels.
    pub bounds: RECT,
    /// Its display's name (`\\.\DISPLAY1`), which a mode change leaves as it is and a handle does
    /// not survive.
    pub device: String,
    pub primary: bool,
    /// An output of the Virtual Display Driver.
    pub virtual_display: bool,
}

impl Monitor {
    pub fn width(&self) -> u32 {
        (self.bounds.right - self.bounds.left).max(0) as u32
    }

    pub fn height(&self) -> u32 {
        (self.bounds.bottom - self.bounds.top).max(0) as u32
    }
}

/// One monitor as a consumer that sets modes and places input tells it from the others.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// Its display's name (`\\\\.\\DISPLAY1`).
    pub name: String,
    /// What the system calls the adapter that shows it.
    pub adapter: String,
    /// `(x, y, width, height)` on the desktop, in its own pixels.
    pub bounds: (i32, i32, i32, i32),
    pub primary: bool,
}

/// The displays the system knows, whether or not one shows a part of the desktop: the name of
/// each, what its adapter is called, and that adapter's hardware ID.
fn devices() -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: the call fills the structure whose size it is told.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        found.push((
            text(&device.DeviceName),
            text(&device.DeviceString),
            text(&device.DeviceID),
        ));
    }
    found
}

/// What the system says of the monitor `handle` now: where it is, its display's name, and whether
/// it is the primary one; `None` once it is gone.
pub(super) fn info(handle: HMONITOR) -> Option<(RECT, String, bool)> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the call fills the structure, the extended one its size says it is.
    unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }
        .as_bool()
        .then(|| {
            (
                info.monitorInfo.rcMonitor,
                text(&info.szDevice),
                info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            )
        })
}

/// Append one monitor's handle to the vector `data` points at.
unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `list` hands its vector over for the length of the enumeration.
    unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) }.push(handle);
    true.into()
}

/// Every monitor, the primary one first, then the outputs of the Virtual Display Driver, then the
/// others, each group in the system's order. A monitor's ID is its place here, so the second
/// screen of a session is the driver's second output and no console ahead of it.
pub(crate) fn list() -> Vec<Monitor> {
    let _pixels = Physical::enter();
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback runs within the call, on the vector it borrows.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&raw mut handles) as isize),
        )
    };
    let drivers: Vec<String> = devices()
        .into_iter()
        .filter(|(_, _, id)| id.to_ascii_lowercase().starts_with("root\\mttvdd"))
        .map(|(name, ..)| name)
        .collect();
    let mut monitors: Vec<Monitor> = handles
        .into_iter()
        .filter_map(|handle| {
            let (bounds, device, primary) = info(handle)?;
            Some(Monitor {
                handle,
                bounds,
                virtual_display: drivers.contains(&device),
                device,
                primary,
            })
        })
        .collect();
    monitors.sort_by_key(|m| (!m.primary, !m.virtual_display));
    monitors
}

/// The names of all displays, in that order.
pub(super) fn names() -> Vec<String> {
    list().into_iter().map(|m| m.device).collect()
}

/// The monitor `id` names.
pub(crate) fn at(id: u32) -> Option<Monitor> {
    list().into_iter().nth(id as usize)
}

/// The monitor on the display `device`.
pub(super) fn on(device: &str) -> Option<Monitor> {
    list().into_iter().find(|m| m.device == device)
}

/// Every monitor by its display's name, in the order of [`list`], which a capture's `display_id`
/// counts by: who sets a monitor's mode or puts the pointer on it goes by this list and no other,
/// so what a page calls its second screen is one monitor for all of them.
pub fn displays() -> Vec<Display> {
    let devices = devices();
    list()
        .into_iter()
        .map(|m| Display {
            adapter: devices
                .iter()
                .find(|(name, ..)| *name == m.device)
                .map_or_else(String::new, |(_, adapter, _)| adapter.clone()),
            bounds: (
                m.bounds.left,
                m.bounds.top,
                m.width() as i32,
                m.height() as i32,
            ),
            primary: m.primary,
            name: m.device,
        })
        .collect()
}

/// Every monitor for a consumer, with whether a capture of this process has it. A monitor is
/// captured in its own pixels, so its scale is one.
pub(crate) fn outputs() -> Vec<OutputDesc> {
    let monitors = list();
    let captured = captured().lock().unwrap();
    monitors
        .into_iter()
        .zip(0..)
        .map(|(m, id)| {
            (
                id,
                m.bounds.left,
                m.bounds.top,
                m.width() as i32,
                m.height() as i32,
                1.0,
                captured.contains_key(&m.device),
            )
        })
        .collect()
}

/// How many captures each display has, by its name.
fn captured() -> &'static Mutex<HashMap<String, usize>> {
    static CAPTURED: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    CAPTURED.get_or_init(Mutex::default)
}

/// Counts one display as captured until it drops.
pub(super) struct Claim(String);

impl Claim {
    pub fn new(device: &str) -> Self {
        *captured()
            .lock()
            .unwrap()
            .entry(device.to_string())
            .or_default() += 1;
        Self(device.to_string())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut captured = captured().lock().unwrap();
        if let Some(count) = captured.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                captured.remove(&self.0);
            }
        }
    }
}

/// What the display configuration says of a display.
pub(super) struct Path {
    /// The adapter its monitor is plugged into.
    pub adapter: LUID,
    /// The luminance it shows SDR white at, as a multiple of 80 nits.
    pub white: f32,
}

/// The active path of the display `device`.
pub(super) fn path(device: &str) -> Option<Path> {
    // SAFETY: each call writes no more elements than the counts it is told, and each request is
    // of the size and kind its header says.
    unsafe {
        let mut paths = Vec::new();
        let mut modes = Vec::new();
        // The configuration may grow between the two calls.
        for _ in 0..3 {
            let (mut path_count, mut mode_count) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
                .ok()
                .ok()?;
            paths.resize(path_count as usize, Default::default());
            modes.resize(mode_count as usize, Default::default());
            let asked = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            paths.truncate(path_count as usize);
            if asked == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            asked.ok().ok()?;
            break;
        }
        paths.iter().find_map(|path| {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut name.header) != 0
                || text(&name.viewGdiDeviceName) != device
            {
                return None;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let told = DisplayConfigGetDeviceInfo(&mut white.header) == 0;
            Some(Path {
                adapter: path.sourceInfo.adapterId,
                white: if told && white.SDRWhiteLevel > 0 {
                    white.SDRWhiteLevel as f32 / 1000.0
                } else {
                    1.0
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A display stays captured until the last of its captures ends, a recorder's among them.
    #[test]
    fn a_display_is_captured_until_its_last_capture_ends() {
        let name = "a display of this test";
        let counted = || captured().lock().unwrap().get(name).copied();
        let first = Claim::new(name);
        let second = Claim::new(name);
        assert_eq!(counted(), Some(2));
        drop(first);
        assert_eq!(counted(), Some(1));
        drop(second);
        assert_eq!(counted(), None);
    }

    /// The desktop has a primary monitor, which is the one `at(0)` names, found again by the name
    /// of its display, with a place and a size.
    #[test]
    fn the_primary_monitor_comes_first() {
        let first = at(0).expect("a desktop has a monitor");
        assert!(first.primary);
        assert!(first.width() > 0 && first.height() > 0);
        assert_eq!(on(&first.device).as_ref(), Some(&first));
        assert_eq!(info(first.handle).unwrap().1, first.device);
        assert_eq!(at(1000), None);
        let named: Vec<String> = displays().into_iter().map(|d| d.name).collect();
        let listed: Vec<String> = list().into_iter().map(|m| m.device).collect();
        assert_eq!(
            named, listed,
            "one order for who captures and who sets modes"
        );
        assert!(displays()[0].primary);
        let (id, _, _, width, height, scale, _) = outputs()[0];
        assert_eq!((id, scale), (0, 1.0));
        assert_eq!(
            (width as u32, height as u32),
            (first.width(), first.height())
        );
    }
}
