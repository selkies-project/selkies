/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keeps the machine up while somebody watches: one who only watches sends no input, so Windows
//! would put the display to sleep under the stream, which then stands still, and later itself.
//!
//! A power request of the process does it (`powercfg /requests` lists it with its reason), held
//! while any capture runs and given back with the last one. It keeps a display on that is on, but
//! wakes none that sleeps and stops none that is about to: that takes input, a move of the pointer
//! there and back.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWER_REQUEST_TYPE, POWERBROADCAST_SETTING,
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest, PowerSettingRegisterNotification,
};
use windows::Win32::System::SystemServices::{
    GUID_CONSOLE_DISPLAY_STATE, POWER_REQUEST_CONTEXT_VERSION,
};
use windows::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
use windows::core::PWSTR;

/// What Windows says of the display: off, on, dimmed, or, as here, nothing yet.
static DISPLAY: AtomicU32 = AtomicU32::new(UNKNOWN);
const OFF: u32 = 0;
const UNKNOWN: u32 = u32::MAX;

/// How long Windows may take to say whether the display is on.
const ANSWER_WAIT: Duration = Duration::from_millis(100);
/// How long a sleeping display may take to come on; the capture starts then all the same.
const WAKE_WAIT: Duration = Duration::from_secs(3);

/// The requests in force and how many hold each.
struct Requests {
    display: Request,
    system: Request,
    /// Windows tells [`DISPLAY`].
    watched: bool,
}

static REQUESTS: Mutex<Requests> = Mutex::new(Requests {
    display: Request::new(PowerRequestDisplayRequired),
    system: Request::new(PowerRequestSystemRequired),
    watched: false,
});

/// One kind of power request, counted.
struct Request {
    kind: POWER_REQUEST_TYPE,
    holders: usize,
    /// The request's handle as a number, a handle being no thread's own here.
    handle: Option<isize>,
}

impl Request {
    const fn new(kind: POWER_REQUEST_TYPE) -> Self {
        Self {
            kind,
            holders: 0,
            handle: None,
        }
    }

