/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual gamepad slots on Windows, which has no way to make a controller without a driver: the
//! `gamepad_driver` setting says which one is used ([`Driver`]), and only that one is ever touched.
//! Each slot presents an Xbox controller to the desktop, which every game takes, and drives it from
//! the browser Gamepad API changes the server receives. While a client with motion drives the
//! slot it is a DualShock 4 instead ([`super::dualshock`]), as an Xbox one has no sensors:
//! games read its gyroscope and accelerometer, its touchpad is pressed by the button some
//! browsers report past the standard ones, and the color a game gives its light bar goes to the
//! client as its rumble does. The one is unplugged for the other, so the games see a
//! controller leave and another come. Without a driver `start` reports that no device came up, and
//! the slots tell the pages that there are no gamepads ([`super::GamepadSlots::available`]).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::dualshock::DualShock;
use super::mapper;
use super::motion::MotionSample;
#[cfg(feature = "gamepad-driver")]
use super::own::{self, Controller};
#[cfg(not(feature = "gamepad-driver"))]
use super::vigem::Controller;
use super::xinput::Report;

/// The client button that is a DualShock's touchpad pressed, past those of the standard mapping.
const TOUCHPAD_BUTTON: u32 = 17;

/// What a pad tells the client to play: each motor's level, 0 to 1, and how long in ms.
pub type RumbleSink = Arc<dyn Fn(f64, f64, u32) + Send + Sync>;
/// What a pad tells the client of its light bar: the color's red, green, and blue.
pub type LightSink = Arc<dyn Fn([u8; 3]) + Send + Sync>;

/// How long one vibration report plays for. A game sets motor levels with no
/// duration, so each report is relayed as a one-second effect: the next report renews it,
/// a zero report cuts it short, and the client clamps it to its own maximum either way.
const RUMBLE_DURATION_MS: u32 = 1000;

/// What a game plays on the pad and where it is sent, apart from the pad's state, so that
/// the driver's thread reads it without the lock a state update may hold.
#[derive(Default)]
pub(super) struct Outputs {
    rumble: Mutex<Option<RumbleSink>>,
    light: Mutex<Light>,
}

/// The light bar: where its color goes, and the last one a game gave it.
#[derive(Default)]
struct Light {
    sink: Option<LightSink>,
    color: Option<[u8; 3]>,
}

impl Outputs {
    /// Relay both motors' levels.
    pub(super) fn rumble(&self, large_motor: u8, small_motor: u8) {
        let sink = self.rumble.lock().ok().and_then(|held| held.clone());
        if let Some(sink) = sink {
            sink(
                f64::from(large_motor) / 255.0,
                f64::from(small_motor) / 255.0,
                RUMBLE_DURATION_MS,
            );
        }
    }

    /// Relay the light bar's color where it is another than before.
    pub(super) fn light(&self, color: Option<[u8; 3]>) {
        let Ok(mut light) = self.light.lock() else {
            return;
        };
        if light.color == color {
            return;
        }
        light.color = color;
        let sink = light.sink.clone();
        drop(light);
        if let Some(sink) = sink {
            sink(color.unwrap_or_default());
        }
    }

    /// Relay the light bar's color again, if it has one.
    fn replay_light(&self) {
        let told = self.light.lock().ok();
        let told = told.and_then(|light| light.sink.clone().zip(light.color));
        if let Some((sink, color)) = told {
            sink(color);
        }
    }
}

/// The controllers a slot can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Xbox,
    DualShock4,
}

/// What makes the controllers, as `gamepad_driver` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    /// Nothing: the host has no gamepads.
    None,
    /// Selkies' own, a user-mode driver, where an administrator installed it.
    #[cfg(feature = "gamepad-driver")]
    Own,
    /// ViGEmBus, a kernel driver nobody maintains, so only by the operator's choice.
    Vigem,
}

impl Driver {
    /// The driver the setting's value `name` stands for.
    fn named(name: &str) -> Self {
        match name {
            #[cfg(feature = "gamepad-driver")]
            "selkies" => Self::Own,
            "vigembus" => Self::Vigem,
            _ => Self::None,
        }
    }
}

/// What the client holds: the controls of every pad, and what a DualShock 4 has beside them.
#[derive(Clone, Copy, Default)]
pub(super) struct State {
    pub(super) pad: Report,
    pub(super) shock: DualShock,
}

/// One virtual controller.
pub struct Pad {
    index: usize,
    driver: Driver,
    inner: Mutex<Inner>,
    outputs: Arc<Outputs>,
    /// Whether the client driving the slot last asked for motion sensors.
    motion_wanted: AtomicBool,
    /// Serializes what plugs a controller in or out.
    change: tokio::sync::Mutex<()>,
}

