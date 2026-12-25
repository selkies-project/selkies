/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The reset and power button of the virtual machine a session shows, for whoever runs it beside
//! the server (`selkies qemu`). The primary display's controller page presses them with a `vm`
//! message, where the `vm_controls` setting offers them.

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
