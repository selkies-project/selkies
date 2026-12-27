/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The reset and power button of the virtual machine a session shows, for whoever runs it beside
//! the server (`selkies qemu`). The primary display's controller page presses them with a `vm`
//! message, where the `vm_controls` setting offers them.
//!
//! What a page copies or uploads reaches that machine through an agent in it, and a machine without
//! one is told of here ([`lacks_agent`]).

use std::sync::OnceLock;

use log::{info, warn};
use tokio::sync::mpsc;

/// Presses waiting for the machine: a page that sends more than it takes loses them.
const WAITING: usize = 4;

/// A button on the front of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    /// Restarts the machine at once, whatever its system is doing.
    Reset,
    /// Asks its system to shut down, as a short press of the power button does.
    Power,
}

impl Button {
    /// The button a `vm` message names.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "reset" => Some(Self::Reset),
            "power" => Some(Self::Power),
            _ => None,
        }
    }
}

/// Why a machine without an agent takes no copy and no upload; the pages have it in their own
/// languages (`notifications.machineNoAgent` of the dashboard).
pub const NO_AGENT: &str = "No guest agent runs in this virtual machine, so copies and uploads do not \
     reach it. Sign in to it, or install spice-vdagent there (virtio-win-guest-tools on Windows).";

/// The system action that tells a page so, after a copy.
pub const NO_AGENT_ACTION: &str = "machine_no_agent";

static LACKS_AGENT: OnceLock<Box<dyn Fn() -> bool + Send + Sync>> = OnceLock::new();

/// Lets `lacks` say whether this process's one machine is without an agent.
pub fn watch_agent(lacks: impl Fn() -> bool + Send + Sync + 'static) {
    let _ = LACKS_AGENT.set(Box::new(lacks));
}

/// Whether the session is a machine without an agent; one that is yet to start does not count.
pub fn lacks_agent() -> bool {
    LACKS_AGENT.get().is_some_and(|lacks| lacks())
}

static PRESSED: OnceLock<mpsc::Sender<Button>> = OnceLock::new();

/// The presses of this process's one machine; `None` where something takes them already.
pub fn buttons() -> Option<mpsc::Receiver<Button>> {
    let (pressed, presses) = mpsc::channel(WAITING);
    PRESSED.set(pressed).ok().map(|()| presses)
}

/// Presses `button` for a page.
pub fn press(button: Button) {
    match PRESSED.get().map(|machine| machine.try_send(button)) {
        Some(Ok(())) => info!(target: "input", "The page pressed the machine's {button:?} button"),
        Some(Err(_)) => warn!(target: "input", "The machine takes no more button presses now"),
        None => warn!(target: "input", "No virtual machine here has a {button:?} button"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dashboard and the native client know the refusal by its English text.
    #[test]
    fn the_refusal_of_a_machine_without_an_agent_is_the_dashboards() {
        let table = include_str!("../../selkies-ui/locales/en.json");
        let table: serde_json::Value = serde_json::from_str(table).unwrap();
        assert_eq!(table["notifications.machineNoAgent"], NO_AGENT);
    }
}