struct Inner {
    controller: Option<Controller>,
    state: State,
}

impl Inner {
    /// Hand the state to the controller, if one is there.
    fn update(&self) {
        if let Some(controller) = self.controller.as_ref() {
            controller.update(&self.state);
        }
    }
}

impl Pad {
    /// A pad for slot `index` of the driver the settings name; nothing is created until
    /// [`Self::start`].
    pub fn new(index: usize, _socket_dir: &Path, _uinput_enabled: bool) -> Arc<Pad> {
        Self::of(
            Driver::named(crate::settings::settings().gamepad_driver()),
            index,
        )
    }

    /// A pad of `driver` for slot `index`.
    fn of(driver: Driver, index: usize) -> Arc<Pad> {
        Arc::new(Pad {
            index,
            driver,
            inner: Mutex::new(Inner {
                controller: None,
                state: State::default(),
            }),
            outputs: Arc::default(),
            motion_wanted: AtomicBool::new(false),
            change: tokio::sync::Mutex::new(()),
        })
    }

    /// This slot's index.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Whether a virtual controller is live.
    pub fn running(&self) -> bool {
        self.inner.lock().is_ok_and(|i| i.controller.is_some())
    }

    /// There is no kernel uinput device on Windows.
    pub fn uinput_enabled(&self) -> bool {
        false
    }

    /// The driver's controller is the slot's backend.
    pub fn has_uinput(&self) -> bool {
        self.running()
    }

    /// Ask for a controller with motion sensors, or for one without, as the client now driving
    /// the slot reports; [`Pad::apply_motion`] makes it so.
    pub fn want_motion(&self, on: bool) {
        self.motion_wanted.store(on, Ordering::SeqCst);
    }

