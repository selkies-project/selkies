/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Virtual gamepad slots on Windows through the ViGEmClient library, statically linked
//! from the vendored source in `vendor/vigemclient` (built by `build.rs`). Each slot
//! presents an Xbox 360 controller to the desktop and drives it from the browser Gamepad API
//! changes the server receives. The ViGEmBus driver itself is an external prerequisite,
//! documented in `docs/windows-drivers.md`; without it `start` reports that no device came
//! up, the same answer a Linux host without a virtual device gives.
//!
//! The client library's handles are raw pointers owned by one slot and used only under its
//! mutex, so the slot can be shared with the async server without handing the pointers across
//! threads at once.

use std::ffi::c_void;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::mapper::{self, AXES_MAP, BTN_MAP};

/// ViGEm reports success with this value, not zero.
const VIGEM_SUCCESS: u32 = 0x2000_0000;

/// XInput button flags, in the order of `mapper::BTN_MAP`.
const XINPUT_BUTTONS: [u16; 11] = [
    0x1000, // A
    0x2000, // B
    0x4000, // X
    0x8000, // Y
    0x0100, // left shoulder
    0x0200, // right shoulder
    0x0020, // back
    0x0010, // start
    0x0400, // guide
    0x0040, // left thumb
    0x0080, // right thumb
];

/// The state one controller holds, mirrored on every update.
#[derive(Clone, Copy, Default)]
struct State {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    sticks: [i16; 4],
    hat: [i8; 2],
}

/// What a pad tells the client to play: each motor's level, 0 to 1, and how long in ms.
pub type RumbleSink = Arc<dyn Fn(f64, f64, u32) + Send + Sync>;

/// How long one ViGEm vibration report plays for. ViGEm reports motor levels with no
/// duration, so each report is relayed as a one-second effect: the next report renews it,
/// a zero report cuts it short, and the client clamps it to its own maximum either way.
const RUMBLE_DURATION_MS: u32 = 1000;

unsafe extern "C" {
    fn vigem_alloc() -> *mut c_void;
    fn vigem_free(client: *mut c_void);
    fn vigem_connect(client: *mut c_void) -> u32;
    fn vigem_disconnect(client: *mut c_void);
    fn vigem_target_x360_alloc() -> *mut c_void;
    fn vigem_target_free(target: *mut c_void);
    fn vigem_target_add(client: *mut c_void, target: *mut c_void) -> u32;
    fn vigem_target_remove(client: *mut c_void, target: *mut c_void) -> u32;
    fn vigem_target_x360_update(
        client: *mut c_void,
        target: *mut c_void,
        pad: XInputGamepad,
    ) -> u32;
    fn vigem_target_x360_register_notification(
        client: *mut c_void,
        target: *mut c_void,
        notification: unsafe extern "C" fn(*mut c_void, *mut c_void, u8, u8, u8, *mut c_void),
        user_data: *mut c_void,
    ) -> u32;
    fn vigem_target_x360_unregister_notification(target: *mut c_void);
}

/// ViGEm's word that a game's vibration level changed: both motors and the LED index,
/// with the rumble holder the target registered as user data.
unsafe extern "C" fn on_vibration(
    _client: *mut c_void,
    _target: *mut c_void,
    large_motor: u8,
    small_motor: u8,
    _led: u8,
    user_data: *mut c_void,
) {
    // SAFETY: the registering `Client` keeps the holder alive until it unregisters this
    // callback in its drop, and passes its pointer as the user data.
    unsafe {
        let holder = &*user_data.cast::<Mutex<Option<RumbleSink>>>();
        let sink = holder.lock().ok().and_then(|held| held.clone());
        if let Some(sink) = sink {
            sink(
                f64::from(large_motor) / 255.0,
                f64::from(small_motor) / 255.0,
                RUMBLE_DURATION_MS,
            );
        }
    }
}

/// One connected virtual controller: the client handle, its target, and the rumble holder
/// the target's notification callback reads, kept alive here until the drop unregisters it.
struct Client {
    handle: *mut c_void,
    target: *mut c_void,
    _rumble: Arc<Mutex<Option<RumbleSink>>>,
}

// The pointers are used only while the slot's mutex is held, including on drop.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            if !self.target.is_null() {
                // Before the holder this callback reads can be freed with this client.
                vigem_target_x360_unregister_notification(self.target);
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

/// The C layout `vigem_target_x360_update` expects.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XInputGamepad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    left_x: i16,
    left_y: i16,
    right_x: i16,
    right_y: i16,
}

