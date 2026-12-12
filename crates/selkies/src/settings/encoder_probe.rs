/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The hardware encoder probe, run beside the server's startup rather than ahead of it.
//!
//! Learning what the encode node serves opens its GPU (`pixelflux::hardware_encoders`), about
//! half a second on NVIDIA, and nothing the compositor, the window manager, or the listener
//! bring up reads the answer. [`start`] runs the probe on a blocking thread while they come up
//! and narrows the encoder menu with it ([`Settings::narrow_encoders`]) when it lands; a server
//! with no encode node narrows at once and starts no thread, so its start pays nothing.
//!
//! The answer is the clients': the `SETTINGS` payload's encoder menu and `encoder_backends`,
//! the encoder a stream resolves, and the fallback ladder. So each transport's socket awaits
//! [`resolved`] before it upgrades, as the diagnostics bundle does before it reads the probe,
//! and a page that connects while the probe runs waits for it rather than being shown
//! encoders the GPU cannot serve and then a changed menu. A probe that panics narrows the menu
//! to the software encoders, as a host without an encode node is.

use std::sync::LazyLock;

use log::error;
use tokio::sync::watch;

use super::{HardwareProbe, Settings, hardware_probe, settings, settings_mut};

/// Whether a probe is running whose answer the encoder menu still waits for.
#[derive(Debug)]
pub struct Gate(watch::Sender<bool>);

impl Gate {
    /// A gate with no probe pending.
    pub fn new() -> Self {
        Self(watch::Sender::new(false))
    }

    /// Hold every [`Gate::opened`] waiter until [`Gate::open`].
    pub fn hold(&self) {
        self.0.send_replace(true);
    }

    /// Release the waiters, and let every later one through at once.
    pub fn open(&self) {
        self.0.send_replace(false);
    }

    /// Wait until no probe is pending.
    pub async fn opened(&self) {
        // The sender lives as long as the gate, so the wait ends only when it opens.
        let _ = self.0.subscribe().wait_for(|pending| !*pending).await;
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

/// The process's gate, open until [`start`] holds it for a probe.
static GATE: LazyLock<Gate> = LazyLock::new(Gate::new);

/// Start learning which encoders this host serves without waiting for the answer: where the
/// settings name an encode node, the probe runs on a blocking thread and the gate holds until
/// it has narrowed the menu; otherwise the menu is narrowed to the software encoders here.
pub fn start() {
    let (node, auto_gpu) = {
        let s = settings();
        (s.encode_node_index(), s.auto_gpu().to_string())
    };
    let Some(node) = node else {
        settings_mut().narrow_encoders(HardwareProbe::default());
        return;
    };
    GATE.hold();
    tokio::task::spawn_blocking(move || {
        let probe = std::panic::catch_unwind(|| hardware_probe(node, &auto_gpu))
            .unwrap_or_else(|_| {
                error!(target: "settings", "The hardware encoder probe failed; offering the software encoders alone.");
                HardwareProbe::default()
            });
        narrow_and_open(&mut settings_mut(), &GATE, probe);
    });
}

/// Narrow `settings`' encoder menu with `probe`, then open `gate`, so no waiter reads the
/// menu before it holds the answer.
fn narrow_and_open(settings: &mut Settings, gate: &Gate, probe: HardwareProbe) {
    settings.narrow_encoders(probe);
    gate.open();
}

/// Wait until the encoder menu holds this host's answer; at once where no probe runs.
pub async fn resolved() {
    GATE.opened().await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A waiter on a held gate stays held until it opens, and one after passes at once.
    #[tokio::test]
    async fn a_held_gate_holds_its_waiters_until_it_opens() {
        let gate = Gate::new();
        tokio::time::timeout(Duration::from_millis(50), gate.opened())
            .await
            .expect("a gate no probe holds lets a waiter through");
        gate.hold();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.opened())
                .await
                .is_err(),
            "a held gate lets nobody through"
        );
        gate.open();
        tokio::time::timeout(Duration::from_millis(50), gate.opened())
            .await
            .expect("an opened gate lets a waiter through");
    }

    /// The gate opens only once the menu holds the answer: a waiter released by it reads the
    /// probe's backends, never the unresolved menu.
    #[test]
    fn the_menu_is_narrowed_before_the_gate_opens() {
        let mut s = Settings::parse(&[], &|_| None);
        let gate = Gate::new();
        gate.hold();
        assert!(s.encoder_backends().is_none());
        narrow_and_open(&mut s, &gate, HardwareProbe::default());
        assert!(!*gate.0.borrow(), "the gate opened");
        assert!(s.encoder_backends().is_some(), "the menu holds the probe");
    }
}
