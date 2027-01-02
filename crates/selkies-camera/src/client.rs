/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The server's end: makes the camera, and serves its pictures to the library.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::warn;
use selkies_winsec::acl;
use selkies_winsec::pipe::{Connection, Listener};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, E_UNEXPECTED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError,
    HANDLE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAttributes, IMFVirtualCamera, MFVirtualCameraAccess,
    MFVirtualCameraAccess_CurrentUser, MFVirtualCameraLifetime, MFVirtualCameraLifetime_Session,
    MFVirtualCameraType, MFVirtualCameraType_SoftwareCameraSource,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, IsWow64Process2};
use windows::core::{BOOL, Error, GUID, HRESULT, HSTRING, PCWSTR, Result, s, w};

use crate::library::{Library, Out, function, made, system};
use crate::picture::Size;
use crate::{CLASS_KEY, CLASS_TEXT, source, wire};

/// How long the thread waits at most before it looks whether the camera is still wanted.
const LOOK: Duration = Duration::from_millis(250);
/// The longest the library may take to read one picture.
const PATIENCE: Duration = Duration::from_secs(2);
/// The longest a caller waits for Windows to make the camera, a question to the user included. What
/// Windows is asked cannot be broken off: until it answers, the thread, the pipes, and the lock of
/// the camera stay, and then the camera is taken out again at once.
const START: Duration = Duration::from_secs(60);
/// How old a picture may be that somebody who just came is shown. An older one is from a page that
/// stopped, and the library has black of its own.
const FRESH: Duration = Duration::from_secs(1);

/// Why this host has no camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// Windows 10, an edition without the media features, or a processor other than x64, whose
    /// service loads no library for x64.
    Windows,
    /// The installer's choice was left out, or the server was started without the installer.
    Library,
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Missing::Windows => {
                "a camera for applications takes Windows 11 on x64 with its media features"
            }
            Missing::Library => {
                "the camera is not installed: it is a choice of its own in Selkies' installer"
            }
        })
    }
}

type Supported = unsafe extern "system" fn(MFVirtualCameraType, *mut BOOL) -> HRESULT;
type Make = unsafe extern "system" fn(
    MFVirtualCameraType,
    MFVirtualCameraLifetime,
    MFVirtualCameraAccess,
    PCWSTR,
    PCWSTR,
    *const GUID,
    u32,
    Out,
) -> HRESULT;

/// Whether Windows itself runs on x64, and not this program alone on another processor.
fn is_x64() -> bool {
    let (mut process, mut native) = (IMAGE_FILE_MACHINE(0), IMAGE_FILE_MACHINE(0));
    // SAFETY: the calls ask about this process and write the two.
    let asked = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) };
    asked.is_ok() && native == IMAGE_FILE_MACHINE_AMD64
}

/// The function that makes a camera, where this Windows has it.
fn maker() -> Option<Make> {
    if !is_x64() {
        return None;
    }
    let library = system(w!("mfsensorgroup.dll")).ok()?;
    let mut supported = BOOL(0);
    // SAFETY: the types have the signatures of mfvirtualcamera.h, and the call writes the one answer.
    unsafe {
        let ask = function::<Supported>(library, s!("MFIsVirtualCameraTypeSupported")).ok()?;
        ask(MFVirtualCameraType_SoftwareCameraSource, &mut supported)
            .ok()
            .ok()?;
        let make = function::<Make>(library, s!("MFCreateVirtualCamera")).ok()?;
        supported.as_bool().then_some(make)
    }
}

/// Whether the installer registered the library.
fn registered() -> bool {
    let mut path = [0u16; 1024];
    let mut bytes = size_of_val(&path) as u32;
    // SAFETY: the call writes text into the buffer, whose length in bytes it is told.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(CLASS_KEY),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(path.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    let end = path.iter().position(|unit| *unit == 0).unwrap_or(0);
    read == ERROR_SUCCESS && std::path::Path::new(&String::from_utf16_lossy(&path[..end])).is_file()
}

/// Whether this host can have the camera.
///
/// # Errors
/// What it lacks.
pub fn available() -> std::result::Result<(), Missing> {
    if maker().is_none() || Library::get().is_err() {
        Err(Missing::Windows)
    } else if !registered() {
        Err(Missing::Library)
    } else {
        Ok(())
    }
}

/// The picture to be sent next.
#[derive(Default)]
struct Latest {
    number: u64,
    /// When it came.
    at: Option<Instant>,
    /// A whole message, the room for its header included.
    message: Vec<u8>,
}

pub(crate) struct Shared {
    size: Size,
    latest: Mutex<Latest>,
    changed: Condvar,
    stop: AtomicBool,
    /// How many are sent the pictures.
    readers: AtomicUsize,
    /// Whether the log says that a library of another camera came.
    refused: AtomicBool,
}

