/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The sound server's control plane on Windows, where there is none: WASAPI owns its devices and
//! pcmflux opens them itself, so `open` never opens and there is nothing to provision, route, or
//! unload.

/// The control backend a session has where no sound server runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// No sound-server control plane; the OS owns the devices.
    None,
}

impl BackendKind {
    /// The backend's name as the log and the suites spell it.
    pub fn as_str(self) -> &'static str {
        "none"
    }
}

/// One node of the sound server's graph, which no backend here exposes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PulseNode {
    /// The node's name.
    pub name: String,
    /// The loaded module's index, where one was loaded.
    pub module: Option<u32>,
    /// The node's property list; none is exposed without a sound server.
    pub proplist: std::collections::HashMap<String, String>,
}

/// The control plane of a sound server that cannot be reached, as the Linux one answers for it.
pub struct AudioControl;

impl AudioControl {
    /// A control plane named for its client; it never opens.
    pub fn new(_client_name: &str) -> Self {
        AudioControl
    }

    /// Never opens.
    pub async fn open(&mut self) -> bool {
        false
    }

    /// No backend to connect to: WASAPI owns the devices where it exists.
    pub fn backend(&self) -> Option<BackendKind> {
        None
    }

    /// Nothing was opened, so there is nothing to close.
    pub async fn close(&mut self) {}

    /// No sinks to list.
    pub async fn sinks(&mut self) -> Vec<PulseNode> {
        Vec::new()
    }

    /// No sources to list.
    pub async fn sources(&mut self) -> Vec<PulseNode> {
        Vec::new()
    }

    /// No sound server runs to list the streams applications play; None when it cannot say.
    pub async fn playing(&mut self) -> Option<Vec<PulseNode>> {
        None
    }

    /// No capture sink to provision: the capture opens its own endpoint.
    pub async fn ensure_capture_sink(&mut self, _audio_device_name: Option<&str>) -> bool {
        false
    }

    /// Nor one that a restarted sound server would lack.
    pub async fn restore_capture_sink(&mut self, _audio_device_name: &str) -> bool {
        false
    }

    /// No stream to route through a sound server.
    pub async fn route_pcmflux(&mut self, _targets: &[&str]) -> Option<String> {
        None
    }

    /// The capture opens its own endpoint; no sound server resolves a name for it.
    pub async fn resolve_capture_source(&mut self, _name: Option<&str>) -> Option<String> {
        None
    }

    /// No sound server runs to load a module on, so no microphone is loaded and none owned.
    pub async fn ensure_virtual_microphone(
        &mut self,
        _audio_device_name: Option<&str>,
        _capturing: bool,
    ) -> (Option<u32>, bool) {
        (None, false)
    }

    /// No module was ever loaded, so there is nothing to unload; the call reports that nothing
    /// was taken down.
    pub async fn unload_module(&mut self, _index: u32) -> bool {
        false
    }

    /// No sound server runs to list the recorders of.
    pub async fn recorders(&mut self, _source_names: &[&str]) -> Vec<String> {
        Vec::new()
    }
}

/// No sink is provisioned: a capture opens the endpoint it names.
pub async fn ensure_capture_sink(_audio_device_name: Option<&str>, _client_name: &str) -> bool {
    false
}
