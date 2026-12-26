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
//! a device again while one is open, and the gamepads are plugged in again as soon as that works, in
//! the order of their slots ([`Ended`]). The reports are made here, of the state the slot keeps; the
//! driver holds each to the size and the number of its gamepad's.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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

/// The session's gamepads the driver ended.
static ENDED: Ended<Arc<Shared>> = Ended(Mutex::new(BTreeMap::new()));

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
        index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, String> {
        Gamepad::open(index, kind, outputs, state).map(Self::Own)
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

/// Gamepads the driver ended, by their slots, until they are plugged in again.
struct Ended<T>(Mutex<BTreeMap<usize, T>>);

impl<T> Ended<T> {
    /// Wait until `gamepad`, which is the one of slot `index`, is plugged in again; false where
    /// `end` is signaled first.
    ///
    /// The thread of each waits here, and the first that has waited `wait_ms` plugs all of them in
    /// where the driver is `there`, in the order of their slots: Windows numbers controllers as they
    /// come, and a game takes the first. One that is refused holds up none after it and is tried
    /// again the next time.
    fn wait_for(
        &self,
        index: usize,
        gamepad: T,
        end: &OwnedHandle,
        wait_ms: u32,
        there: impl Fn() -> bool,
        plug: impl Fn(&T) -> Result<(), String>,
    ) -> bool {
        self.lock().insert(index, gamepad);
        loop {
            // SAFETY: the event is open until the gamepad is gone, which waits for this thread.
            let waited = unsafe { WaitForSingleObject(HANDLE(end.as_raw_handle()), wait_ms) };
            let mut ended = self.lock();
            if waited == WAIT_OBJECT_0 {
                ended.remove(&index);
                return false;
            }
            // Asked once for all, or the second could find a driver that was not there for the first.
            if ended.contains_key(&index) && there() {
                ended.retain(|_, gamepad| {
                    plug(gamepad)
                        .inspect_err(|error| log::debug!(target: "gamepad", "{error}"))
                        .is_err()
                });
            }
            if !ended.contains_key(&index) {
                return true;
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<usize, T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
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
    /// The slot it is for, which has one gamepad at a time.
    index: usize,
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
    fn serve(self: &Arc<Self>, end: &OwnedHandle, outputs: &Outputs) {
        while self.listen(end, outputs) {
            self.let_go();
            log::warn!(target: "gamepad", "Selkies' gamepad driver ended a gamepad; it is plugged in again once that works");
            if !ENDED.wait_for(
                self.index,
                self.clone(),
                end,
                AGAIN_MS,
                installed,
                |ended| ended.plug(),
            ) {
                return;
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
    /// A new gamepad of `kind` for slot `index` at the state `state`, whose outputs go to `outputs`.
    fn open(
        index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            index,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The driver ends all four at once, and their threads hear of it in any order. That of slot 2
    /// is refused every time.
    #[test]
    fn gamepads_come_back_in_the_order_of_their_slots_past_one_that_does_not() {
        let ended = Ended(Mutex::new(BTreeMap::new()));
        let plugged = Mutex::new(Vec::new());
        // SAFETY: the event is this value's alone from here on.
        let end = unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).unwrap().0)
        };
        let wait = |index: usize| {
            ended.wait_for(
                index,
                index,
                &end,
                200,
                || true,
                |index| {
                    if *index == 2 {
                        return Err("refused".to_string());
                    }
                    plugged.lock().unwrap().push(*index);
                    Ok(())
                },
            )
        };
        std::thread::scope(|scope| {
            let threads = [3, 2, 1, 0].map(|index| {
                let thread = scope.spawn(move || wait(index));
                std::thread::sleep(Duration::from_millis(20));
                thread
            });
            let [third, refused, first, zeroth] = threads;
            assert!([third, first, zeroth].map(|thread| thread.join().unwrap()) == [true; 3]);
            // SAFETY: the event is open.
            unsafe { SetEvent(HANDLE(end.as_raw_handle())) }.unwrap();
            assert!(!refused.join().unwrap());
        });
        assert_eq!(*plugged.lock().unwrap(), [0, 1, 3]);
        assert!(ended.lock().is_empty());
    }
}
