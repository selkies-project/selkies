/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The ViGEmBus driver, one of the choices of `gamepad_driver`, through its client library, which
//! `build.rs` links from the source in `vendor/vigemclient`.
//!
//! ViGEmBus is a kernel driver nobody maintains, so nothing here runs, not even the search for
//! the driver, before a [`Controller`] is opened, and `pad_win.rs` opens one only where the operator chose it.
//!
//! The library's handles are raw pointers owned by one controller and used only under its slot's
//! mutex, so the slot can be shared with the async server without handing the pointers across
//! threads at once.

use std::ffi::c_void;
use std::sync::Arc;

use super::dualshock::REPORT_SIZE;
use super::pad::{Outputs, State};
use super::places::{Kind, Refusal};
use super::xinput::Report;

/// ViGEm reports success with this value, not zero.
const VIGEM_SUCCESS: u32 = 0x2000_0000;
/// Its word that the driver takes no motion, which it does from version 1.17 on.
const VIGEM_NOT_SUPPORTED: u32 = 0xe000_0016;
/// Its word that no driver answers to the interface.
const VIGEM_BUS_NOT_FOUND: u32 = 0xe000_0001;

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
    // SAFETY: the registering [`Controller`] keeps the outputs alive until it unregisters this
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

/// One connected virtual controller: the client handle, its target, and the outputs
/// the target's notification callback reads, kept alive here until the drop unregisters it.
pub(super) struct Controller {
    handle: *mut c_void,
    target: *mut c_void,
    kind: Kind,
    _outputs: Arc<Outputs>,
}

// The pointers are used only while the slot's mutex is held, including on drop.
unsafe impl Send for Controller {}
unsafe impl Sync for Controller {}

impl Drop for Controller {
    fn drop(&mut self) {
        unsafe {
            if !self.target.is_null() {
                // Ends the notification thread, which reads the target, the client, and the
                // outputs, all freed next.
                match self.kind {
                    Kind::Xbox => vigem_target_x360_unregister_notification(self.target),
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

/// Whether the driver answers, asked without a controller coming up.
pub(super) fn ready() -> Result<(), Refusal> {
    // SAFETY: the client is this call's own.
    unsafe {
        let client = connect()?;
        vigem_disconnect(client);
        vigem_free(client);
    }
    Ok(())
}

/// A client of the driver, connected.
unsafe fn connect() -> Result<*mut c_void, Refusal> {
    // SAFETY: the client is freed where it does not connect, and the caller's else.
    unsafe {
        let handle = vigem_alloc();
        if handle.is_null() {
            return Err("vigem_alloc returned no client".to_string().into());
        }
        match vigem_connect(handle) {
            VIGEM_SUCCESS => Ok(handle),
            status => {
                vigem_free(handle);
                Err(match status {
                    VIGEM_BUS_NOT_FOUND => Refusal::away("ViGEmBus is not installed"),
                    status => format!("ViGEmBus connect failed: {status:#x}").into(),
                })
            }
        }
    }
}

impl Controller {
    /// A new controller of `kind` at the state `state`, whose outputs go to `outputs`.
    pub(super) fn open(
        index: usize,
        kind: Kind,
        outputs: Arc<Outputs>,
        state: &State,
    ) -> Result<Self, Refusal> {
        unsafe {
            let handle = connect()?;
            let target = match kind {
                Kind::Xbox => vigem_target_x360_alloc(),
                Kind::DualShock4 => vigem_target_ds4_alloc(),
            };
            if target.is_null() {
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("ViGEmClient made no target".to_string().into());
            }
            if vigem_target_add(handle, target) != VIGEM_SUCCESS {
                vigem_target_free(target);
                vigem_disconnect(handle);
                vigem_free(handle);
                return Err("ViGEmBus refused a virtual controller".to_string().into());
            }
            let controller = Self {
                handle,
                target,
                kind,
                _outputs: outputs.clone(),
            };
            match controller.status_of(state) {
                VIGEM_SUCCESS => {}
                VIGEM_NOT_SUPPORTED => {
                    return Err("this ViGEmBus takes no motion; 1.17 and later do"
                        .to_string()
                        .into());
                }
                status => return Err(format!("the controller took no state: {status:#x}").into()),
            }
            // The client keeps the outputs alive past the registration, which its drop removes.
            let outputs = Arc::as_ptr(&outputs).cast_mut().cast();
            let status = match kind {
                Kind::Xbox => {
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
            Ok(controller)
        }
    }

    /// Give the controller the state `state` and return ViGEm's status.
    fn status_of(&self, state: &State) -> u32 {
        // SAFETY: both handles are live until this controller drops, and each report has the layout
        // of the one the library takes by value.
        unsafe {
            match self.kind {
                Kind::Xbox => vigem_target_x360_update(self.handle, self.target, state.pad),
                Kind::DualShock4 => {
                    let report = DualShockReport(state.shock.report(&state.pad));
                    vigem_target_ds4_update_ex(self.handle, self.target, report)
                }
            }
        }
    }
    /// Whether it has motion sensors.
    pub(super) fn has_motion(&self) -> bool {
        self.kind == Kind::DualShock4
    }

    /// Give the controller the state `state`.
    pub(super) fn update(&self, state: &State) {
        self.status_of(state);
    }
}
