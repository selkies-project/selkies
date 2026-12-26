/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Waits of the length asked for. The system's ordinary ones end on a tick of up to 15.6 ms,
//! which is a whole frame of the screen.

use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

/// An event any thread sets and one wait takes.
pub(super) struct Event(HANDLE);

// SAFETY: the system's events are free of any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> Result<Self, String> {
        // SAFETY: the call only makes an object.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(|e| format!("CreateEventW: {e}"))
    }

    pub fn set(&self) {
        // SAFETY: the handle is this event's until it drops.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: nothing uses the handle after.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A timer of the capture's thread, and the finer system tick the waits without one keep to.
pub(super) struct Alarm(HANDLE);

impl Alarm {
    pub fn new() -> Result<Self, String> {
        // SAFETY: the calls only make an object and count this user of the finer tick.
        unsafe {
            let made = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
            .map_err(|e| format!("CreateWaitableTimerExW: {e}"))?;
            timeBeginPeriod(1);
            Ok(Self(made))
        }
    }

    /// Wait for `length`, or until `event` is set, whose set it takes; whether it was.
    pub fn wait(&self, event: Option<&Event>, length: Duration) -> bool {
        // Counted in 100 ns, negative for a time from now.
        let due = -((length.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64);
        // SAFETY: the handles live for the length of the call.
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_err() {
                std::thread::sleep(length);
                return false;
            }
            match event {
                Some(event) => {
                    WaitForMultipleObjects(&[event.0, self.0], false, INFINITE) == WAIT_OBJECT_0
                }
                None => {
                    WaitForMultipleObjects(&[self.0], false, INFINITE);
                    false
                }
            }
        }
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        // SAFETY: the tick was asked for once, and nothing uses the handle after.
        unsafe {
            timeEndPeriod(1);
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A wait ends at its time, or as the event is set, which counts for one wait.
    #[test]
    fn a_wait_ends_at_its_time_or_with_the_event() {
        let (alarm, event) = (Alarm::new().unwrap(), Event::new().unwrap());
        let start = Instant::now();
        assert!(!alarm.wait(Some(&event), Duration::from_millis(20)));
        assert!(start.elapsed() >= Duration::from_millis(19));
        event.set();
        assert!(alarm.wait(Some(&event), Duration::from_secs(20)));
        assert!(!alarm.wait(Some(&event), Duration::from_millis(1)));
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
