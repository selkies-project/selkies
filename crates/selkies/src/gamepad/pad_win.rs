/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual gamepad slots on Windows, which has no way to make a controller without a driver: the
//! `gamepad_driver` setting says which one is used ([`Driver`]), and only that one is ever touched.
//! While a client has a gamepad for a slot, the slot presents an Xbox controller to the desktop,
//! which every game takes, and drives it from the browser Gamepad API changes the server receives;
//! [`places`] says when it is plugged in and out, and in which order. While a client with motion
//! drives the slot it is a DualShock 4 instead ([`super::dualshock`]), as an Xbox one has no sensors:
//! games read its gyroscope and accelerometer, its touchpad is pressed by the button some
//! browsers report past the standard ones, and the color a game gives its light bar goes to the
//! client as its rumble does. The one is unplugged for the other, so the games see a
//! controller leave and another come. Without a driver `start` reports that there can be none, and
//! the slots tell the pages that there are no gamepads ([`super::GamepadSlots::available`]).

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

use super::GAMEPAD_SLOTS;
use super::dualshock::DualShock;
use super::ff::{FfMixer, FfRecord, FfSource, Rumble};
use super::mapper;
use super::motion::MotionSample;
#[cfg(feature = "gamepad-driver")]
use super::own;
use super::places::{self, Desk, Kind, Lost, Refusal, Sign};
use super::vigem;
use super::xinput::Report;
use crate::display::sudovda_device::interfaces;

/// The client button that is a DualShock's touchpad pressed, past those of the standard mapping.
const TOUCHPAD_BUTTON: u32 = 17;

/// What a pad tells the client to play: each motor's level, 0 to 1, and how long in ms.
pub type RumbleSink = Arc<dyn Fn(f64, f64, u32) + Send + Sync>;
/// What a pad tells the client of its light bar: the color's red, green, and blue.
pub type LightSink = Arc<dyn Fn([u8; 3]) + Send + Sync>;

/// What a game plays on the pad and where it is sent, apart from the pad's state, so that
/// the driver's thread reads it without the lock a state update may hold.
#[derive(Default)]
pub(super) struct Outputs {
    rumble: Mutex<Option<RumbleSink>>,
    /// The levels a game set last. They have no end: a game sets them once and again to stop, so
    /// they are played as one effect, which [`Self::renew`] keeps up.
    played: Mutex<FfMixer>,
    /// `played` changed, and with it when it is due.
    wake: Notify,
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
        let level = |motor: u8| u16::from(motor) * 257;
        let play = FfRecord::play(0, level(large_motor), level(small_motor), 0, 0, 1);
        self.mix(|played| played.record(FfSource::Uinput, play, Instant::now()));
    }

    /// Apply `change` to what is played and relay what comes of it, one after the other: a renewal
    /// never comes behind the stop.
    fn mix(&self, change: impl FnOnce(&mut FfMixer) -> Option<Rumble>) {
        let Ok(mut played) = self.played.lock() else {
            return;
        };
        let out = change(&mut played);
        let sink = self.rumble.lock().ok().and_then(|held| held.clone());
        if let (Some(out), Some(sink)) = (out, sink) {
            sink(out.strong, out.weak, out.hold_ms);
        }
        drop(played);
        self.wake.notify_one();
    }

    /// Relay the levels again before the client's effect runs out, for as long as they stand.
    async fn renew(self: Arc<Self>) {
        loop {
            let due = self.played.lock().ok().and_then(|held| held.next_wake());
            let Some(due) = due else {
                self.wake.notified().await;
                continue;
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep_until(due.into()) => {
                    self.mix(|played| played.update(Instant::now()));
                }
            }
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

    /// Whether it is Selkies' own.
    fn is_own(self) -> bool {
        match self {
            #[cfg(feature = "gamepad-driver")]
            Self::Own => true,
            Self::None | Self::Vigem => false,
        }
    }
}

/// What the client holds: the controls of every pad, and what a DualShock 4 has beside them.
#[derive(Clone, Copy, Default)]
pub(super) struct State {
    pub(super) pad: Report,
    pub(super) shock: DualShock,
}

/// A controller of the driver in use.
enum Controller {
    #[cfg(feature = "gamepad-driver")]
    Own(own::Gamepad),
    Vigem(vigem::Controller),
}

impl Controller {
    /// Whether it has motion sensors.
    fn has_motion(&self) -> bool {
        match self {
            #[cfg(feature = "gamepad-driver")]
            Self::Own(gamepad) => gamepad.has_motion(),
            Self::Vigem(controller) => controller.has_motion(),
        }
    }

    /// Give it the state `state`.
    fn update(&self, state: &State) {
        match self {
            #[cfg(feature = "gamepad-driver")]
            Self::Own(gamepad) => gamepad.update(state),
            Self::Vigem(controller) => controller.update(state),
        }
    }
}

/// The device interface of the controllers XInput has, `GUID_DEVINTERFACE_XUSB`, and that of every
/// HID device, `GUID_DEVINTERFACE_HID`.
const XUSB: u128 = 0xec87f1e3_c13b_4100_b5f7_8b84d54260cb;
const HID: u128 = 0x4d1e55b2_f16f_11cf_88cb_001111000030;

/// The paths of the devices Windows shows to programs by `sign`.
fn shown(sign: Sign) -> Vec<String> {
    match sign {
        Sign::XInput => interfaces(XUSB),
        Sign::Hid(name) => {
            let named = |path: &String| path.to_ascii_lowercase().contains(name);
            interfaces(HID).into_iter().filter(named).collect()
        }
    }
}

/// The package of the filter that makes an Xbox pad of HID's one of XInput's.
const XINPUT_FILTER: &str = "INF\\xinputhid.inf";

/// Whether `file` is in Windows' own folder; true where Windows does not say.
fn windows_has(file: &str) -> bool {
    let mut folder = [0; 260];
    // SAFETY: the buffer is a slice, and its length goes with it.
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut folder)) } as usize;
    match folder.get(..length) {
        Some(folder) if length > 0 => {
            let file = PathBuf::from(OsString::from_wide(folder)).join(file);
            file.try_exists().unwrap_or(true)
        }
        _ => true,
    }
}

