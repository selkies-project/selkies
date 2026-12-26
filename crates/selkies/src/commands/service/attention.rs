/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Ctrl+Alt+Del, which no program sends as keys: Windows takes it from the keyboard, or from a
//! service that calls `SendSAS`, where the machine's policy "Disable or enable software Secure
//! Attention Sequence" lets services do so. The call of a service reaches the session at the
//! machine's own monitor, and that of a process which runs as SYSTEM in a Remote Desktop session the
//! session it is in.
//!
//! A machine without that policy lets none. The process that presses then sets it for the length of
//! the call and takes it away again. What one that did not live to do so has left, the service takes
//! away as it starts and whenever a helper has ended ([`recover`]). Where an administrator set it, it
//! stays as it is, and where that leaves services out, nothing is pressed.

use std::sync::{Mutex, PoisonError};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, RRF_RT_REG_DWORD, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};
use windows::core::{BOOL, PCWSTR, s, w};

use crate::secure_desktop::wire::Refusal;

/// Where the policy is, a number: 0 for nobody, 1 for services, 2 for the programs that ease access,
/// 3 for both.
const KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Policies\System");
const VALUE: PCWSTR = w!("SoftwareSASGeneration");
const SERVICES: u32 = 1;
/// Where the service notes that the policy is its own doing: only an administrator writes there.
const OWN_KEY: PCWSTR = w!(r"Software\Selkies");
const OWN_VALUE: PCWSTR = w!("SetSoftwareSASGeneration");

/// Held by a press of this process, which [`recover`] waits for: the registry does not say whose the
/// policy is.
static PRESSING: Mutex<()> = Mutex::new(());

/// Whether `policy`, as an administrator set it or not, is to be set for the call.
fn to_be_set(policy: Option<u32>) -> Result<bool, Refusal> {
    match policy {
        None => Ok(true),
        Some(who) if who & SERVICES != 0 => Ok(false),
        Some(_) => Err(Refusal::Policy),
    }
}

/// The number `value` of `key`, where it is there.
fn read(key: PCWSTR, value: PCWSTR) -> Result<Option<u32>, Refusal> {
    let (mut number, mut length) = (0u32, size_of::<u32>() as u32);
    // SAFETY: the call writes no more than the number it is told there is room for.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            value,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut number).cast()),
            Some(&mut length),
        )
    };
    match read {
        ERROR_FILE_NOT_FOUND => Ok(None),
        read => read
            .ok()
            .map(|()| Some(number))
            .map_err(|_| Refusal::Failed),
    }
}

/// Set `value` of `key` to the number `number`.
fn write(key: PCWSTR, value: PCWSTR, number: u32) -> Result<(), Refusal> {
    // SAFETY: the number is as long as it says.
    let written = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            key,
            value,
            REG_DWORD.0,
            Some((&raw const number).cast()),
            size_of::<u32>() as u32,
        )
    };
    written.ok().map_err(|_| Refusal::Failed)
}

/// The policy set until this drops.
struct Allowed;

impl Allowed {
    fn new() -> Result<Self, Refusal> {
        write(OWN_KEY, OWN_VALUE, SERVICES)?;
        // From here on a drop puts back what there is of it.
        let allowed = Allowed;
        write(KEY, VALUE, SERVICES)?;
        Ok(allowed)
    }
}

impl Drop for Allowed {
    fn drop(&mut self) {
        // SAFETY: the strings are constants.
        unsafe {
            let gone = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, KEY, VALUE);
            if gone.is_ok() || gone == ERROR_FILE_NOT_FOUND {
                let _ = RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, OWN_KEY, OWN_VALUE);
            }
        }
    }
}

/// Take the policy away that a process which ended within the call left set. A press of this process
/// ends first; one of a helper that goes on would lose it.
pub fn recover() {
    let _pressing = PRESSING.lock().unwrap_or_else(PoisonError::into_inner);
    if read(OWN_KEY, OWN_VALUE) == Ok(Some(SERVICES)) {
        drop(Allowed);
    }
}

/// `SendSAS`, whose library not every edition of Windows has.
fn library() -> Option<unsafe extern "system" fn(BOOL)> {
    // SAFETY: the system's own library, which stays loaded, and the function's documented signature.
    unsafe {
        let sas: HMODULE =
            LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        GetProcAddress(sas, s!("SendSAS")).map(|send| std::mem::transmute(send))
    }
}

/// Press Ctrl+Alt+Del, as the process itself: a thread that acts as somebody else, even as the
/// service in another session, opens nothing.
///
/// # Errors
/// The policy leaves services out, or Windows refused. Windows does not say whether it was taken.
pub fn press() -> Result<(), Refusal> {
    let send = library().ok_or(Refusal::Failed)?;
    let _pressing = PRESSING.lock().unwrap_or_else(PoisonError::into_inner);
    let _allowed = to_be_set(read(KEY, VALUE)?)?
        .then(Allowed::new)
        .transpose()?;
    // SAFETY: the function's documented signature, and the caller is no user.
    unsafe { send(false.into()) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_administrators_policy_is_kept() {
        assert_eq!(to_be_set(None), Ok(true));
        assert_eq!(to_be_set(Some(0)), Err(Refusal::Policy));
        assert_eq!(to_be_set(Some(1)), Ok(false));
        assert_eq!(to_be_set(Some(2)), Err(Refusal::Policy));
        assert_eq!(to_be_set(Some(3)), Ok(false));
    }

    #[test]
    fn the_policy_is_set_until_it_is_dropped_or_the_next_start() {
        let policy = || read(KEY, VALUE);
        if policy() != Ok(None) {
            return;
        }
        let allowed = Allowed::new().unwrap();
        assert_eq!(policy(), Ok(Some(SERVICES)));
        drop(allowed);
        assert_eq!(policy(), Ok(None));
        std::mem::forget(Allowed::new().unwrap());
        assert_eq!(policy(), Ok(Some(SERVICES)));
        recover();
        assert_eq!(policy(), Ok(None));
        // Not from under a press of this process.
        let pressing = PRESSING.lock().unwrap_or_else(PoisonError::into_inner);
        let allowed = Allowed::new().unwrap();
        let recovering = std::thread::spawn(recover);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(policy(), Ok(Some(SERVICES)));
        drop((allowed, pressing));
        recovering.join().unwrap();
        assert_eq!(policy(), Ok(None));
        // An administrator's own is not the service's to take away.
        write(KEY, VALUE, 2).unwrap();
        recover();
        assert_eq!(policy(), Ok(Some(2)));
        drop(Allowed);
    }
}
