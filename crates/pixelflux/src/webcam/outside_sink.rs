/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The camera's consumers on a system whose virtual camera is not this library's to make: the one
//! the caller hands in with `VirtualCamera::start_with`, or none.

use std::sync::{Arc, Mutex};

use super::camera::Stats;
use super::ring::Ring;

/// Where a camera's pictures go on a system this library makes no camera on.
pub trait CameraSink: Send + Sync {
    /// Show `frame`, a whole picture in the format the camera was started with.
    fn publish(&self, frame: &[u8]);

    /// Whether an application reads the camera now.
    fn is_read(&self) -> bool;
}

/// What the camera reports of its clients.
pub(super) struct Shared(Option<Arc<dyn CameraSink>>);

impl Shared {
    /// One where the sink is read: it does not say by how many.
    pub(super) fn clients(&self) -> usize {
        self.0
            .as_ref()
            .map_or(0, |sink| usize::from(sink.is_read()))
    }

    pub(super) fn socket_path(&self) -> &str {
        ""
    }
}

/// The sink the decoder thread publishes through.
pub(super) struct Sinks(Option<Arc<dyn CameraSink>>);

impl Sinks {
    /// No consumer: the decoder thread runs as it does elsewhere, and nobody reads the camera.
    pub(super) fn start(
        _socket_path: &str,
        _ring: &Ring,
        _device_setting: &str,
        _want_pipewire: bool,
        _pipewire_node_name: &str,
    ) -> Result<(Shared, Self), String> {
        Ok((Shared(None), Self(None)))
    }

    /// The caller's.
    pub(super) fn through(sink: Arc<dyn CameraSink>) -> (Shared, Self) {
        (Shared(Some(sink.clone())), Self(Some(sink)))
    }

    pub(super) fn write_initial_frame(&mut self, frame: &[u8]) {
        if let Some(sink) = &self.0 {
            sink.publish(frame);
        }
    }

    pub(super) fn fan_out(&mut self, ring: &Ring, _ts: u64, _stats: &Stats) {
        if let (Some(sink), Some(frame)) = (&self.0, ring.latest_frame()) {
            sink.publish(frame);
        }
    }

    pub(super) fn has_reader(&self) -> bool {
        self.0.as_ref().is_some_and(|sink| sink.is_read())
    }

    pub(super) fn device_path(&self) -> Arc<Mutex<String>> {
        Arc::default()
    }

    pub(super) fn pipewire_active(&self) -> bool {
        false
    }
}