/// What a slot's client holds, and its controller while it has one.
#[derive(Default)]
struct Slot {
    inner: Mutex<Inner>,
    outputs: Arc<Outputs>,
    /// [`Outputs::renew`], once the slot can have a controller.
    renewal: Mutex<Option<JoinHandle<()>>>,
}

impl Slot {
    /// Have `task` in the place of the one that renews the rumble.
    fn renew(&self, task: Option<JoinHandle<()>>) {
        if let Ok(mut held) = self.renewal.lock()
            && let Some(before) = std::mem::replace(&mut *held, task)
        {
            before.abort();
        }
    }
}

#[derive(Default)]
struct Inner {
    controller: Option<Controller>,
    state: State,
    /// The Xbox controllers and the DualShocks Windows showed before it.
    before: Arc<[Vec<String>; 2]>,
}

impl Inner {
    /// Hand the state to the controller, if one is there.
    fn update(&self) {
        if let Some(controller) = self.controller.as_ref() {
            controller.update(&self.state);
        }
    }
}

/// Every slot, and the driver that makes their controllers.
struct Slots {
    driver: Driver,
    /// Whether Windows has [`XINPUT_FILTER`], which is asked once and for our own driver only.
    filter: bool,
    slots: [Slot; GAMEPAD_SLOTS],
}

impl Slots {
    /// Those of `driver`, with no controller yet.
    fn of(driver: Driver) -> Self {
        Self {
            driver,
            filter: driver.is_own() && windows_has(XINPUT_FILTER),
            slots: Default::default(),
        }
    }

    /// The controllers of `kind` Windows shows to programs.
    fn shown(&self, kind: Kind) -> Vec<String> {
        shown(Sign::of(kind, self.driver.is_own(), self.filter))
    }

    /// Make a controller for `slot` at the state `state`.
    fn open(
        &self,
        slot: usize,
        kind: Kind,
        state: &State,
        lost: Lost,
    ) -> Result<Controller, Refusal> {
        let outputs = &self.slots[slot].outputs;
        match self.driver {
            Driver::None => Err(Refusal::away("no gamepad driver is chosen")),
            #[cfg(feature = "gamepad-driver")]
            Driver::Own => {
                own::Gamepad::open(kind, outputs.clone(), state, lost).map(Controller::Own)
            }
            // It says nothing of a controller it ended.
            Driver::Vigem => {
                drop(lost);
                let open = |kind| vigem::Controller::open(slot, kind, outputs.clone(), state);
                let made = match open(kind) {
                    Err(refusal) if kind == Kind::DualShock4 && !refusal.away => {
                        log::warn!(target: "gamepad", "slot {slot}: no gamepad with motion: {}", refusal.why);
                        open(Kind::Xbox)
                    }
                    made => made,
                };
                made.map(Controller::Vigem)
            }
        }
    }
}

