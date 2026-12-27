/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! SudoVDA's device and the desktop its monitors come to: what [`super::sudovda`] decides, done.
//!
//! The driver is the user's to install. Where its device interface is there, the server has one
//! monitor of it while clients stream, a second one while a page has a second display the host has
//! no monitor for, and calls the driver from a thread of its own for as long,
//! which the driver's watchdog asks for. Where it is not, or it made no monitor just now, every
//! function here says so and the displays are what they are without it.

use std::ffi::c_void;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use parking_lot::Mutex;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_SUCCESS,
};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW};
use windows::core::{GUID, HSTRING, Owned};

use super::sudovda::{self, Host, Mode, Own, SLOTS, Slot, Target, request};
use super::win32_display;

/// How long the driver may take over a request.
const ANSWER: Duration = Duration::from_secs(5);
/// How long the desktop may take to show a new monitor, and when Windows, which may leave one off
/// as it was left off before, is told to extend the desktop to it.
const ARRIVAL: Duration = Duration::from_secs(5);
const EXTEND_AFTER: Duration = Duration::from_millis(1500);
/// How long the desktop may take to be without a monitor that was taken away.
const DEPARTURE: Duration = Duration::from_secs(2);
/// How long the driver is left alone after it made no monitor.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// This process is the server, whose displays pages size: the command that sets a resolution and
/// ends has no use for a monitor that would go with it.
static SERVES: AtomicBool = AtomicBool::new(false);
/// The names of the displays of the primary's monitor and of the one beside it, for the calls the
/// state is held over.
static NAMES: Mutex<[Option<String>; 2]> = Mutex::new([None, None]);
static STATE: Mutex<State> = Mutex::new(State {
    session: None,
    failed: None,
});

struct State {
    session: Option<Session>,
    /// When the driver last made no monitor.
    failed: Option<Instant>,
}

/// The driver, open, and the monitors it made.
struct Session {
    desktop: Desktop,
    own: Own,
    second: Own,
}

/// The driver's device.
struct Device(std::fs::File);

/// The path of the driver's device interface, where the driver is installed and running.
fn interface() -> Option<String> {
    interfaces(sudovda::INTERFACE).into_iter().next()
}

/// The paths of the devices of the interface `class` that are there, of any driver.
pub(crate) fn interfaces(class: u128) -> Vec<String> {
    let class = GUID::from_u128(class);
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    let mut length = 0;
    // SAFETY: the class outlives the calls, and the list is as long as it says. One that grew in
    // between is refused rather than written past its end.
    let list = unsafe {
        if CM_Get_Device_Interface_List_SizeW(&mut length, &class, None, flags) != CR_SUCCESS {
            return Vec::new();
        }
        let mut list = vec![0u16; length as usize];
        if CM_Get_Device_Interface_ListW(&class, None, &mut list, flags) != CR_SUCCESS {
            return Vec::new();
        }
        list
    };
    let paths = list.split(|unit| *unit == 0);
    let paths = paths.filter(|path| !path.is_empty());
    paths.map(String::from_utf16_lossy).collect()
}

impl Device {
    /// Open the driver's device, where it speaks the protocol known here.
    #[expect(
        clippy::disallowed_methods,
        reason = "the path of a device, as Windows' configuration manager gives it"
    )]
    fn open() -> Result<Self, String> {
        let path = interface().ok_or("the driver is not installed")?;
        let device = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .open(path)
            .map(Self)
            .map_err(|error| format!("the driver's device could not be opened: {error}"))?;
        let protocol = device.ask(request::PROTOCOL, &[])?;
        if !sudovda::speaks_protocol(&protocol) {
            return Err(format!("the driver's protocol is another: {protocol:?}"));
        }
        Ok(device)
    }

    /// Send the driver a request and wait for its answer, no longer than [`ANSWER`].
    fn ask(&self, code: u32, input: &[u8]) -> Result<Vec<u8>, String> {
        let said = |error: windows::core::Error| format!("request {code:#x}: {error}");
        let handle = HANDLE(self.0.as_raw_handle());
        // Numbers of four bytes, as the driver reads and writes them.
        let mut answer = [0u32; 8];
        let mut length = 0;
        // SAFETY: the event, the buffers, and the state of the request stay where they are until
        // the request has ended: one that takes too long is canceled and its end waited for.
        unsafe {
            let event = Owned::new(CreateEventW(None, true, false, None).map_err(said)?);
            let mut state = OVERLAPPED {
                hEvent: *event,
                ..Default::default()
            };
            let started = DeviceIoControl(
                handle,
                code,
                (!input.is_empty()).then(|| input.as_ptr().cast::<c_void>()),
                input.len() as u32,
                Some(answer.as_mut_ptr().cast()),
                size_of_val(&answer) as u32,
                None,
                Some(&mut state),
            );
            match started {
                Err(error) if error.code() != ERROR_IO_PENDING.to_hresult() => {
                    return Err(said(error));
                }
                _ => {}
            }
            let wait = ANSWER.as_millis() as u32;
            if let Err(error) = GetOverlappedResultEx(handle, &state, &mut length, wait, false) {
                let _ = CancelIoEx(handle, Some(&state));
                let _ = GetOverlappedResult(handle, &state, &mut length, true);
                return Err(said(error));
            }
        }
        let bytes = answer.iter().flat_map(|number| number.to_le_bytes());
        Ok(bytes.take(length as usize).collect())
    }

    /// Take the monitor of a slot away; the driver says so where it has none.
    fn remove(&self, slot: Slot) -> Result<(), String> {
        self.ask(request::REMOVE, &slot.identifier()).map(drop)
    }
}