    /// Hold the request once more; whether it came into force now.
    fn take(&mut self) -> windows::core::Result<bool> {
        self.holders += 1;
        if self.handle.is_some() {
            return Ok(false);
        }
        let mut reason: Vec<u16> = "The desktop is being streamed\0".encode_utf16().collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason.as_mut_ptr()),
            },
        };
        // SAFETY: the context and its text outlive the call that copies them, and a request that
        // does not come into force is closed.
        unsafe {
            let handle = PowerCreateRequest(&context)?;
            if let Err(e) = PowerSetRequest(handle, self.kind) {
                let _ = CloseHandle(handle);
                return Err(e);
            }
            self.handle = Some(handle.0 as isize);
        }
        Ok(true)
    }

    /// Give one hold back, and the request with the last.
    fn give_back(&mut self) {
        self.holders -= 1;
        if self.holders > 0 {
            return;
        }
        if let Some(handle) = self.handle.take() {
            let handle = HANDLE(handle as *mut c_void);
            // SAFETY: the request made in `take`, closed once.
            unsafe {
                let _ = PowerClearRequest(handle, self.kind);
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// Holds the machine up until it drops.
pub(crate) struct Awake {
    display: bool,
}

impl Awake {
    /// For a capture of this machine's screen: the display is woken where it sleeps, and it and the
    /// system stay on.
    pub fn display() -> Self {
        Self::hold(true)
    }

    /// For the stream of another machine, which this one's display has no part in.
    pub fn system() -> Self {
        Self::hold(false)
    }

    fn hold(display: bool) -> Self {
        let mut requests = REQUESTS.lock().unwrap();
        let system = requests.system.take();
        let shown = display.then(|| requests.display.take());
        if display {
            requests.watch();
        }
        let first = requests.display.holders == 1;
        drop(requests);
        let what = if display {
            "The display and the system are"
        } else {
            "The system is"
        };
        match shown.unwrap_or(system) {
            Ok(true) => println!("[Windows] {what} kept awake while the stream runs."),
            Ok(false) => {}
            Err(e) => eprintln!("[Windows] {what} not kept awake: {e}"),
        }
        if display {
            wake(first);
        }
        Self { display }
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        let mut requests = REQUESTS.lock().unwrap();
        requests.system.give_back();
        if self.display {
            requests.display.give_back();
        }
    }
}

impl Requests {
    /// Have Windows tell [`DISPLAY`] from now on, which it does once at the call.
    fn watch(&mut self) {
        if self.watched {
            return;
        }
        self.watched = true;
        let mut wanted = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(told),
            Context: std::ptr::null_mut(),
        };
        let mut registration = std::ptr::null_mut();
        // SAFETY: the callback is a function of this program, registered for the process's life.
        let registered = unsafe {
            PowerSettingRegisterNotification(
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((&raw mut wanted).cast()),
                &mut registration,
            )
        };
        if registered == ERROR_SUCCESS {
            wait_until(ANSWER_WAIT, || DISPLAY.load(Ordering::Acquire) != UNKNOWN);
        }
    }
}

/// Windows says what the display is now.
unsafe extern "system" fn told(_: *const c_void, _: u32, setting: *const c_void) -> u32 {
    let setting = setting.cast::<POWERBROADCAST_SETTING>();
    // SAFETY: Windows hands the setting this was registered for, whose data is one `DWORD`.
    unsafe {
        if !setting.is_null() && (*setting).DataLength as usize >= size_of::<u32>() {
            let state = (&raw const (*setting).Data).cast::<u32>().read_unaligned();
            DISPLAY.store(state, Ordering::Release);
        }
    }
    ERROR_SUCCESS.0
}

/// Look for `done` every few milliseconds, no longer than `limit`; whether it came.
fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + limit;
    while !done() {
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Wake the display where it sleeps, and wait for it: a monitor that sleeps may be missing from
/// the desktop, or give no picture. The `first` capture does so whatever Windows says: for the last
/// seconds before it puts the display to sleep it still calls it on, but draws nothing more, and a
/// power request comes too late then.
fn wake(first: bool) {
    if !first && DISPLAY.load(Ordering::Acquire) != OFF {
        return;
    }
    let nudge = |dx| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dwFlags: MOUSEEVENTF_MOVE,
                ..Default::default()
            },
        },
    };
    // SAFETY: the inputs and the size of one are the structures the call reads.
    unsafe { SendInput(&[nudge(1), nudge(-1)], size_of::<INPUT>() as i32) };
    if !wait_until(WAKE_WAIT, || DISPLAY.load(Ordering::Acquire) != OFF) {
        eprintln!("[Windows] The display sleeps and did not wake.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holders() -> (usize, usize) {
        let requests = REQUESTS.lock().unwrap();
        (requests.display.holders, requests.system.holders)
    }

    /// Every capture holds the requests, and the last one to end gives them back.
    #[test]
    fn the_last_capture_gives_the_requests_back() {
        let before = holders();
        let first = Awake::display();
        let second = Awake::display();
        let other = Awake::system();
        assert_eq!(holders(), (before.0 + 2, before.1 + 3));
        drop(first);
        drop(other);
        assert_eq!(holders(), (before.0 + 1, before.1 + 1));
        drop(second);
        assert_eq!(holders(), before);
        let requests = REQUESTS.lock().unwrap();
        for request in [&requests.display, &requests.system] {
            assert!(request.holders > 0 || request.handle.is_none());
        }
    }

    #[test]
    fn the_display_is_what_windows_said_last() {
        let before = DISPLAY.load(Ordering::Acquire);
        /// A setting with its data, as Windows lays the two out.
        #[repr(C)]
        struct Told {
            setting: windows::core::GUID,
            length: u32,
            state: u32,
        }
        let tell = |length| {
            let told_now = Told {
                setting: GUID_CONSOLE_DISPLAY_STATE,
                length,
                state: OFF,
            };
            // SAFETY: the setting outlives the call, and its data is as long as it says.
            unsafe { told(std::ptr::null(), 0, (&raw const told_now).cast()) };
        };
        tell(1);
        assert_eq!(DISPLAY.load(Ordering::Acquire), before, "too short to read");
        tell(4);
        assert_eq!(DISPLAY.swap(before, Ordering::AcqRel), OFF);
    }
}
