/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual gamepad slots on Windows through the ViGEmClient library, statically linked
//! from the vendored source in `vendor/vigemclient` (built by `build.rs`). Each slot
//! presents an Xbox 360 controller to the desktop, which every game takes, and drives it from
//! the browser Gamepad API changes the server receives. While a client with motion drives the
//! slot it is a DualShock 4 instead ([`super::dualshock`]), as an Xbox 360 one has no sensors:
//! games read its gyroscope and accelerometer, its touchpad is pressed by the button some
//! browsers report past the standard ones, and the color a game gives its light bar goes to the
//! client as its rumble does. The one is unplugged for the other, so the games see a
//! controller leave and another come. The ViGEmBus driver itself is an external prerequisite,
//! documented in `docs/windows-drivers.md`; without it `start` reports that no device came
//! up, the same answer a Linux host without a virtual device gives.
//!
//! The client library's handles are raw pointers owned by one slot and used only under its
//! mutex, so the slot can be shared with the async server without handing the pointers across
//! threads at once.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::dualshock::{DualShock, REPORT_SIZE};
use super::mapper;
use super::motion::MotionSample;
use super::xinput::Report;

/// The client button that is a DualShock's touchpad pressed, past those of the standard mapping.
const TOUCHPAD_BUTTON: u32 = 17;
/// ViGEm reports success with this value, not zero.
const VIGEM_SUCCESS: u32 = 0x2000_0000;
/// Its word that the driver takes no motion, which it does from version 1.17 on.
const VIGEM_NOT_SUPPORTED: u32 = 0xe000_0016;

/// What a pad tells the client to play: each motor's level, 0 to 1, and how long in ms.
pub type RumbleSink = Arc<dyn Fn(f64, f64, u32) + Send + Sync>;
/// What a pad tells the client of its light bar: the color's red, green, and blue.
pub type LightSink = Arc<dyn Fn([u8; 3]) + Send + Sync>;

/// How long one ViGEm vibration report plays for. ViGEm reports motor levels with no
/// duration, so each report is relayed as a one-second effect: the next report renews it,
/// a zero report cuts it short, and the client clamps it to its own maximum either way.
const RUMBLE_DURATION_MS: u32 = 1000;

/// ViGEm's `DS4_REPORT_EX`.
#[repr(C)]
struct DualShockReport([u8; REPORT_SIZE]);

/// ViGEm's `DS4_LIGHTBAR_COLOR`.
#[repr(C)]
struct LightBar {
    red: u8,
    green: u8,
    blue: u8,
}

unsafe extern "C" {
    fn vigem_alloc() -> *mut c_void;
    fn vigem_free(client: *mut c_void);
    fn vigem_connect(client: *mut c_void) -> u32;
    fn vigem_disconnect(client: *mut c_void);
    fn vigem_target_x360_alloc() -> *mut c_void;
    fn vigem_target_free(target: *mut c_void);
    fn vigem_target_add(client: *mut c_void, target: *mut c_void) -> u32;
    fn vigem_target_remove(client: *mut c_void, target: *mut c_void) -> u32;
    fn vigem_target_x360_update(client: *mut c_void, target: *mut c_void, pad: Report) -> u32;
    fn vigem_target_x360_register_notification(
        client: *mut c_void,
        target: *mut c_void,
        notification: unsafe extern "C" fn(*mut c_void, *mut c_void, u8, u8, u8, *mut c_void),
        user_data: *mut c_void,
    ) -> u32;
    fn vigem_target_x360_unregister_notification(target: *mut c_void);
    fn vigem_target_ds4_alloc() -> *mut c_void;
    fn vigem_target_ds4_update_ex(
        client: *mut c_void,
        target: *mut c_void,
        report: DualShockReport,
    ) -> u32;
    fn vigem_target_ds4_register_notification(
        client: *mut c_void,
        target: *mut c_void,
        notification: unsafe extern "C" fn(*mut c_void, *mut c_void, u8, u8, LightBar, *mut c_void),
        user_data: *mut c_void,
    ) -> u32;
    fn vigem_target_ds4_unregister_notification(target: *mut c_void);
}