/// A slot as this process holds it: a mutex of the slot's name, which Windows takes away with the
/// last process that has it open. `None` where another program has it.
fn hold(slot: Slot) -> Option<Owned<HANDLE>> {
    let name = HSTRING::from(format!("Global\\Selkies virtual monitor {}", slot.0));
    // SAFETY: the name outlives the call, and the handle is closed once by its owner. The error is
    // read before anything else can set it.
    unsafe {
        let mutex = Owned::new(CreateMutexW(None, false, &name).ok()?);
        (GetLastError() != ERROR_ALREADY_EXISTS).then_some(mutex)
    }
}

/// The driver and Windows' desktop.
struct Desktop {
    device: Arc<Device>,
    held: Vec<(Slot, Owned<HANDLE>)>,
    /// Ends the thread that calls the driver as it goes.
    _calls: mpsc::Sender<()>,
}

// SAFETY: the handles of mutexes are the process's, good on every thread.
unsafe impl Send for Desktop {}

impl Desktop {
    /// Open the driver and call it for as long as this value lives.
    fn open() -> Result<Self, String> {
        let device = Arc::new(Device::open()?);
        let watchdog = device.ask(request::WATCHDOG, &[])?;
        let (calls, ended) = mpsc::channel();
        if let Some(every) = sudovda::ping_every(&watchdog) {
            let device = device.clone();
            std::thread::Builder::new()
                .name("sudovda-ping".into())
                .spawn(move || {
                    while ended.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Timeout) {
                        if let Err(error) = device.ask(request::PING, &[]) {
                            debug!(target: "display", "The virtual display driver was not reached: {error}");
                        }
                    }
                })
                .map_err(|error| error.to_string())?;
        }
        Ok(Self {
            device,
            held: Vec::new(),
            _calls: calls,
        })
    }
}

impl Host for Desktop {
    fn claim(&mut self) -> Result<Slot, String> {
        let free = (0..SLOTS)
            .map(Slot)
            .find_map(|slot| hold(slot).map(|held| (slot, held)));
        let (slot, held) = free.ok_or("every virtual monitor is another server's")?;
        // The driver would answer with the one that is there, whatever its size.
        let _ = self.device.remove(slot);
        self.held.push((slot, held));
        Ok(slot)
    }

    fn remove(&mut self, slot: Slot) {
        if let Err(error) = self.device.remove(slot) {
            debug!(target: "display", "Virtual monitor {} was gone already: {error}", slot.0);
        }
        self.held.retain(|(held, _)| *held != slot);
    }

