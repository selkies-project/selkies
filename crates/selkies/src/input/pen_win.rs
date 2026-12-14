/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows side of the virtual pen: a user-mode client of the VHF driver in
//! `addons/virtual-pen`, installed as the session's pen sink when the driver is present.
//!
//! The driver publishes a standard HID digitizer, so applications read pressure and tilt
//! through Windows Ink. Reports travel over a named pipe; when no driver is installed the sink
//! is not installed at all and the pointer path injects the pen as a mouse, as it always has.
//! The pipe is best-effort: a sample lost to a write error reconnects the next time rather than
//! stalling the input worker.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use log::debug;

use super::pen::{PenSample, PenSink};

/// The pipe the driver listens on.
const PIPE: &str = r"\\.\pipe\selkies-pen";
/// The report length both sides agree on.
const REPORT_LEN: usize = 20;
/// The report format's version.
const REPORT_VERSION: u16 = 1;

static NO_DRIVER_NOTICE: AtomicBool = AtomicBool::new(false);

/// The HID digitizer's button and tool bits, in the driver's report byte.
const FLAG_TIP: u8 = 1 << 0;
const FLAG_BARREL: u8 = 1 << 1;
const FLAG_ERASER: u8 = 1 << 2;
const FLAG_INVERT: u8 = 1 << 3;
const FLAG_IN_RANGE: u8 = 1 << 4;

/// The mouse mask's eraser button, folded into the primary click on the fallback path.
const MASK_ERASER: u32 = 1 << 5;
const MASK_PRIMARY: u32 = 1 << 0;
const MASK_SECONDARY: u32 = 1 << 2;

/// Encode one sample as the fixed little-endian report the driver reads.
fn encode(sample: &PenSample) -> [u8; REPORT_LEN] {
    let mut out = [0u8; REPORT_LEN];
    out[0..4].copy_from_slice(b"SELP");
    out[4..6].copy_from_slice(&REPORT_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(REPORT_LEN as u16).to_le_bytes());
    let x = u16::try_from(sample.x.clamp(0, i32::from(u16::MAX))).unwrap_or(u16::MAX);
    let y = u16::try_from(sample.y.clamp(0, i32::from(u16::MAX))).unwrap_or(u16::MAX);
    out[8..10].copy_from_slice(&x.to_le_bytes());
    out[10..12].copy_from_slice(&y.to_le_bytes());
    out[12..14].copy_from_slice(&sample.pressure.to_le_bytes());
    out[14] = sample.tilt_x as u8;
    out[15] = sample.tilt_y as u8;
    out[16] = sample.tool;
    let eraser = sample.tool == 1 || sample.buttons & MASK_ERASER != 0;
    let contact = sample.buttons & (MASK_PRIMARY | MASK_ERASER) != 0;
    let mut flags = if contact { FLAG_TIP } else { 0 };
    if sample.buttons & MASK_SECONDARY != 0 {
        flags |= FLAG_BARREL;
    }
    if eraser {
        flags |= FLAG_ERASER | FLAG_INVERT;
    }
    out[17] = flags | FLAG_IN_RANGE;
    out
}

/// The pen device, owning the pipe to the driver.
struct PenDevice {
    pipe: Mutex<Option<File>>,
}

impl PenDevice {
    fn new() -> Self {
        PenDevice {
            pipe: Mutex::new(None),
        }
    }

    /// Open the fixed driver's pipe, reporting whether it is listening.
    #[expect(
        clippy::disallowed_methods,
        reason = "the pen driver's fixed named pipe is never a request-selected filesystem path"
    )]
    fn connect(&self) -> bool {
        let Ok(file) = OpenOptions::new().write(true).open(PIPE) else {
            if !NO_DRIVER_NOTICE.swap(true, Ordering::Relaxed) {
                debug!(target: "input", "No virtual pen driver on {PIPE}; stylus input uses the mouse path");
            }
            return false;
        };
        *self.pipe.lock().unwrap() = Some(file);
        true
    }
}

impl PenSink for PenDevice {
    fn sample(&self, sample: PenSample) {
        let report = encode(&sample);
        let mut guard = self.pipe.lock().unwrap();
        let write = guard
            .as_mut()
            .map(|file| file.write_all(&report))
            .unwrap_or_else(|| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "no virtual pen driver",
                ))
            });
        if write.is_err() {
            *guard = None;
            drop(guard);
            self.connect();
        }
    }
}

/// Install the virtual pen where the driver is available; otherwise leave the mouse fallback
/// in place.
pub(crate) fn install_pen_device() {
    if !crate::settings::settings().vnc_url().is_empty() {
        return;
    }
    let device = PenDevice::new();
    if device.connect() {
        super::pen::install(Arc::new(device));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pen_report_carries_pressure_tilt_and_tool() {
        let report = encode(&PenSample {
            x: 500,
            y: 700,
            buttons: MASK_PRIMARY,
            pressure: 32_000,
            tilt_x: -15,
            tilt_y: 20,
            tool: 2,
        });
        assert_eq!(&report[0..4], b"SELP");
        assert_eq!(&report[8..10], &500u16.to_le_bytes());
        assert_eq!(&report[10..12], &700u16.to_le_bytes());
        assert_eq!(&report[12..14], &32_000u16.to_le_bytes());
        assert_eq!(report[14], (-15i8) as u8);
        assert_eq!(report[15], 20);
        assert_eq!(report[16], 2);
        assert_eq!(report[17], FLAG_TIP | FLAG_IN_RANGE);
    }

    #[test]
    fn an_eraser_report_sets_the_eraser_and_invert_bits() {
        let report = encode(&PenSample {
            x: 0,
            y: 0,
            buttons: MASK_ERASER,
            pressure: 100,
            tilt_x: 0,
            tilt_y: 0,
            tool: 1,
        });
        assert_eq!(
            report[17],
            FLAG_TIP | FLAG_ERASER | FLAG_INVERT | FLAG_IN_RANGE
        );
    }
}