/// What a game plays on the pad and where it is sent, apart from the pad's state, so that
/// ViGEm's notification thread reads it without the lock a state update may hold.
#[derive(Default)]
struct Outputs {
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
    fn rumble(&self, large_motor: u8, small_motor: u8) {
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
    fn light(&self, color: Option<[u8; 3]>) {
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

/// ViGEm's word that a game's vibration level changed: both motors and the LED index,
/// with the outputs the target registered as user data.
unsafe extern "C" fn on_vibration(
    _client: *mut c_void,
    _target: *mut c_void,
    large_motor: u8,
    small_motor: u8,
    _led: u8,
    user_data: *mut c_void,
) {
    // SAFETY: the registering `Client` keeps the outputs alive until it unregisters this
    // callback in its drop, and passes their pointer as the user data.
    let outputs = unsafe { &*user_data.cast::<Outputs>() };
    outputs.rumble(large_motor, small_motor);
}

/// ViGEm's word that a game set a DualShock's motors and light bar, which come together.
unsafe extern "C" fn on_dualshock_output(
    _client: *mut c_void,
    _target: *mut c_void,
    large_motor: u8,
    small_motor: u8,
    light: LightBar,
    user_data: *mut c_void,
) {
    // SAFETY: as in `on_vibration`.
    let outputs = unsafe { &*user_data.cast::<Outputs>() };
    outputs.rumble(large_motor, small_motor);
    outputs.light(Some([light.red, light.green, light.blue]));
}

/// The controllers a slot can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Xbox360,
    DualShock4,
}

/// One connected virtual controller: the client handle, its target, and the outputs
/// the target's notification callback reads, kept alive here until the drop unregisters it.
struct Client {
    handle: *mut c_void,
    target: *mut c_void,
    kind: Kind,
    _outputs: Arc<Outputs>,
}

// The pointers are used only while the slot's mutex is held, including on drop.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            if !self.target.is_null() {
                // Ends the notification thread, which reads the target, the client, and the
                // outputs, all freed next.
                match self.kind {
                    Kind::Xbox360 => vigem_target_x360_unregister_notification(self.target),
                    Kind::DualShock4 => vigem_target_ds4_unregister_notification(self.target),
                }
            }
            if !self.target.is_null() {
                vigem_target_remove(self.handle, self.target);
                vigem_target_free(self.target);
            }
            if !self.handle.is_null() {
                vigem_disconnect(self.handle);
                vigem_free(self.handle);
            }
        }
    }
}

impl Client {
    /// A new controller of `kind` at the state `state`, whose outputs go to `outputs`.
    fn open(
        index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, String> {
        unsafe {
            let handle = vigem_alloc();
            if handle.is_null() {
                return Err("vigem_alloc returned no client".to_string());
            }
            let status = vigem_connect(handle);
            if status != VIGEM_SUCCESS {
                vigem_free(handle);
                return Err(format!("ViGEmBus connect failed: {status:#x}"));
            }
            let target = match kind {
                Kind::Xbox360 => vigem_target_x360_alloc(),
                Kind::DualShock4 => vigem_target_ds4_alloc(),
            };
            if target.is_null() {
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("ViGEmClient made no target".to_string());
            }
            if vigem_target_add(handle, target) != VIGEM_SUCCESS {
                vigem_target_free(target);
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("ViGEmBus refused a virtual controller".to_string());
            }
            let client = Self {
                handle,
                target,
                kind,
                _outputs: outputs.clone(),
            };
            match client.update(state) {
                VIGEM_SUCCESS => {}
                VIGEM_NOT_SUPPORTED => {
                    return Err("this ViGEmBus takes no motion; 1.17 and later do".to_string());
                }
                status => return Err(format!("the controller took no state: {status:#x}")),
            }
            // The client keeps the outputs alive past the registration, which its drop removes.
            let outputs = Arc::as_ptr(&outputs).cast_mut().cast();
            let status = match kind {
                Kind::Xbox360 => {
                    vigem_target_x360_register_notification(handle, target, on_vibration, outputs)
                }
                Kind::DualShock4 => vigem_target_ds4_register_notification(
                    handle,
                    target,
                    on_dualshock_output,
                    outputs,
                ),
            };
            if status != VIGEM_SUCCESS {
                log::warn!(target: "gamepad", "slot {index}: rumble notifications unavailable: {status:#x}");
            }
            Ok(client)
        }
    }

    /// Give the controller the state `state`; ViGEm's status.
    fn update(&self, state: &State) -> u32 {
        // SAFETY: both handles are live until this client drops, and each report has the layout
        // of the one the library takes by value.
        unsafe {
            match self.kind {
                Kind::Xbox360 => vigem_target_x360_update(self.handle, self.target, state.pad),
                Kind::DualShock4 => {
                    let report = DualShockReport(state.shock.report(&state.pad));
                    vigem_target_ds4_update_ex(self.handle, self.target, report)
                }
            }
        }
    }
}

/// What the client holds: the controls of every pad, and what a DualShock 4 has beside them.
#[derive(Clone, Copy, Default)]
struct State {
    pad: Report,
    shock: DualShock,
}

/// One virtual controller.
pub struct Pad {
    index: usize,
    inner: Mutex<Inner>,
    outputs: Arc<Outputs>,
    /// Whether the client driving the slot last asked for motion sensors.
    motion_wanted: AtomicBool,
    /// Serializes what plugs a controller in or out.
    change: tokio::sync::Mutex<()>,
}

struct Inner {
    client: Option<Client>,
    state: State,
}

impl Inner {
    /// Hand the state to the controller, if one is there.
    fn update(&self) {
        if let Some(client) = self.client.as_ref() {
            client.update(&self.state);
        }
    }
}

impl Pad {
    /// A pad for slot `index`; nothing is created until [`Self::start`].
    pub fn new(index: usize, _socket_dir: &Path, _uinput_enabled: bool) -> Arc<Pad> {
        Arc::new(Pad {
            index,
            inner: Mutex::new(Inner {
                client: None,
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
        self.inner.lock().is_ok_and(|i| i.client.is_some())
    }

    /// There is no kernel uinput device on Windows.
    pub fn uinput_enabled(&self) -> bool {
        false
    }

    /// The ViGEmBus device is the slot's backend.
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
            let client = inner.client.as_ref();
            client.is_some_and(|client| client.kind == Kind::DualShock4)
        })
    }

    /// Put the controller last asked for in the place of the one that is there; false where
    /// the slot has none or the driver refuses it, which leaves an Xbox 360 one. Changes asked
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
        let plain = self.plug(Kind::Xbox360).await;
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
        let (index, outputs) = (self.index, self.outputs.clone());
        let state = self.inner.lock().map_err(|e| e.to_string())?.state;
        let client =
            tokio::task::spawn_blocking(move || Client::open(index, kind, outputs, &state))
                .await
                .map_err(|e| e.to_string())??;
        let mut inner = self.inner.lock().map_err(|e| e.to_string())?;
        inner.client = Some(client);
        inner.update();
        Ok(())
    }

