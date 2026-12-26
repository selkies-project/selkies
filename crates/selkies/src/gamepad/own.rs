/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Selkies' own driver, in a build with the feature `gamepad-driver`: a user-mode driver
//! (`crates/selkies-pads`) an administrator installs with `selkies pads install`, which also names
//! the one account that may open its device.
//!
//! Each [`Gamepad`] opens the device for itself and plugs its gamepad in through that handle, so the
//! gamepad goes with it, also where the server is killed. Where the driver ends the gamepad, as the
//! machine sleeps or the driver is exchanged, [`Lost`] is told, and the desk ([`super::places`])
//! has the handle closed at once, since Windows does not start a device again while one is open, and
//! plugs a new gamepad in as soon as that works. The reports are made here, of the state the slot
//! keeps; the driver holds each to the size and the number of its gamepad's.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use selkies_pads::device::{self, Until};
use selkies_pads::{
    INTERFACE, IOCTL_OUTPUT, IOCTL_PLUG, IOCTL_STATE, LONGEST_REPORT, OUTPUT_SIZE, Output, SLOTS,
    dualshock4, plug, state, xbox,
};
use windows::Win32::Foundation::{
    ERROR_DEVICE_NOT_CONNECTED, ERROR_INVALID_PARAMETER, ERROR_REVISION_MISMATCH, HANDLE,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};

use super::pad::{Outputs, State};
use super::places::{Kind, Lost, Refusal};

/// How long the driver may take over a request it answers at once.
const ANSWER: Duration = Duration::from_secs(2);
/// The one slot a gamepad uses of its handle's.
const SLOT: u8 = 0;

/// Whether the driver is installed and running.
pub(super) fn installed() -> bool {
    device::interface(INTERFACE).is_some()
}

/// Whether the driver takes gamepads of this server, asked without one coming up: for a slot no
/// client has, which it looks at only once it knows the version and that it has power.
pub(super) fn ready() -> Result<(), Refusal> {
    let no_such_slot = ERROR_INVALID_PARAMETER.0.cast_signed();
    match ask(&open()?, &plug(SLOTS, selkies_pads::Kind::Xbox)) {
        Err(error) if error.raw_os_error() != Some(no_such_slot) => Err(refusal(&error)),
        _ => Ok(()),
    }
}

/// Open the driver's device.
fn open() -> Result<File, Refusal> {
    let away = || Refusal::away("Selkies' gamepad driver is not installed");
    let path = device::interface(INTERFACE).ok_or_else(away)?;
    device::open(&path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => away(),
        io::ErrorKind::PermissionDenied => {
            "Selkies' gamepad driver is installed for another account (selkies pads install --user)"
                .to_string()
                .into()
        }
        _ => format!("Selkies' gamepad driver could not be opened: {error}").into(),
    })
}

/// Send the driver the message that plugs a gamepad in.
fn ask(device: &File, message: &[u8]) -> io::Result<()> {
    device::request(device, IOCTL_PLUG, message, &mut [], Until::Passed(ANSWER)).map(drop)
}

/// What the driver's `error` to that means.
fn refusal(error: &io::Error) -> Refusal {
    match error.raw_os_error().map(i32::cast_unsigned) {
        Some(code) if code == ERROR_REVISION_MISMATCH.0 => {
            "Selkies' gamepad driver is of another version (selkies pads install)"
                .to_string()
                .into()
        }
        Some(code) if code == ERROR_DEVICE_NOT_CONNECTED.0 => {
            Refusal::away("Selkies' gamepad driver is stopped")
        }
        _ => format!("Selkies' gamepad driver refused a gamepad: {error}").into(),
    }
}

/// One gamepad of the driver.
pub(super) struct Gamepad {
    kind: Kind,
    /// The handle it is plugged in through; the listener has it too.
    device: Arc<File>,
    /// Ends the thread that hears what games set.
    end: Arc<OwnedHandle>,
    listener: Option<JoinHandle<()>>,
}

