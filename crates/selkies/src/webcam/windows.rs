/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The webcam of a Windows host: the camera of `selkies-camera` as the sink of pixelflux's decoder.

use std::sync::{Arc, OnceLock};

use log::info;
use pixelflux::webcam::{CameraSink, VirtualCamera, VirtualCameraSettings};
use selkies_camera::client::{self, Camera};
use selkies_camera::picture::{LONGEST, Size};

/// The name applications list the camera under, to which Windows adds that it is a virtual one.
const NAME: &str = "Selkies Virtual Camera";

struct Sink(Camera);

impl CameraSink for Sink {
    fn publish(&self, frame: &[u8]) {
        self.0.publish(frame);
    }

    fn is_read(&self) -> bool {
        self.0.is_read()
    }
}

/// Whether this host can have the camera, asked once; the log says what it lacks.
pub(super) fn has_camera() -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| match client::available() {
        Ok(()) => true,
        Err(missing) => {
            info!(target: "webcam", "No webcam on this host: {missing}");
            false
        }
    })
}

/// Make the camera and start `cam` with it.
pub(super) fn start(cam: &VirtualCamera, settings: &VirtualCameraSettings) -> Result<(), String> {
    let size = Size::new(settings.width & !1, settings.height & !1).ok_or_else(|| {
        format!(
            "a camera of {}x{} is not to be had: a side has 2 to {LONGEST} pixels",
            settings.width, settings.height
        )
    })?;
    let camera = Camera::start(NAME, size)?;
    cam.start_with(settings, Arc::new(Sink(camera)))
        .map_err(|e| e.to_string())
}