    /// Whether the slot's controller has motion sensors.
    pub fn has_motion(&self) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            inner
                .controller
                .as_ref()
                .is_some_and(Controller::has_motion)
        })
    }

    /// Put the controller last asked for in the place of the one that is there; false where
    /// the slot has none or the driver refuses it, which leaves an Xbox one. Changes asked
    /// for in quick succession settle on the last whatever order these run in.
    pub async fn apply_motion(&self) -> bool {
        let _change = self.change.lock().await;
        let on = self.motion_wanted.load(Ordering::SeqCst);
        if on == self.has_motion() {
            return true;
        }
        if !self.unplug().await {
            return false;
        }
        self.outputs.light(None);
        if on {
            match self.plug(Kind::DualShock4).await {
                Ok(()) => {
                    log::info!(target: "gamepad", "slot {}: a DualShock 4, for its motion", self.index);
                    return true;
                }
                Err(error) => {
                    log::warn!(target: "gamepad", "slot {}: no gamepad with motion: {error}", self.index);
                }
            }
        }
        let plain = self.plug(Kind::Xbox).await;
        if let Err(error) = &plain {
            log::warn!(target: "gamepad", "slot {}: virtual gamepad unavailable: {error}", self.index);
        }
        plain.is_ok() && !on
    }

    /// Hand one motion sample to the slot's controller, if it has sensors.
    pub fn send_motion(&self, sample: &MotionSample) {
        if self.has_motion()
            && let Ok(mut inner) = self.inner.lock()
        {
            inner.state.shock.set_motion(sample);
            inner.update();
        }
    }

    /// Make the controller, at the state the client holds by then.
    async fn plug(&self, kind: Kind) -> Result<(), String> {
        if self.driver == Driver::None {
            return Err("no gamepad driver is chosen".to_string());
        }
        let (index, outputs) = (self.index, self.outputs.clone());
        let state = self.inner.lock().map_err(|e| e.to_string())?.state;
        #[cfg(feature = "gamepad-driver")]
        let open = if self.driver == Driver::Own {
            Controller::open_own
        } else {
            Controller::open_vigem
        };
        #[cfg(not(feature = "gamepad-driver"))]
        let open = Controller::open;
        let controller = tokio::task::spawn_blocking(move || open(index, kind, outputs, &state))
            .await
            .map_err(|e| e.to_string())??;
        let mut inner = self.inner.lock().map_err(|e| e.to_string())?;
        inner.controller = Some(controller);
        inner.update();
        Ok(())
    }

    /// Take the controller away; false where there was none.
    async fn unplug(&self) -> bool {
        let taken = self.inner.lock().ok().and_then(|mut i| i.controller.take());
        let Some(controller) = taken else {
            return false;
        };
        let _ = tokio::task::spawn_blocking(move || drop(controller)).await;
        true
    }

    /// How many client controls are held away from rest.
    pub fn held_count(&self) -> usize {
        self.inner.lock().map_or(0, |i| {
            i.state.pad.held_count() + usize::from(i.state.shock.touchpad())
        })
    }

    /// Where a game's vibration on this pad is sent: the driver reports it as the levels
    /// change, and the sink relays each report to the driving client.
    pub fn set_on_rumble(&self, sink: Option<RumbleSink>) {
        if let Ok(mut held) = self.outputs.rumble.lock() {
            *held = sink;
        }
    }

    /// Where the color a game gives the light bar is sent.
    pub fn set_on_light(&self, sink: Option<LightSink>) {
        if let Ok(mut light) = self.outputs.light.lock() {
            light.sink = sink;
        }
    }

    /// Create the virtual controller; false where no driver is chosen, or the one that is makes none.
    pub async fn start(&self) -> bool {
        if self.driver == Driver::None {
            return false;
        }
        // That our own is not installed is how a host is without it, and no warning.
        #[cfg(feature = "gamepad-driver")]
        if self.driver == Driver::Own && !own::installed() {
            return false;
        }
        let _change = self.change.lock().await;
        if self.running() {
            return true;
        }
        let plugged = self.plug(Kind::Xbox).await;
        if let Err(error) = &plugged {
            log::warn!(target: "gamepad", "slot {}: virtual gamepad unavailable: {error}", self.index);
        }
        plugged.is_ok()
    }

    /// Apply one browser Gamepad control change to the virtual controller.
    pub fn send_event(&self, client_index: u32, client_value: f64, is_button: bool) {
        let touchpad = is_button && client_index == TOUCHPAD_BUTTON;
        let event = mapper::map_event(client_index, client_value, is_button);
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if touchpad {
            inner.state.shock.set_touchpad(client_value > 0.0);
        } else if !event.is_some_and(|event| inner.state.pad.apply(&event)) {
            return;
        }
        inner.update();
    }

    /// Release everything the client is holding.
    pub fn reset_state(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.state.pad = Report::default();
            inner.state.shock.release();
            inner.update();
        }
    }

    /// No kernel device to bring up; the controller is created by `start`.
    pub fn ensure_uinput(&self) {}

    /// Tell the client the light bar's color. Each vibration report is relayed as it
    /// arrives; there is no effect to replay.
    pub fn ff_replay(&self) {
        self.outputs.replay_light();
    }

    /// Remove the virtual controller.
    pub async fn close(&self) {
        let _change = self.change.lock().await;
        if !self.unplug().await {
            log::debug!(target: "gamepad", "slot {}: no virtual controller to close", self.index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vibration XInput sets on a controller, both motors at once.
    #[repr(C)]
    struct XInputVibration {
        left_motor: u16,
        right_motor: u16,
    }

    type SetState = unsafe extern "system" fn(u32, *const XInputVibration) -> u32;

    /// `XInputSetState`, looked up by the tests that call it: a library an edition of Windows may
    /// lack is not one the others here need.
    fn xinput_set_state() -> SetState {
        use windows::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        use windows::core::{s, w};
        // SAFETY: a library of the system's, which stays loaded, and the function's own signature.
        unsafe {
            let library =
                LoadLibraryExW(w!("xinput1_4.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap();
            let found = GetProcAddress(library, s!("XInputSetState")).unwrap();
            std::mem::transmute::<unsafe extern "system" fn() -> isize, SetState>(found)
        }
    }

    #[tokio::test]
    #[ignore = "requires the ViGEmBus driver installed"]
    async fn a_vigem_controller_opens_takes_state_and_relays_rumble() {
        opens_takes_state_and_relays_rumble(Driver::Vigem).await;
    }

    #[cfg(feature = "gamepad-driver")]
    #[tokio::test]
    #[ignore = "requires Selkies' gamepad driver installed, on a Windows with xinputhid"]
    async fn a_controller_of_our_own_opens_takes_state_and_relays_rumble() {
        opens_takes_state_and_relays_rumble(Driver::Own).await;
    }

    /// Setting vibration on each XInput index in turn also rumbles a physical pad briefly where
    /// one sits at index 0, which the host's owner has to accept for the run.
    async fn opens_takes_state_and_relays_rumble(driver: Driver) {
        let pad = Pad::of(driver, 0);
        assert!(pad.start().await, "the driver must be installed");
        pad.send_event(0, 1.0, true);
        assert_eq!(pad.held_count(), 1, "button A is held");
        pad.reset_state();
        assert_eq!(pad.held_count(), 0, "the reset releases it");
        let seen: Arc<Mutex<Vec<(f64, f64, u32)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        pad.set_on_rumble(Some(Arc::new(move |strong, weak, ms| {
            recorded.lock().unwrap().push((strong, weak, ms));
        })));
        let loud = XInputVibration {
            left_motor: 60000,
            right_motor: 30000,
        };
        let still = XInputVibration {
            left_motor: 0,
            right_motor: 0,
        };
        let set_state = xinput_set_state();
        let mut fired = false;
        for index in 0..4 {
            // SAFETY: both vibration values outlive each call.
            unsafe {
                for _ in 0..20 {
                    // Again each time: Windows has the pad only some time after it was plugged in.
                    set_state(index, &loud);
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    if seen.lock().unwrap().iter().any(|(s, _, _)| *s > 0.8) {
                        fired = true;
                        break;
                    }
                }
                set_state(index, &still);
            }
            if fired {
                break;
            }
        }
        assert!(
            fired,
            "vibration set on the virtual pad reaches the rumble sink"
        );
        // The bus reports the still pad on its way up, so the loud report is the one
        // among those relayed whose motors are actually driven.
        let (strong, weak, ms) = {
            let relayed = seen.lock().unwrap();
            relayed
                .iter()
                .copied()
                .find(|(s, _, _)| *s > 0.8)
                .expect("the loud report is relayed")
        };
        assert!(weak > 0.3, "both motors relayed: {strong}, {weak}");
        assert_eq!(ms, RUMBLE_DURATION_MS);
        pad.close().await;
        assert!(!pad.running(), "the controller was removed");
    }

    #[tokio::test]
    #[ignore = "requires the ViGEmBus driver installed, 1.17 or later"]
    async fn a_client_with_motion_gets_a_dualshock_of_vigems() {
        a_dualshock_and_the_next_an_xbox_pad(Driver::Vigem).await;
    }

    #[cfg(feature = "gamepad-driver")]
    #[tokio::test]
    #[ignore = "requires Selkies' gamepad driver installed"]
    async fn a_client_with_motion_gets_a_dualshock_of_our_own() {
        a_dualshock_and_the_next_an_xbox_pad(Driver::Own).await;
    }

    async fn a_dualshock_and_the_next_an_xbox_pad(driver: Driver) {
        let pad = Pad::of(driver, 0);
        assert!(pad.start().await, "the driver must be installed");
        assert!(!pad.has_motion());
        pad.want_motion(true);
        assert!(pad.apply_motion().await && pad.has_motion());
        pad.send_event(TOUCHPAD_BUTTON, 1.0, true);
        pad.send_motion(&MotionSample::default());
        assert_eq!(pad.held_count(), 1, "the touchpad is pressed");
        pad.want_motion(false);
        assert!(pad.apply_motion().await && !pad.has_motion() && pad.running());
        pad.close().await;
    }

    #[tokio::test]
    async fn without_a_driver_chosen_nothing_is_opened_or_asked_for_again() {
        assert_eq!(Driver::named("none"), Driver::None);
        assert_eq!(Driver::named("vigembus"), Driver::Vigem);
        let pad = Pad::of(Driver::None, 0);
        assert!(!pad.start().await && !pad.running());
        pad.want_motion(true);
        assert!(!pad.apply_motion().await && !pad.has_motion());
        pad.send_event(0, 1.0, true);
        pad.close().await;
    }

    /// Where our own driver is not installed, the host is without gamepads, and nothing is at fault.
    #[cfg(feature = "gamepad-driver")]
    #[tokio::test]
    async fn without_our_own_driver_installed_there_is_no_gamepad() {
        assert_eq!(Driver::named("selkies"), Driver::Own);
        if own::installed() {
            return;
        }
        let pad = Pad::of(Driver::Own, 0);
        assert!(!pad.start().await && !pad.running());
        pad.want_motion(true);
        assert!(!pad.apply_motion().await);
        pad.close().await;
    }

    #[test]
    fn a_light_is_told_once_and_again_to_the_next_client() {
        let outputs = Outputs::default();
        let seen: Arc<Mutex<Vec<[u8; 3]>>> = Arc::default();
        let kept = seen.clone();
        outputs.replay_light();
        outputs.light.lock().unwrap().sink =
            Some(Arc::new(move |color| kept.lock().unwrap().push(color)));
        outputs.replay_light();
        outputs.light(Some([1, 2, 3]));
        outputs.light(Some([1, 2, 3]));
        outputs.replay_light();
        outputs.light(None);
        outputs.replay_light();
        assert_eq!(*seen.lock().unwrap(), [[1, 2, 3], [1, 2, 3], [0; 3]]);
    }
}
