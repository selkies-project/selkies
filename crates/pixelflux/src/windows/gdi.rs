/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A monitor read by GDI, where the system gives no other capture: a virtual machine without a
//! display driver, or a remote session of an older system.
//!
//! GDI tells of no change, so the screen is read every time the capture would wait for one, at
//! the stream's size, and the pipeline finds what changed. An HDR desktop comes mapped to 8 bits
//! by the system.

use std::ffi::c_void;
use std::time::Duration;

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HALFTONE, HBITMAP, HDC, HGDIOBJ,
    ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, ICONINFO,
};

use super::monitors::Monitor;
use super::wait::Alarm;
use crate::capturer::fit::{Geometry, Size};
use crate::capturer::{Capturer, Changed, Facts, Lost, Payload, Picture};

/// The memory a monitor is read into, and the desktop it is read from.
pub(super) struct Gdi {
    facts: Facts,
    monitor: Monitor,
    geometry: Geometry,
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    /// What the memory context held before the bitmap.
    before: HGDIOBJ,
    pixels: *mut c_void,
    cursor: bool,
    captured_ns: Option<i64>,
    changed: bool,
    alarm: Alarm,
}

impl Gdi {
    /// Read `monitor` at the output size of `geometry`, with the pointer drawn in where `cursor`.
    pub fn open(monitor: &Monitor, geometry: Geometry, cursor: bool) -> Result<Self, String> {
        let alarm = Alarm::new()?;
        let (width, height) = (geometry.output.width as i32, geometry.output.height as i32);
        let layout = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative: the first row is the top one.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the objects made here are released by `Drop`, or here where one is missing.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err("the desktop has no device context".into());
            }
            let memory = CreateCompatibleDC(Some(screen));
            let mut pixels = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(screen), &layout, DIB_RGB_COLORS, &mut pixels, None, 0);
            let bitmap = match bitmap {
                Ok(bitmap) if !memory.is_invalid() && !pixels.is_null() => bitmap,
                made => {
                    if let Ok(bitmap) = &made {
                        let _ = DeleteObject((*bitmap).into());
                    }
                    let _ = DeleteDC(memory);
                    ReleaseDC(None, screen);
                    return Err(format!("no {width}x{height} bitmap: {:?}", made.err()));
                }
            };
            let before = SelectObject(memory, bitmap.into());
            SetStretchBltMode(memory, HALFTONE);
            let _ = SetBrushOrgEx(memory, 0, 0, None);
            Ok(Self {
                facts: Facts {
                    path: "GDI",
                    width: geometry.source.width,
                    height: geometry.source.height,
                    hdr_white: None,
                },
                monitor: monitor.clone(),
                geometry,
                screen,
                memory,
                bitmap,
                before,
                pixels,
                cursor,
                captured_ns: None,
                changed: false,
                alarm,
            })
        }
    }

    /// Read the monitor as it is.
    fn grab(&mut self) -> Result<(), String> {
        let Geometry { source, output } = self.geometry;
        let (x, y) = (self.monitor.bounds.left, self.monitor.bounds.top);
        let (w, h) = (output.width as i32, output.height as i32);
        // SAFETY: the contexts and the bitmap are this capture's own.
        unsafe {
            if source == output {
                BitBlt(self.memory, 0, 0, w, h, Some(self.screen), x, y, SRCCOPY)
            } else {
                StretchBlt(
                    self.memory,
                    0,
                    0,
                    w,
                    h,
                    Some(self.screen),
                    x,
                    y,
                    source.width as i32,
                    source.height as i32,
                    SRCCOPY,
                )
                .ok()
            }
            .map_err(|e| format!("the desktop cannot be read: {e}"))?;
            if self.cursor {
                self.draw_cursor();
            }
            let _ = GdiFlush();
        }
        self.captured_ns = Some(crate::clock::now_ns());
        self.changed = true;
        Ok(())
    }

    /// Draw the pointer where it is, at the picture's scale.
    unsafe fn draw_cursor(&self) {
        let mut shown = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the calls fill the structures they are handed, and the two bitmaps
        // `GetIconInfo` makes are deleted here.
        unsafe {
            if GetCursorInfo(&mut shown).is_err() || shown.flags != CURSOR_SHOWING {
                return;
            }
            let mut icon = ICONINFO::default();
            if GetIconInfo(shown.hCursor.into(), &mut icon).is_err() {
                return;
            }
            let _ = DeleteObject(icon.hbmMask.into());
            let _ = DeleteObject(icon.hbmColor.into());
            let Geometry { source, output } = self.geometry;
            let at = |v: i32, hot: u32, origin: i32, from: u32, to: u32| {
                ((i64::from(v) - i64::from(hot) - i64::from(origin)) * i64::from(to)
                    / i64::from(from.max(1))) as i32
            };
            let bounds = self.monitor.bounds;
            let _ = DrawIconEx(
                self.memory,
                at(
                    shown.ptScreenPos.x,
                    icon.xHotspot,
                    bounds.left,
                    source.width,
                    output.width,
                ),
                at(
                    shown.ptScreenPos.y,
                    icon.yHotspot,
                    bounds.top,
                    source.height,
                    output.height,
                ),
                shown.hCursor.into(),
                0,
                0,
                0,
                None,
                DI_NORMAL,
            );
        }
    }
}

/// The pixels of `monitor` as it is now, as packed B,G,R,X rows without the pointer.
pub(crate) fn read(monitor: &Monitor) -> Result<Vec<u8>, String> {
    let size = Size {
        width: monitor.width(),
        height: monitor.height(),
    };
    let geometry = Geometry {
        source: size,
        output: size,
    };
    let mut screen = Gdi::open(monitor, geometry, false)?;
    screen.grab()?;
    let picture = screen.picture().ok_or("the desktop was not read")?;
    Ok(picture.payload.rows().0.to_vec())
}

impl Capturer for Gdi {
    fn facts(&self) -> &Facts {
        &self.facts
    }

    fn poll(&mut self, wait: Duration) -> Result<bool, Lost> {
        if !wait.is_zero() {
            self.alarm.wait(None, wait);
        }
        self.grab().map_err(Lost::source)?;
        Ok(true)
    }

    fn picture(&self) -> Option<Picture<'_>> {
        let captured_ns = self.captured_ns?;
        let row = self.geometry.output.width as usize * 4;
        // SAFETY: the bitmap holds the rows until this capture drops, and `grab` alone writes it.
        let rows = unsafe {
            std::slice::from_raw_parts(
                self.pixels as *const u8,
                row * self.geometry.output.height as usize,
            )
        };
        Some(Picture {
            payload: Payload::bgra(rows, row),
            changed: if self.changed {
                Changed::Somewhere
            } else {
                Changed::Nothing
            },
            captured_ns,
        })
    }

    fn coded(&mut self) {
        self.changed = false;
    }

    fn show_cursor(&mut self, shown: bool) {
        self.cursor = shown;
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        // SAFETY: the bitmap leaves its context before both go.
        unsafe {
            SelectObject(self.memory, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.memory);
            ReleaseDC(None, self.screen);
        }
    }
}