impl Shared {
    /// Stop serving.
    fn end(&self) {
        self.stop.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    fn latest(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Show `picture`, NV12 of the camera's size; one of another length is passed over.
    pub(crate) fn publish(&self, picture: &[u8]) {
        let size = self.size;
        if picture.len() != size.bytes() {
            return;
        }
        let mut latest = self.latest();
        latest.number += 1;
        latest.at = Some(Instant::now());
        let number = latest.number;
        latest.message.resize(wire::HEADER + size.bytes(), 0);
        wire::write_header(&mut latest.message, size, number);
        latest.message[wire::HEADER..].copy_from_slice(picture);
        drop(latest);
        self.changed.notify_all();
    }

    /// Send each new picture to `library` until it is gone or the camera is, where it says that it
    /// is the library of the camera `link`.
    fn send(&self, library: &Connection, link: &str) {
        let mut said = [0; wire::HELLO];
        let Ok(length) = library.read(&mut said, Instant::now() + PATIENCE) else {
            return;
        };
        if !wire::is_from(&said[..length], link) {
            if length > 0 && !self.refused.swap(true, Ordering::Relaxed) {
                warn!(target: "webcam", "A camera that is not this server's asked for pictures and gets none");
            }
            return;
        }
        let mut sent = {
            let latest = self.latest();
            let fresh = latest.at.is_some_and(|at| at.elapsed() < FRESH);
            if fresh { 0 } else { latest.number }
        };
        let mut message = Vec::new();
        self.readers.fetch_add(1, Ordering::AcqRel);
        while !self.stop.load(Ordering::Acquire) {
            {
                let mut latest = self.latest();
                if latest.number == sent {
                    latest = self
                        .changed
                        .wait_timeout(latest, LOOK)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                if latest.number == sent {
                    drop(latest);
                    // Without a picture to write, nothing else tells that the library is gone.
                    if library.is_open() {
                        continue;
                    }
                    break;
                }
                sent = latest.number;
                message.clone_from(&latest.message);
            }
            if library.write(&message, Instant::now() + PATIENCE).is_err() {
                break;
            }
        }
        self.readers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `digits` random hexadecimal ones.
fn random(digits: usize) -> std::io::Result<String> {
    let mut bytes = vec![0; digits / 2];
    // SAFETY: the call fills the buffer.
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(std::io::Error::other)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Pictures served over pipes to the library of one camera.
pub struct Feed {
    pub(crate) shared: Arc<Shared>,
    name: String,
    listeners: Vec<Listener>,
}

impl Feed {
    /// Pipes for pictures of `size` that the account `reader` and SYSTEM may open.
    ///
    /// # Errors
    /// What the system says.
    pub fn new(size: Size, reader: &str) -> std::io::Result<Feed> {
        let name = random(wire::NAME)?;
        let listen = |number| {
            let path = wire::pipe_path(&name, number).ok_or(std::io::ErrorKind::InvalidInput)?;
            Listener::bind(&path, reader)
        };
        let listeners = (0..wire::PIPES)
            .map(listen)
            .collect::<std::io::Result<_>>()?;
        let shared = Arc::new(Shared {
            size,
            latest: Mutex::default(),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            readers: AtomicUsize::new(0),
            refused: AtomicBool::new(false),
        });
        Ok(Feed {
            shared,
            name,
            listeners,
        })
    }

    /// Tell the library where this is, in the attributes of a camera.
    ///
    /// # Errors
    /// What the system says.
    pub fn describe(&self, camera: &IMFAttributes) -> Result<()> {
        let me = acl::current_user().map_err(|_| Error::from(E_ACCESSDENIED))?;
        // SAFETY: calls on the system's object with constant keys, which copy the text.
        unsafe {
            camera.SetUINT32(&GUID::from_u128(wire::VERSION_KEY), wire::VERSION)?;
            camera.SetUINT64(
                &GUID::from_u128(wire::SIZE_KEY),
                wire::pack(self.shared.size),
            )?;
            let name = HSTRING::from(&self.name);
            camera.SetString(&GUID::from_u128(wire::PIPE_KEY), &name)?;
            camera.SetString(&GUID::from_u128(wire::OWNER_KEY), &HSTRING::from(me))
        }
    }

    /// Serve the library of the camera `link` on every pipe, one connection after the other on each,
    /// until the camera is to stop. One that came before the link was known has waited on its pipe.
    fn serve(&self, link: &str) {
        thread::scope(|scope| {
            for listener in &self.listeners {
                scope.spawn(|| self.serve_on(listener, link));
            }
        });
    }

    fn serve_on(&self, listener: &Listener, link: &str) {
        while !self.shared.stop.load(Ordering::Acquire) {
            let by = Instant::now() + LOOK;
            let served = listener.serve_one_until(by, |library| self.shared.send(library, link));
            if served.is_err() {
                thread::sleep(LOOK);
            }
        }
    }
}

/// The right to the user's one camera: a second server of the same user would change it under the
/// first, and take it from both as it ends.
struct Only(HANDLE);

/// Whether this process has the right, for a camera that is up or that Windows was asked for.
static HELD: AtomicBool = AtomicBool::new(false);

impl Only {
    fn new() -> std::result::Result<Only, String> {
        // SAFETY: the calls make a handle that is this value's to close, and ask what became of it.
        unsafe {
            let held = CreateMutexW(None, false, w!(r"Local\selkies-camera"));
            let there = GetLastError() == ERROR_ALREADY_EXISTS;
            let held = held.map_err(|e| format!("the lock of the camera: {e}"))?;
            if there {
                let _ = CloseHandle(held);
                return Err(if HELD.load(Ordering::Acquire) {
                    "Windows has not answered yet for the camera it was asked for before"
                } else {
                    "another Selkies server of this user has the camera"
                }
                .to_string());
            }
            HELD.store(true, Ordering::Release);
            Ok(Only(held))
        }
    }
}

impl Drop for Only {
    fn drop(&mut self) {
        HELD.store(false, Ordering::Release);
        // SAFETY: this value's own handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a handle of the process, which any of its threads may close.
unsafe impl Send for Only {}

/// Keeps a camera served, and stops it with this value wherever that ends.
struct Hold(Arc<Shared>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// A camera applications of this user find beside the others, for as long as this value lives.
pub struct Camera {
    hold: Hold,
    thread: Option<JoinHandle<()>>,
}

impl Camera {
    /// Make the camera `name` with pictures of `size`. It takes a moment, and longer where Windows
    /// asks the user first.
    ///
    /// # Errors
    /// Why there is none, for the log.
    pub fn start(name: &str, size: Size) -> std::result::Result<Camera, String> {
        available().map_err(|missing| missing.to_string())?;
        let make = maker().ok_or_else(|| Missing::Windows.to_string())?;
        let only = Only::new()?;
        let name = HSTRING::from(name);
        Self::over(size, acl::LOCAL_SERVICE.to_string(), START, move |feed| {
            // SAFETY: the calls read the text and write the object, which is then called alone.
            let camera: IMFVirtualCamera = unsafe {
                made(|out| {
                    make(
                        MFVirtualCameraType_SoftwareCameraSource,
                        MFVirtualCameraLifetime_Session,
                        MFVirtualCameraAccess_CurrentUser,
                        PCWSTR(name.as_ptr()),
                        PCWSTR(HSTRING::from(CLASS_TEXT).as_ptr()),
                        std::ptr::null(),
                        0,
                        out,
                    )
                })?
            };
            let camera = Registered(camera, only);
            feed.describe(&camera.0)?;
            // SAFETY: as above.
            unsafe { camera.0.Start(None::<&IMFAsyncCallback>)? };
            // Windows gives the link as it starts the camera, and to the library before it is back here
            let link = source::link(&camera.0).filter(|link| wire::is_link(link));
            let link = link.ok_or_else(|| Error::new(E_UNEXPECTED, "it has no link"))?;
            Ok((camera, link))
        })
    }

    /// A camera whose pictures `reader` gets, and which `make` makes known on the camera's own
    /// thread. It returns what is dropped at the end, and the link by which the camera's library is
    /// known; until then a library that comes waits. The caller waits for `limit` at most.
    pub(crate) fn over<T>(
        size: Size,
        reader: String,
        limit: Duration,
        make: impl FnOnce(&Feed) -> Result<(T, String)> + Send + 'static,
    ) -> std::result::Result<Camera, String> {
        let (tell, told) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("selkies-webcam".into())
            .spawn(move || {
                // SAFETY: the thread's own apartment, which ends with it.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let started = Feed::new(size, &reader)
                    .map_err(|e| format!("the pipe to the camera: {e}"))
                    .and_then(|feed| match make(&feed) {
                        Ok((made, link)) => Ok((made, link, feed)),
                        Err(error) => Err(refusal(&error)),
                    });
                match started {
                    Ok((made, link, feed)) => {
                        // Where nobody waits any more, what is sent goes, and stops the camera
                        let _ = tell.send(Ok(Hold(feed.shared.clone())));
                        drop(tell);
                        feed.serve(&link);
                        drop(made);
                    }
                    Err(error) => {
                        let _ = tell.send(Err(error));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let hold = told
            .recv_timeout(limit)
            .map_err(|_| "Windows did not make the camera in time".to_string())??;
        Ok(Camera {
            hold,
            thread: Some(thread),
        })
    }

    /// Show `picture`, NV12 of the camera's size; one of another length is passed over.
    pub fn publish(&self, picture: &[u8]) {
        self.hold.0.publish(picture);
    }

    /// Whether an application has the camera open.
    pub fn is_read(&self) -> bool {
        self.hold.0.readers.load(Ordering::Acquire) > 0
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.hold.0.end();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A camera Windows knows of, taken out again with this value.
struct Registered(IMFVirtualCamera, #[expect(dead_code, reason = "held")] Only);

impl Drop for Registered {
    fn drop(&mut self) {
        // SAFETY: calls on this value's own object.
        unsafe {
            let _ = self.0.Remove();
            let _ = self.0.Shutdown();
        }
    }
}

/// Why Windows made no camera, as an operator can act on it.
fn refusal(error: &Error) -> String {
    if error.code() == E_ACCESSDENIED {
        "Windows refuses the camera: let desktop apps use the camera in its settings, under \
         Privacy & security, Camera"
            .to_string()
    } else {
        format!("Windows made no camera: {error}")
    }
}
