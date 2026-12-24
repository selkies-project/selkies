/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clock a frame's capture and encode are stamped with. It counts from an origin the whole
//! system shares, so a reading another library took of it compares with one taken here:
//! `selkies-rtc` reads the same for the times it sends.

/// Nanoseconds of `CLOCK_MONOTONIC`, the clock PipeWire stamps frames with.
#[cfg(unix)]
pub(crate) fn now_ns() -> i64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the call writes the timespec it is handed and nothing else.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec * 1_000_000_000 + t.tv_nsec
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(count: *mut i64) -> i32;
    fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
}

/// Nanoseconds of the performance counter, the clock Windows stamps captured frames with.
#[cfg(windows)]
pub(crate) fn now_ns() -> i64 {
    let mut count = 0;
    // SAFETY: the call writes the one integer it is handed.
    unsafe { QueryPerformanceCounter(&mut count) };
    from_counter(count)
}

/// The nanoseconds a reading `count` of the performance counter stands for, as Desktop Duplication
/// stamps a frame.
#[cfg(windows)]
pub(crate) fn from_counter(count: i64) -> i64 {
    use std::sync::OnceLock;
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        // SAFETY: the call writes the one integer it is handed.
        unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency.max(1)
    });
    (i128::from(count) * 1_000_000_000 / i128::from(frequency)) as i64
}
