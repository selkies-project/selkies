/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the process asks of the system while it captures, and gives back after.
//!
//! A game that fills the GPU leaves a capture's copies, its conversion, and its encode behind
//! their frames: the scheduler takes the process's class before it looks at the priority of a
//! device. So the class is raised, to high where the process may, which takes the right to raise
//! priorities that administrators and services have, and else as far as it goes. The highest
//! class of all is left alone: it goes before the desktop's own composition, and an encoder can
//! hang in it once the GPU's memory is full. The desktop's composition, whose frames are what is
//! captured, joins the system's multimedia scheduling for the same time.
//!
//! Both belong to the process, so the first capture to come asks and the last to go gives back.

use std::sync::{Mutex, OnceLock};

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
    D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, NTSTATUS};
use windows::Win32::Graphics::Dwm::DwmEnableMMCSS;
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_BASE_PRIORITY_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::encoders::driver_library;

/// The two calls of the GPU's scheduler, which no header of the ordinary kit declares and a system
/// may lack.
struct Scheduler {
    get: unsafe extern "system" fn(HANDLE, *mut D3DKMT_SCHEDULINGPRIORITYCLASS) -> NTSTATUS,
    set: unsafe extern "system" fn(HANDLE, D3DKMT_SCHEDULINGPRIORITYCLASS) -> NTSTATUS,
}

impl Scheduler {
    fn get() -> Option<&'static Self> {
        static FOUND: OnceLock<Option<Scheduler>> = OnceLock::new();
        FOUND
            .get_or_init(|| {
                let library = driver_library("gdi32.dll").ok()?;
                // SAFETY: the two have the signatures of their fields, and the library stays.
                let found = unsafe {
                    Self {
                        get: *library
                            .get(b"D3DKMTGetProcessSchedulingPriorityClass\0")
                            .ok()?,
                        set: *library
                            .get(b"D3DKMTSetProcessSchedulingPriorityClass\0")
                            .ok()?,
                    }
                };
                std::mem::forget(library);
                Some(found)
            })
            .as_ref()
    }

    /// The process's class.
    fn class(&self) -> Option<D3DKMT_SCHEDULINGPRIORITYCLASS> {
        let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
        // SAFETY: the call writes the process's own class.
        unsafe { (self.get)(GetCurrentProcess(), &mut class) }
            .is_ok()
            .then_some(class)
    }

    /// Give the process `class`; whether it got it.
    fn give(&self, class: D3DKMT_SCHEDULINGPRIORITYCLASS) -> bool {
        // SAFETY: a setting of the process's own.
        unsafe { (self.set)(GetCurrentProcess(), class) }.is_ok()
    }

    /// Raise the process's class; the one it had, where that worked.
    fn raise(&self) -> Option<D3DKMT_SCHEDULINGPRIORITYCLASS> {
        let before = self.class()?;
        let _right = Right::to_raise();
        let raised = [
            D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL,
        ]
        .into_iter()
        .find(|&class| class.0 > before.0 && self.give(class));
        crate::log::debug!(
            "[Windows] The process is of class {} at the GPU's scheduler.",
            raised.unwrap_or(before).0
        );
        raised.map(|_| before)
    }
}

/// How many hold an urgency, and what the first of them found.
struct Holders<T> {
    count: usize,
    found: Option<T>,
}

impl<T> Holders<T> {
    const NONE: Self = Self {
        count: 0,
        found: None,
    };

    /// One more comes; the first does `raise`, whose answer is kept.
    fn enter(&mut self, raise: impl FnOnce() -> T) {
        self.count += 1;
        if self.count == 1 {
            self.found = Some(raise());
        }
    }

    /// One goes; the last hands what the first kept to `restore`.
    fn leave(&mut self, restore: impl FnOnce(T)) {
        self.count -= 1;
        if self.count == 0
            && let Some(found) = self.found.take()
        {
            restore(found);
        }
    }
}

/// The class to put back, where it was raised.
static HOLDERS: Mutex<Holders<Option<D3DKMT_SCHEDULINGPRIORITYCLASS>>> = Mutex::new(Holders::NONE);

/// The process's urgency, for as long as one of these lives.
pub(super) struct Urgency(());

impl Urgency {
    pub fn enter() -> Self {
        HOLDERS.lock().unwrap().enter(|| {
            // SAFETY: a request of the process's, taken back by the last holder.
            if let Err(e) = unsafe { DwmEnableMMCSS(true) } {
                crate::log::debug!("[Windows] The desktop's composition is not hurried: {e}.");
            }
            Scheduler::get().and_then(Scheduler::raise)
        });
        Self(())
    }
}

impl Drop for Urgency {
    fn drop(&mut self) {
        HOLDERS.lock().unwrap().leave(|class| {
            // SAFETY: takes back what the first holder asked for.
            let _ = unsafe { DwmEnableMMCSS(false) };
            if let (Some(scheduler), Some(class)) = (Scheduler::get(), class) {
                scheduler.give(class);
            }
        });
    }
}

/// The right to raise priorities, turned on in the process's token until this drops, where the
/// token has it and it was off.
struct Right {
    token: HANDLE,
    before: TOKEN_PRIVILEGES,
}

impl Right {
    fn to_raise() -> Option<Self> {
        let mut token = HANDLE::default();
        let mut wanted = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Attributes: SE_PRIVILEGE_ENABLED,
                ..Default::default()
            }],
        };
        // SAFETY: the calls read and write the structures they are handed, whose size they are
        // told, and the token is closed by `Drop`.
        unsafe {
            LookupPrivilegeValueW(
                None,
                SE_INC_BASE_PRIORITY_NAME,
                &mut wanted.Privileges[0].Luid,
            )
            .ok()?;
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .ok()?;
            let mut right = Self {
                token,
                before: TOKEN_PRIVILEGES::default(),
            };
            let mut length = 0;
            AdjustTokenPrivileges(
                token,
                false,
                Some(&wanted),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut right.before),
                Some(&mut length),
            )
            .ok()?;
            Some(right)
        }
    }
}

impl Drop for Right {
    fn drop(&mut self) {
        // SAFETY: the privileges this one changed go back to what they were, none where it changed
        // none, and nothing uses the token after.
        unsafe {
            if self.before.PrivilegeCount > 0 {
                let _ = AdjustTokenPrivileges(self.token, false, Some(&self.before), 0, None, None);
            }
            let _ = CloseHandle(self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first of several asks, and the last gives back what the first found.
    #[test]
    fn the_last_to_go_gives_back() {
        let mut holders = Holders::NONE;
        let mut class = 2;
        holders.enter(|| std::mem::replace(&mut class, 4));
        holders.enter(|| std::mem::replace(&mut class, 9));
        holders.leave(|_| panic!("one is left"));
        assert_eq!(class, 4);
        holders.leave(|found| class = found);
        assert_eq!(class, 2);
        holders.enter(|| 7);
        holders.leave(|found| class = found);
        assert_eq!(class, 7);
    }

    /// The process is as it was once nothing captures.
    #[test]
    fn the_process_gets_its_class_back() {
        let class = || Scheduler::get().and_then(Scheduler::class);
        let before = class();
        let held = (Urgency::enter(), Urgency::enter());
        drop(held);
        assert_eq!(class(), before);
    }
}