    fn settle(&mut self, gone: &str) {
        let start = Instant::now();
        while win32_display::current_mode(gone).is_some() && start.elapsed() < DEPARTURE {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn add(&mut self, slot: Slot, mode: Mode) -> Result<String, String> {
        let answer = self
            .device
            .ask(request::ADD, &sudovda::add_request(slot, mode))?;
        let target = sudovda::added(&answer).ok_or("the driver's answer is too short")?;
        arrived(target).ok_or_else(|| "Windows did not show the new monitor".to_string())
    }

    fn size(&self, name: &str) -> Option<(u32, u32)> {
        let shown = win32_display::current_mode(name)?;
        Some((
            u32::try_from(shown.width).ok()?,
            u32::try_from(shown.height).ok()?,
        ))
    }

    fn set(&mut self, name: &str, mode: Mode) -> bool {
        let (width, height) = (mode.width.cast_signed(), mode.height.cast_signed());
        let rate = Some(f64::from(mode.rate));
        win32_display::set_mode_transient(name, width, height, rate, None, None)
    }

    fn promote(&mut self, name: &str, over_own: bool) -> Result<(), String> {
        win32_display::make_primary(name, !over_own)
    }
}

/// Wait for the display of a new monitor.
fn arrived(target: Target) -> Option<String> {
    let start = Instant::now();
    let mut extended = false;
    while start.elapsed() < ARRIVAL {
        if let Some(name) = selkies_display_agent::win::display_of(target.adapter, target.id)
            && win32_display::current_mode(&name).is_some()
        {
            return Some(name);
        }
        if !extended && start.elapsed() >= EXTEND_AFTER {
            extended = true;
            if let Err(error) = selkies_display_agent::win::extend_topology() {
                debug!(target: "display", "The desktop was not extended to the new monitor: {error}");
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// As the server starts: take away what a server that crashed left with a driver whose watchdog
/// does not, and size the primary display from now on ([`fit_primary`]).
pub fn serve() {
    SERVES.store(true, Ordering::Relaxed);
    if let Ok(device) = Device::open() {
        for slot in (0..SLOTS).map(Slot) {
            if let Some(_held) = hold(slot)
                && device.remove(slot).is_ok()
            {
                info!(target: "display", "Removed virtual monitor {} of a server that is gone.", slot.0);
            }
        }
    }
}

/// Whether the primary display is a monitor of the driver's making for as long as clients stream:
/// the driver is there, and did not fail just now.
pub fn available() -> bool {
    if !SERVES.load(Ordering::Relaxed) {
        return false;
    }
    let state = STATE.lock();
    let rests = state.failed.is_some_and(|at| at.elapsed() < RETRY_AFTER);
    drop(state);
    !rests && interface().is_some()
}

/// Whether the display `name` is a monitor made for this server.
pub fn owns(name: &str) -> bool {
    let named = |own: &Option<String>| own.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(name));
    NAMES.lock().iter().any(named)
}

/// How many monitors made for this server are not among the displays `shown`, with a driver there
/// to make them again. It takes them away where nobody called it for some seconds, as while this
/// process stood still.
pub fn missing(shown: &[&str]) -> usize {
    let gone = |own: &&String| !shown.iter().any(|name| own.eq_ignore_ascii_case(name));
    let missing = NAMES.lock().iter().flatten().filter(gone).count();
    if missing > 0 && available() {
        missing
    } else {
        0
    }
}

/// Whether there is a monitor made to be the primary display.
pub fn has_primary() -> bool {
    let [own, _] = &*NAMES.lock();
    own.is_some()
}

/// Whether the display `name` is the one made to be the primary.
pub fn owns_as_primary(name: &str) -> bool {
    let [own, _] = &*NAMES.lock();
    own.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(name))
}

/// Have the primary display be a monitor of `width` by `height`, for a page of that size; the size
/// it has. `None` where the driver is not there or makes none, and the displays are as they were.
pub fn fit_primary(width: i32, height: i32, fps: Option<f64>) -> Option<(i32, i32)> {
    let mode = Mode::of_page(width, height, fps)?;
    if !available() {
        return None;
    }
    // Before the state, as a change of the displays that comes to ask for a size has it already.
    let _turn = win32_display::KEEPER.lock();
    let mut state = STATE.lock();
    let mut session = match state.session.take() {
        Some(session) => Ok(session),
        None => Desktop::open().map(|desktop| Session {
            desktop,
            own: Own::default(),
            second: Own::beside(),
        }),
    };
    let [before, _] = NAMES.lock().clone();
    let size = session
        .as_mut()
        .map_err(|error| error.clone())
        .and_then(|session| session.own.fit(&mut session.desktop, mode));
    match size {
        Ok((width, height)) => {
            state.failed = None;
            state.session = session.ok();
            let name = state.session.as_ref().and_then(|s| s.own.name());
            if name != before.as_deref() {
                info!(target: "display", "Made a virtual monitor of {width}x{height} the primary display for the page.");
                NAMES.lock()[0] = name.map(str::to_string);
                win32_display::announce_change();
            }
            Some((width.cast_signed(), height.cast_signed()))
        }
        Err(error) => {
            // The device goes with the session, for one that was restarted.
            state.failed = Some(Instant::now());
            if let Ok(mut session) = session {
                session.second.remove(&mut session.desktop);
            }
            *NAMES.lock() = [None, None];
            warn!(target: "display", "SudoVDA made no monitor of {width}x{height}; the displays stay as they are: {error}");
            None
        }
    }
}

/// Have a monitor of `width` by `height` beside the primary's, for a second page of that size.
/// Whether a new one came, which takes a driver that made the primary's. The layout says where it is
/// to be.
pub fn fit_second(width: i32, height: i32, fps: Option<f64>) -> bool {
    let Some(mode) = Mode::of_page(width, height, fps) else {
        return false;
    };
    // Before the state, as in `fit_primary`.
    let _turn = win32_display::KEEPER.lock();
    let mut state = STATE.lock();
    let Some(session) = state.session.as_mut() else {
        return false;
    };
    let made = session.second.fit(&mut session.desktop, mode);
    let name = session.second.name().map(str::to_string);
    let new = std::mem::replace(&mut NAMES.lock()[1], name.clone()) != name;
    match made {
        Ok((width, height)) => {
            if new {
                info!(target: "display", "Made a virtual monitor of {width}x{height} for the second display.");
                win32_display::announce_change();
            }
            new
        }
        Err(error) => {
            warn!(target: "display", "SudoVDA made no second monitor of {width}x{height}: {error}");
            false
        }
    }
}

/// Take the second page's monitor away; whether it had one.
pub fn remove_second() -> bool {
    let _turn = win32_display::KEEPER.lock();
    let mut state = STATE.lock();
    let Some(session) = state.session.as_mut() else {
        return false;
    };
    if session.second.name().is_none() {
        return false;
    }
    session.second.remove(&mut session.desktop);
    NAMES.lock()[1] = None;
    info!(target: "display", "Removed the second display's virtual monitor.");
    win32_display::announce_change();
    true
}

/// Take the monitors away, with no client left.
pub fn remove() {
    let session = STATE.lock().session.take();
    if let Some(mut session) = session {
        session.second.remove(&mut session.desktop);
        session.own.remove(&mut session.desktop);
        info!(target: "display", "Removed the page's virtual monitor.");
    }
    *NAMES.lock() = [None, None];
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the driver no call has an effect, and the state that says so is not an error.
    #[test]
    fn a_host_without_the_driver_is_left_as_it_is() {
        if interface().is_some() {
            return;
        }
        serve();
        assert!(!available() && !owns(""));
        assert_eq!(fit_primary(1366, 1024, Some(60.0)), None);
        assert!(!fit_second(1366, 1024, Some(60.0)));
        assert!(!remove_second());
        assert!(Device::open().is_err_and(|e| e.contains("not installed")));
        remove();
    }

    #[test]
    fn a_slot_is_one_programs_until_it_lets_go() {
        // One no server takes.
        let slot = Slot(200);
        let held = hold(slot);
        assert!(held.is_some());
        assert!(hold(slot).is_none());
        drop(held);
        assert!(hold(slot).is_some());
    }

    /// The whole life of a monitor, on a host that has the driver.
    #[test]
    #[ignore = "requires SudoVDA installed and an interactive desktop; changes the primary display"]
    fn a_monitor_follows_the_page_and_goes() {
        assert!(interface().is_some(), "SudoVDA is installed");
        crate::http::testing::ensure_settings();
        serve();
        let primary = || {
            let outputs = win32_display::outputs();
            outputs.into_iter().find(|o| o.primary).unwrap()
        };
        let before = primary();
        assert_eq!(fit_primary(1366, 1024, Some(60.0)), Some((1366, 1024)));
        let first = primary();
        assert!(owns(&first.name) && (first.width, first.height) == (1366, 1024));
        std::thread::sleep(Duration::from_secs(8));
        assert_eq!(primary(), first, "past the watchdog's time");
        assert_eq!(fit_primary(1500, 844, Some(60.0)), Some((1500, 844)));
        let second = primary();
        assert!(owns(&second.name) && (second.width, second.height) == (1500, 844));
        assert!(fit_second(1024, 768, Some(60.0)));
        let beside = || {
            let outputs = win32_display::outputs();
            let ours = |o: &win32_display::Output| owns(&o.name) && !owns_as_primary(&o.name);
            outputs.into_iter().find(ours)
        };
        let made = beside().expect("a monitor beside the primary's");
        assert!(!made.primary && (made.width, made.height) == (1024, 768));
        assert_eq!(primary(), second, "the primary stays as it was");
        assert!(remove_second());
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(win32_display::current_mode(&made.name), None);
        assert_eq!(primary(), second);
        win32_display::restore_virtual_primary();
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(primary().name, before.name);
        assert_eq!(win32_display::current_mode(&second.name), None);
    }
}