impl Client {
    fn open(index: usize, rumble: Arc<Mutex<Option<RumbleSink>>>) -> Result<Self, String> {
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
            let target = vigem_target_x360_alloc();
            if target.is_null() {
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("vigem_target_x360_alloc returned no target".to_string());
            }
            if vigem_target_add(handle, target) != VIGEM_SUCCESS {
                vigem_target_free(target);
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("ViGEmBus refused a virtual controller".to_string());
            }
            // SAFETY: `rumble` moves into the client below and outlives the registration,
            // which the client's drop removes before anything is freed.
            let status = vigem_target_x360_register_notification(
                handle,
                target,
                on_vibration,
                Arc::as_ptr(&rumble).cast_mut().cast(),
            );
            if status != VIGEM_SUCCESS {
                log::warn!(target: "gamepad", "slot {index}: rumble notifications unavailable: {status:#x}");
            }
            Ok(Self {
                handle,
                target,
                _rumble: rumble,
            })
        }
    }

    fn update(&self, state: State) -> bool {
        let mut pad = XInputGamepad {
            buttons: state.buttons,
            left_trigger: state.left_trigger,
            right_trigger: state.right_trigger,
            left_x: state.sticks[0],
            left_y: state.sticks[1],
            right_x: state.sticks[2],
            right_y: state.sticks[3],
        };
        let (hat_x, hat_y) = (state.hat[0], state.hat[1]);
        if hat_x > 0 {
            pad.buttons |= 0x0008;
        } else if hat_x < 0 {
            pad.buttons |= 0x0004;
        }
        if hat_y > 0 {
            pad.buttons |= 0x0002;
        } else if hat_y < 0 {
            pad.buttons |= 0x0001;
        }
        unsafe { vigem_target_x360_update(self.handle, self.target, pad) == VIGEM_SUCCESS }
    }
}

/// One virtual Xbox 360 controller.
pub struct Pad {
    index: usize,
    inner: Mutex<Inner>,
    /// The rumble sink apart from `inner`, so ViGEm's notification thread can read it
    /// without the pad lock a state update may hold.
    rumble_sink: Arc<Mutex<Option<RumbleSink>>>,
}

struct Inner {
    client: Option<Client>,
    state: State,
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
            rumble_sink: Arc::new(Mutex::new(None)),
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

    /// No motion sensor node publishes on Windows: ViGEmBus carries no accelerometer.
    pub fn want_motion(&self, _on: bool) {}

    /// No motion sensors are up.
    pub fn has_motion(&self) -> bool {
        false
    }

    /// Nothing to apply: no sensor node exists to publish or remove.
    pub async fn apply_motion(&self) -> bool {
        false
    }

    /// A motion sample; no sensor node takes it.
    pub fn send_motion(&self, _sample: &super::motion::MotionSample) {}

    /// How many controls the client has moved since the last reset.
    pub fn held_count(&self) -> usize {
        self.inner
            .lock()
            .map_or(0, |i| i.state.buttons.count_ones() as usize)
    }

    /// Where a game's vibration on this pad is sent: ViGEm reports it as the levels
    /// change, and the sink relays each report to the driving client.
    pub fn set_on_rumble(&self, sink: Option<RumbleSink>) {
        if let Ok(mut held) = self.rumble_sink.lock() {
            *held = sink;
        }
    }

    /// Create the virtual controller. A missing driver is reported by `false`.
    pub async fn start(&self) -> bool {
        let index = self.index;
        let rumble = self.rumble_sink.clone();
        match tokio::task::spawn_blocking(move || Client::open(index, rumble)).await {
            Ok(Ok(client)) => {
                let mut inner = match self.inner.lock() {
                    Ok(inner) => inner,
                    Err(_) => return false,
                };
                inner.client = Some(client);
                let state = inner.state;
                inner.client.as_ref().is_some_and(|c| c.update(state))
            }
            Ok(Err(error)) => {
                log::warn!(target: "gamepad", "slot {index}: virtual gamepad unavailable: {error}");
                false
            }
            Err(_) => false,
        }
    }

    /// Apply one browser Gamepad control change to the virtual controller.
    pub fn send_event(&self, client_index: u32, client_value: f64, is_button: bool) {
        let Some(event) = mapper::map_event(client_index, client_value, is_button) else {
            return;
        };
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if event.ev_type == super::abi::EV_KEY {
            let Some(at) = BTN_MAP.iter().position(|&code| code == event.ev_code) else {
                return;
            };
            if event.ev_value == 0 {
                inner.state.buttons &= !XINPUT_BUTTONS[at];
            } else {
                inner.state.buttons |= XINPUT_BUTTONS[at];
            }
        } else {
            let Some(at) = AXES_MAP.iter().position(|&code| code == event.ev_code) else {
                return;
            };
            let value = event.ev_value;
            match at {
                0 => inner.state.sticks[0] = value as i16,
                1 => inner.state.sticks[1] = value as i16,
                2 => inner.state.left_trigger = (value >> 8).clamp(0, 255) as u8,
                3 => inner.state.sticks[2] = value as i16,
                4 => inner.state.sticks[3] = value as i16,
                5 => inner.state.right_trigger = (value >> 8).clamp(0, 255) as u8,
                6 => inner.state.hat[0] = value.clamp(-1, 1) as i8,
                7 => inner.state.hat[1] = value.clamp(-1, 1) as i8,
                _ => return,
            }
        }
        if let Some(client) = inner.client.as_ref() {
            client.update(inner.state);
        }
    }

    /// Release everything the client is holding.
    pub fn reset_state(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.state = State::default();
            if let Some(client) = inner.client.as_ref() {
                client.update(inner.state);
            }
        }
    }

    /// No kernel device to bring up; the controller is created by `start`.
    pub fn ensure_uinput(&self) {}

    /// ViGEm relays each vibration report as it arrives; there is no effect to replay.
    pub fn ff_replay(&self) {}

    /// Remove the virtual controller.
    pub async fn close(&self) {
        let index = self.index;
        let taken = self.inner.lock().ok().and_then(|mut i| i.client.take());
        if let Some(client) = taken {
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        } else {
            log::debug!(target: "gamepad", "slot {index}: no virtual controller to close");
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
}