    /// Take the controller away; false where there was none.
    async fn unplug(&self) -> bool {
        let taken = self.inner.lock().ok().and_then(|mut i| i.client.take());
        let Some(client) = taken else {
            return false;
        };
        let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        true
    }

    /// How many client controls are held away from rest.
    pub fn held_count(&self) -> usize {
        self.inner.lock().map_or(0, |i| {
            i.state.pad.held_count() + usize::from(i.state.shock.touchpad())
        })
    }

    /// Where a game's vibration on this pad is sent: ViGEm reports it as the levels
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

    /// Create the virtual controller. A missing driver is reported by `false`.
    pub async fn start(&self) -> bool {
        let _change = self.change.lock().await;
        if self.running() {
            return true;
        }
        let plugged = self.plug(Kind::Xbox360).await;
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

    /// Tell the client the light bar's color. ViGEm relays each vibration report as it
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

    #[link(name = "Xinput")]
    unsafe extern "system" {
        fn XInputSetState(index: u32, vibration: *const XInputVibration) -> u32;
    }

    /// Requires the ViGEmBus driver installed; run with `--ignored`. Setting vibration on
    /// each XInput index in turn also rumbles a physical pad briefly where one sits at
    /// index 0, which the host's owner has to accept for the run.
    #[tokio::test]
    #[ignore = "requires the ViGEmBus driver installed"]
    async fn a_virtual_controller_opens_takes_state_and_relays_rumble() {
        let pad = Pad::new(0, Path::new("."), false);
        assert!(
            pad.start().await,
            "the ViGEmBus driver and client library must be installed"
        );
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
        let mut fired = false;
        for index in 0..4 {
            // SAFETY: both vibration values outlive each call.
            unsafe {
                XInputSetState(index, &loud);
                for _ in 0..20 {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    if seen.lock().unwrap().iter().any(|(s, _, _)| *s > 0.8) {
                        fired = true;
                        break;
                    }
                }
                XInputSetState(index, &still);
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
    async fn a_client_with_motion_gets_a_dualshock_and_the_next_an_xbox_pad() {
        let pad = Pad::new(0, Path::new("."), false);
        assert!(pad.start().await, "the ViGEmBus driver must be installed");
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
