/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The device that takes a stylus' pressure and tilt, where one is installed.
//!
//! A virtual digitizer on the host can carry pressure, tilt and tool identity to applications
//! that read them; `SendInput` cannot. Until such a device is installed, [`emit`] declines the
//! sample and the pointer path injects the pen as a mouse press instead, so a stylus always
//! draws. The sink is installed once, by the Windows device that owns the digitizer, and a
//! sample is offered on the caller's thread without a lock held across the call.

use std::sync::{Arc, OnceLock};

/// One stylus sample, in stream pixels with the wire's button mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PenSample {
    /// The position in the stream's pixels, before the display's layout offset.
    pub x: i32,
    /// The vertical position in the stream's pixels.
    pub y: i32,
    /// The held buttons, numbered as the mouse path numbers them.
    pub buttons: u32,
    /// Tip pressure, from 0 to 65535.
    pub pressure: u16,
    /// Tilt along the digitizer's x axis, in degrees from -90 to 90.
    pub tilt_x: i8,
    /// Tilt along the digitizer's y axis, in degrees from -90 to 90.
    pub tilt_y: i8,
    /// The tool: 0 pen, 1 eraser, 2 brush, 3 pencil, for a device that names tools.
    pub tool: u8,
}

/// The host device that receives stylus samples.
pub(crate) trait PenSink: Send + Sync {
    /// Accept one sample.
    fn sample(&self, sample: PenSample);
}

static SINK: OnceLock<Arc<dyn PenSink>> = OnceLock::new();

/// Install the host's pen device; a second install leaves the first in place.
#[cfg(target_os = "windows")]
pub(crate) fn install(sink: Arc<dyn PenSink>) {
    let _ = SINK.set(sink);
}

/// Whether a device is installed to take samples.
pub(crate) fn installed() -> bool {
    SINK.get().is_some()
}

/// Offer a sample to one device, or decline it when none is offered.
fn offer(sink: Option<&Arc<dyn PenSink>>, sample: PenSample) -> bool {
    let Some(sink) = sink else {
        return false;
    };
    sink.sample(sample);
    true
}

/// Offer a sample to the installed device, reporting whether it was taken.
pub(crate) fn emit(sample: PenSample) -> bool {
    offer(SINK.get(), sample)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Recorder(Arc<Mutex<Vec<PenSample>>>);

    impl PenSink for Recorder {
        fn sample(&self, sample: PenSample) {
            self.0.lock().unwrap().push(sample);
        }
    }

    #[test]
    fn a_pen_sample_reaches_the_offered_device() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn PenSink> = Arc::new(Recorder(received.clone()));
        let sample = PenSample {
            x: 12,
            y: 34,
            buttons: 1,
            pressure: 32_000,
            tilt_x: -15,
            tilt_y: 20,
            tool: 1,
        };
        assert!(!offer(None, sample));
        assert!(offer(Some(&sink), sample));
        assert_eq!(received.lock().unwrap().as_slice(), &[sample]);
    }
}