/// What the desk's thread does; no lock is held while the driver makes a controller or ends one.
impl places::Maker for Arc<Slots> {
    fn plug(&self, slot: usize, kind: Kind, lost: Lost) -> Result<(), Refusal> {
        let inner = &self.slots[slot].inner;
        let state = inner.lock().map_err(|e| e.to_string())?.state;
        let before = [Kind::Xbox, Kind::DualShock4].map(|kind| Slots::shown(self, kind));
        let controller = self.open(slot, kind, &state, lost)?;
        let mut inner = inner.lock().map_err(|e| e.to_string())?;
        inner.before = Arc::new(before);
        inner.controller = Some(controller);
        inner.update();
        Ok(())
    }

    fn unplug(&self, slot: usize) {
        let slot = &self.slots[slot];
        let taken = slot.inner.lock().ok().and_then(|mut i| i.controller.take());
        drop(taken);
        slot.outputs.rumble(0, 0);
        slot.outputs.light(None);
    }

    fn shown(&self, slot: usize) -> bool {
        // The one there is, which may be another than was asked for.
        let (motion, before) = match self.slots[slot].inner.lock() {
            Ok(inner) => {
                let motion = inner
                    .controller
                    .as_ref()
                    .is_some_and(Controller::has_motion);
                (motion, inner.before.clone())
            }
            Err(_) => return true,
        };
        let kind = if motion { Kind::DualShock4 } else { Kind::Xbox };
        let before = &before[usize::from(motion)];
        Slots::shown(self, kind)
            .iter()
            .any(|path| !before.contains(path))
    }

    fn tell(&self, slot: usize) {
        if let Ok(inner) = self.slots[slot].inner.lock() {
            inner.update();
        }
    }
}

/// One virtual controller.
pub struct Pad {
    index: usize,
    slots: Arc<Slots>,
    desk: Arc<Desk>,
}

impl Pad {
    /// The pads of every slot, of the driver the settings name; nothing is created until
    /// [`Self::start`].
    pub fn all() -> Vec<Arc<Pad>> {
        Self::of(Driver::named(crate::settings::settings().gamepad_driver()))
    }

    /// The pads of `driver`.
    fn of(driver: Driver) -> Vec<Arc<Pad>> {
        let slots = Arc::new(Slots::of(driver));
        let desk = Arc::new(Desk::default());
        let pads = (0..GAMEPAD_SLOTS).map(|index| {
            Arc::new(Pad {
                index,
                slots: slots.clone(),
                desk: desk.clone(),
            })
        });
        pads.collect()
    }

    fn slot(&self) -> &Slot {
        &self.slots.slots[self.index]
    }

    /// This slot's index.
    pub fn index(&self) -> usize {
        self.index
    }

    /// Whether a virtual controller is live.
    pub fn running(&self) -> bool {
        let inner = self.slot().inner.lock();
        inner.is_ok_and(|i| i.controller.is_some())
    }

    /// There is no kernel uinput device on Windows.
    pub fn uinput_enabled(&self) -> bool {
        false
    }

    /// The driver's controller is the slot's backend.
    pub fn has_uinput(&self) -> bool {
        self.running()
    }

    /// Whether the slot's controller has motion sensors.
    pub fn has_motion(&self) -> bool {
        self.slot().inner.lock().is_ok_and(|inner| {
            inner
                .controller
                .as_ref()
                .is_some_and(Controller::has_motion)
        })
    }

    /// Hand one motion sample to the slot's controller, if it has sensors.
    pub fn send_motion(&self, sample: &MotionSample) {
        if self.has_motion()
            && let Ok(mut inner) = self.slot().inner.lock()
        {
            inner.state.shock.set_motion(sample);
            inner.update();
        }
    }

