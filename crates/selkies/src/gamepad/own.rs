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
//! machine sleeps or the driver is exchanged, the handle goes at once, since Windows does not start
//! a device again while one is open, and the gamepad is plugged in again as soon as that works. The
//! reports are made here, of the state the slot keeps; the driver holds each to the size and the
//! number of its gamepad's.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use selkies_pads::device::{self, Until};
use selkies_pads::{
    INTERFACE, IOCTL_OUTPUT, IOCTL_PLUG, IOCTL_STATE, LONGEST_REPORT, OUTPUT_SIZE, Output,
    dualshock4, plug, state, xbox,
};
use windows::Win32::Foundation::{ERROR_REVISION_MISMATCH, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use super::pad::{Kind, Outputs, State};
use super::vigem;

/// How long the driver may take over a request it answers at once.
const ANSWER: Duration = Duration::from_secs(2);
/// How long a gamepad the driver ended waits before it is plugged in again, and again after that.
const AGAIN_MS: u32 = 3000;
/// The one slot a gamepad uses of its handle's.
const SLOT: u8 = 0;

/// Whether the driver is installed and running.
pub(super) fn installed() -> bool {
    device::interface(INTERFACE).is_some()
}

/// A gamepad of the driver a slot uses: Selkies' own, or ViGEmBus where the operator names it.
pub(super) enum Controller {
    Own(Gamepad),
    Vigem(vigem::Controller),
}

impl Controller {
    /// Make a gamepad of our own driver, as [`vigem::Controller::open`] does one of that bus.
    pub(super) fn open_own(
        _index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, String> {
        Gamepad::open(kind, outputs, state).map(Self::Own)
    }

    /// Make one of ViGEmBus.
    pub(super) fn open_vigem(
        index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, String> {
        vigem::Controller::open(index, kind, outputs, state).map(Self::Vigem)
    }

    /// Whether it has motion sensors.
    pub(super) fn has_motion(&self) -> bool {
        match self {
            Self::Own(gamepad) => gamepad.shared.kind == Kind::DualShock4,
            Self::Vigem(controller) => controller.has_motion(),
        }
    }

    /// Give the gamepad the state `state`.
    pub(super) fn update(&self, state: &State) {
        match self {
            Self::Own(gamepad) => gamepad.shared.update(state),
            Self::Vigem(controller) => controller.update(state),
        }
    }
}

/// One gamepad of our own driver.
pub(super) struct Gamepad {
    shared: Arc<Shared>,
    /// Ends the thread that hears what games set and plugs the gamepad in again.
    end: Arc<OwnedHandle>,
    listener: Option<JoinHandle<()>>,
}

/// What the slot and the listener have of a gamepad.
struct Shared {
    kind: Kind,
    /// The handle it is plugged in through, none while the driver does not have it.
    held: Mutex<Option<Arc<File>>>,
    /// What the client holds; locked while it is sent, so that the last word is the last sent.
    last: Mutex<State>,
}

impl Shared {
    fn device(&self) -> Option<Arc<File>> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Open the device and plug the gamepad in, at the state the client holds.
    fn plug(&self) -> Result<(), String> {
        let path =
            device::interface(INTERFACE).ok_or("Selkies' gamepad driver is not installed")?;
        let device = device::open(&path).map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => {
                "Selkies' gamepad driver is installed for another account (selkies pads install --user)".to_string()
            }
            _ => format!("Selkies' gamepad driver could not be opened: {error}"),
        })?;
        let named = match self.kind {
            Kind::Xbox => selkies_pads::Kind::Xbox,
            Kind::DualShock4 => selkies_pads::Kind::DualShock4,
        };
        let message = plug(SLOT, named);
        device::request(
            &device,
            IOCTL_PLUG,
            &message,
            &mut [],
            Until::Passed(ANSWER),
        )
        .map_err(|error| match error.raw_os_error() {
            Some(code) if code.cast_unsigned() == ERROR_REVISION_MISMATCH.0 => {
                "Selkies' gamepad driver is of another version (selkies pads install)".to_string()
            }
            _ => format!("Selkies' gamepad driver refused a gamepad: {error}"),
        })?;
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(device));
        self.send(&self.last.lock().unwrap_or_else(PoisonError::into_inner));
        Ok(())
    }

    /// Close the handle, as soon as the requests that use it are through.
    fn let_go(&self) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Give the gamepad the state `now`, or keep it for when it is there again.
    fn update(&self, now: &State) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        *last = *now;
        self.send(&last);
    }

    /// Send the driver `now`. Where the driver has the gamepad no more, the listener hears so too.
    fn send(&self, now: &State) {
        let Some(device) = self.device() else {
            return;
        };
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
            &device,
            IOCTL_STATE,
            message,
            &mut [],
            Until::Passed(ANSWER),
        );
        if let Err(error) = sent {
            log::debug!(target: "gamepad", "Selkies' gamepad driver took no state: {error}");
        }
    }

    /// Relay what games set until `end`, and plug the gamepad in again whenever the driver ended it.
    fn serve(&self, end: &OwnedHandle, outputs: &Outputs) {
        while self.listen(end, outputs) {
            self.let_go();
            log::warn!(target: "gamepad", "Selkies' gamepad driver ended a gamepad; it is plugged in again once that works");
            loop {
                // SAFETY: the event is open until the gamepad is gone, which waits for this thread.
                if unsafe { WaitForSingleObject(HANDLE(end.as_raw_handle()), AGAIN_MS) }
                    == WAIT_OBJECT_0
                {
                    return;
                }
                match self.plug() {
                    Ok(()) => break,
                    Err(error) => log::debug!(target: "gamepad", "{error}"),
                }
            }
            log::info!(target: "gamepad", "A gamepad is back");
        }
    }

    /// Relay what games set until `end`, false then, or until the driver has the gamepad no more.
    fn listen(&self, end: &OwnedHandle, outputs: &Outputs) -> bool {
        let mut bytes = [0; OUTPUT_SIZE];
        let Some(device) = self.device() else {
            return true;
        };
        loop {
            let read =
                device::request(&device, IOCTL_OUTPUT, &[], &mut bytes, Until::Signaled(end));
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
}

impl Gamepad {
    /// A new gamepad of `kind` at the state `state`, whose outputs go to `outputs`.
    fn open(kind: Kind, outputs: Arc<Outputs>, state: &State) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            kind,
            held: Mutex::default(),
            last: Mutex::new(*state),
        });
        shared.plug()?;
        // SAFETY: the event is this value's alone from here on.
        let end = unsafe {
            let event = CreateEventW(None, true, false, None).map_err(|error| error.to_string())?;
            Arc::new(OwnedHandle::from_raw_handle(event.0))
        };
        let (served, until) = (shared.clone(), end.clone());
        let listener = std::thread::Builder::new()
            .name("gamepad-output".to_string())
            .spawn(move || served.serve(&until, &outputs))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            shared,
            end,
            listener: Some(listener),
        })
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