impl Gamepad {
    /// A new gamepad of `kind` at the state `state`, whose outputs go to `outputs`; `lost` is told
    /// once the driver has it no more.
    pub(super) fn open(
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
        lost: Lost,
    ) -> Result<Self, Refusal> {
        let device = Arc::new(open()?);
        let named = match kind {
            Kind::Xbox => selkies_pads::Kind::Xbox,
            Kind::DualShock4 => selkies_pads::Kind::DualShock4,
        };
        ask(&device, &plug(SLOT, named)).map_err(|error| refusal(&error))?;
        // SAFETY: the event is this value's alone from here on.
        let end = unsafe {
            let event = CreateEventW(None, true, false, None).map_err(|error| error.to_string())?;
            Arc::new(OwnedHandle::from_raw_handle(event.0))
        };
        let (heard, until) = (device.clone(), end.clone());
        let listener = std::thread::Builder::new()
            .name("gamepad-output".to_string())
            .spawn(move || {
                if listen(&heard, &until, &outputs) {
                    log::warn!(target: "gamepad", "Selkies' gamepad driver ended a gamepad; it is plugged in again once that works");
                    drop(heard);
                    lost.tell();
                }
            })
            .map_err(|error| error.to_string())?;
        let gamepad = Self {
            kind,
            device,
            end,
            listener: Some(listener),
        };
        gamepad.update(state);
        Ok(gamepad)
    }

    /// Whether it has motion sensors.
    pub(super) fn has_motion(&self) -> bool {
        self.kind == Kind::DualShock4
    }

    /// Give the gamepad the state `now`. Where the driver has it no more, the listener hears so too.
    pub(super) fn update(&self, now: &State) {
        let mut buffer = [0; 1 + LONGEST_REPORT];
        let message = match self.kind {
            Kind::Xbox => state(SLOT, &xbox::input(&controls(now)), &mut buffer),
            Kind::DualShock4 => {
                let mut report = [0; dualshock4::INPUT_SIZE];
                report[0] = selkies_pads::Kind::DualShock4.device().input.0;
                report[1..].copy_from_slice(&now.shock.report(&now.pad));
                state(SLOT, &report, &mut buffer)
            }
        };
        let sent = device::request(
            &self.device,
            IOCTL_STATE,
            message,
            &mut [],
            Until::Passed(ANSWER),
        );
        if let Err(error) = sent {
            log::debug!(target: "gamepad", "Selkies' gamepad driver took no state: {error}");
        }
    }
}

impl Drop for Gamepad {
    /// End the listener, whose request holds the device; the gamepad goes with the last of it.
    fn drop(&mut self) {
        // SAFETY: the event is open until this value is gone.
        let _ = unsafe { SetEvent(HANDLE(self.end.as_raw_handle())) };
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

/// Relay what games set until `end`, false then, or until the driver has the gamepad no more.
fn listen(device: &File, end: &OwnedHandle, outputs: &Outputs) -> bool {
    let mut bytes = [0; OUTPUT_SIZE];
    loop {
        let read = device::request(device, IOCTL_OUTPUT, &[], &mut bytes, Until::Signaled(end));
        let output = match read {
            Ok(size) => Output::from_bytes(&bytes[..size]),
            Err(error) => return error.kind() != io::ErrorKind::TimedOut,
        };
        let Some(output) = output else {
            return true;
        };
        if let Some((large, small)) = output.motors {
            outputs.rumble(large, small);
        }
        if let Some(color) = output.light {
            outputs.light(Some(color));
        }
    }
}

/// The controls of the slot as the Xbox pad has them.
fn controls(now: &State) -> xbox::Controls {
    let pad = &now.pad;
    xbox::Controls {
        buttons: pad.buttons,
        triggers: [pad.left_trigger, pad.right_trigger],
        left: [pad.left_x, pad.left_y],
        right: [pad.right_x, pad.right_y],
    }
}