    /// A client has a gamepad for the slot, with `motion` or without: the slot gets a controller
    /// of that kind unless it has one.
    pub fn enter(&self, motion: bool) {
        let kind = if motion { Kind::DualShock4 } else { Kind::Xbox };
        self.desk.enter(self.index, kind);
    }

    /// The slot's client left, and its controller goes unless one is back soon.
    pub fn leave(&self) {
        self.desk.leave(self.index);
    }

    /// How many client controls are held away from rest.
    pub fn held_count(&self) -> usize {
        self.slot().inner.lock().map_or(0, |i| {
            i.state.pad.held_count() + usize::from(i.state.shock.touchpad())
        })
    }

    /// Where a game's vibration on this pad is sent: the driver reports it as the levels
    /// change, and the sink relays each report to the driving client.
    pub fn set_on_rumble(&self, sink: Option<RumbleSink>) {
        if let Ok(mut held) = self.slot().outputs.rumble.lock() {
            *held = sink;
        }
    }

    /// Where the color a game gives the light bar is sent.
    pub fn set_on_light(&self, sink: Option<LightSink>) {
        if let Ok(mut light) = self.slot().outputs.light.lock() {
            light.sink = sink;
        }
    }

    /// Whether the slot can have a controller, which it is given once a client has a gamepad for it;
    /// false where no driver is chosen, or the one that is takes none.
    pub async fn start(&self) -> bool {
        let driver = self.slots.driver;
        // That our own is not installed is how a host is without it, and no warning.
        #[cfg(feature = "gamepad-driver")]
        if driver == Driver::Own && !own::installed() {
            return false;
        }
        let ready = match driver {
            Driver::None => return false,
            #[cfg(feature = "gamepad-driver")]
            Driver::Own => own::ready,
            Driver::Vigem => vigem::ready,
        };
        let ready = match tokio::task::spawn_blocking(ready).await {
            Ok(Ok(())) => self
                .desk
                .start(self.slots.clone())
                .map_err(|e| e.to_string()),
            Ok(Err(refusal)) => Err(refusal.why),
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = &ready {
            log::warn!(target: "gamepad", "slot {}: virtual gamepad unavailable: {error}", self.index);
            return false;
        }
        let slot = self.slot();
        slot.renew(Some(tokio::spawn(slot.outputs.clone().renew())));
        true
    }

    /// Apply one browser Gamepad control change to the virtual controller.
    pub fn send_event(&self, client_index: u32, client_value: f64, is_button: bool) {
        let touchpad = is_button && client_index == TOUCHPAD_BUTTON;
        let event = mapper::map_event(client_index, client_value, is_button);
        let Ok(mut inner) = self.slot().inner.lock() else {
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
        if let Ok(mut inner) = self.slot().inner.lock() {
            inner.state.pad = Report::default();
            inner.state.shock.release();
            inner.update();
        }
    }

    /// No kernel device to bring up; the controller is created by `start`.
    pub fn ensure_uinput(&self) {}

    /// Tell a client that has just taken the slot what is played on it, and the light bar's color.
    pub fn ff_replay(&self) {
        let outputs = &self.slot().outputs;
        outputs.mix(|played| played.replay(Instant::now()));
        outputs.replay_light();
    }

    /// Remove the virtual controller, and those of every slot: only the end of the server does it.
    pub async fn close(&self) {
        self.slot().renew(None);
        let desk = self.desk.clone();
        let _ = tokio::task::spawn_blocking(move || desk.end()).await;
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

    /// A game sets the motors once and again to stop them: what stands is played on past the time one
    /// effect has, and the stop is the last word.
    #[tokio::test]
    async fn levels_set_once_are_played_until_they_are_set_again() {
        let outputs = Arc::new(Outputs::default());
        let (told, mut heard) = tokio::sync::mpsc::unbounded_channel();
        *outputs.rumble.lock().unwrap() = Some(Arc::new(move |strong, weak, ms| {
            let _ = told.send((strong, weak, ms));
        }));
        let renewal = tokio::spawn(outputs.clone().renew());
        outputs.rumble(255, 0);
        let mut until = tokio::time::Instant::now();
        for _ in 0..3 {
            let next =
                tokio::time::timeout_at(until + std::time::Duration::from_secs(5), heard.recv());
            let (strong, weak, ms) = next.await.expect("it is renewed").unwrap();
            assert_eq!((strong, weak), (1.0, 0.0));
            let now = tokio::time::Instant::now();
            assert!(
                until.elapsed() < std::time::Duration::from_millis(ms.into()),
                "a gap"
            );
            until = now;
        }
        outputs.rumble(0, 0);
        assert_eq!(heard.recv().await, Some((0.0, 0.0, 0)));
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(heard.try_recv().is_err(), "nothing after the stop");
        renewal.abort();
    }

    /// Wait until the desk's thread has come so far.
    async fn until(there: impl Fn() -> bool) {
        for _ in 0..400 {
            if there() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("the driver makes the controller within ten seconds");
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
        let pad = Pad::of(driver).remove(0);
        assert!(pad.start().await, "the driver must be installed");
        assert!(!pad.running(), "no client, no controller");
        pad.enter(false);
        until(|| pad.running()).await;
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
        assert_eq!(ms, crate::gamepad::ff::FF_LEASE_MS);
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
        let pad = Pad::of(driver).remove(0);
        assert!(pad.start().await, "the driver must be installed");
        pad.enter(false);
        until(|| pad.running()).await;
        assert!(!pad.has_motion());
        pad.enter(true);
        until(|| pad.has_motion()).await;
        pad.send_event(TOUCHPAD_BUTTON, 1.0, true);
        pad.send_motion(&MotionSample::default());
        assert_eq!(pad.held_count(), 1, "the touchpad is pressed");
        pad.enter(false);
        until(|| pad.running() && !pad.has_motion()).await;
        pad.close().await;
    }

    #[tokio::test]
    async fn without_a_driver_chosen_nothing_is_opened_or_asked_for_again() {
        assert_eq!(Driver::named("none"), Driver::None);
        assert_eq!(Driver::named("vigembus"), Driver::Vigem);
        let pad = Pad::of(Driver::None).remove(0);
        assert!(!pad.start().await && !pad.running());
        pad.enter(true);
        assert!(!pad.running() && !pad.has_motion());
        pad.send_event(0, 1.0, true);
        pad.close().await;
    }

    #[test]
    fn a_controller_nobody_plugged_in_is_not_shown() {
        assert_eq!(interfaces(1), [""; 0], "an interface no device has");
        let slots = Arc::new(Slots::of(Driver::None));
        let before = [Kind::Xbox, Kind::DualShock4].map(|kind| Slots::shown(&slots, kind));
        slots.slots[0].inner.lock().unwrap().before = Arc::new(before);
        assert!(!places::Maker::shown(&slots, 0));
    }

    #[test]
    fn a_file_is_looked_for_in_windows_own_folder() {
        assert!(windows_has("System32\\kernel32.dll"));
        assert!(!windows_has("INF\\no-such-package.inf"));
    }

    /// Where our own driver is not installed, the host is without gamepads, and nothing is at fault.
    #[cfg(feature = "gamepad-driver")]
    #[tokio::test]
    async fn without_our_own_driver_installed_there_is_no_gamepad() {
        assert_eq!(Driver::named("selkies"), Driver::Own);
        if own::installed() {
            return;
        }
        let pad = Pad::of(Driver::Own).remove(0);
        assert!(!pad.start().await && !pad.running());
        assert!(own::ready().is_err_and(|refusal| refusal.away));
        pad.close().await;
    }

    /// Two pages with a gamepad for one slot: the later one leaves, and the other's next press takes
    /// the slot again.
    #[tokio::test]
    async fn a_page_that_plays_on_after_another_left_has_the_slot() {
        crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
        let slots = super::super::GamepadSlots::new(std::path::Path::new("unused"), false);
        slots.handle_message(7, "js,c,0,UFJPQkU=,4,17");
        slots.handle_message(8, "js,c,0,UFJPQkU=,4,17");
        slots.release_for_conn(8);
        slots.handle_message(7, "js,b,0,0,0");
        assert!(slots.associations().is_empty(), "nothing is held");
        slots.handle_message(7, "js,b,0,0,1");
        assert_eq!(slots.associations()[&0].conn, 7);
        assert_eq!(slots.pad(0).unwrap().held_count(), 1, "the press counts");
        slots.release_for_conn(7);
        assert!(slots.associations().is_empty());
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
