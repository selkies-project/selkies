/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The helper's process, which the service starts beside a server, as SYSTEM and in its session.
//!
//! It makes the pipe, waits for that server, and does what [`Guard`] lets through on [`Machine`],
//! one request after the other on the one thread that is attached to the desktop with the input. A
//! thread for each monitor shown paints it (`pixelflux::windows::secure`). Everything here is over
//! once the server or the service is: the keys that are down are released, and the process ends.
//!
//! Its standard input is the service's, and so is the pipe whose handle it inherits by number. It
//! writes [`PRESS`] there for Ctrl+Alt+Del at the console, which only the service reaches, and reads
//! a byte back, 0 or the [`Refusal`]. In a Remote Desktop session it presses that itself. That pipe is
//! not its standard output, which leads nowhere, since a line that anything here printed would be
//! requests. The end of its input ends it.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use pixelflux::windows::secure::{Order, Painter};
use selkies_winsec::acl::{Descriptor, SYSTEM, current_user, process_user};
use selkies_winsec::pipe::{Connection, Listener};
use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

use super::guard::{Desk, Guard};
use super::wire::{Monitor, Place, REQUEST, Refusal, Shared, greeting};
use crate::commands::service::{note_warning, press_attention};
use crate::input::windows_link::{
    follow_to_secure_desktop, follow_to_secure_desktop_after, foreground_layout,
    prepare_input_thread, send_input,
};
use crate::input::windows_queue::Event;

/// How soon what is held or shown ends after the input moved.
const TURN: Duration = Duration::from_millis(50);
/// How often a connection nothing depends on is looked after.
const IDLE: Duration = Duration::from_millis(500);
/// How long a client has to take an answer.
const TAKE: Duration = Duration::from_secs(1);
/// What the helper writes to the service to have Ctrl+Alt+Del pressed, and the one thing it writes.
pub const PRESS: u8 = 1;
/// How long the service has to do so.
const PRESSED: Duration = Duration::from_secs(3);
/// How long the helper has to end in order once its input ended.
const ORDERLY: Duration = Duration::from_secs(1);

/// The service closed this process's input.
static LEAVING: AtomicBool = AtomicBool::new(false);

/// Windows, as the helper of one server acts on it.
pub(super) struct Machine {
    server: OwnedHandle,
    /// The session of the server and of this process.
    session: u32,
    /// The list of the shared memory: SYSTEM alone, since the server's handles are made for it.
    list: Descriptor,
    shown: HashMap<u32, Painter>,
    /// Where the service is asked.
    service: File,
    /// What it answers.
    answers: Receiver<u8>,
}

#[cfg(test)]
impl Machine {
    /// The machine of a server that is this process, which has no service.
    pub(super) fn of_this_process() -> Self {
        // SAFETY: this process, by its number.
        let server = unsafe {
            let this = OpenProcess(PROCESS_DUP_HANDLE, false, std::process::id()).unwrap();
            OwnedHandle::from_raw_handle(this.0)
        };
        Self {
            server,
            // The service is the one to ask, and there is none: a test presses nothing.
            // SAFETY: takes nothing and returns a plain number.
            session: unsafe { WTSGetActiveConsoleSessionId() },
            list: Descriptor::parse(&format!("D:P(A;;GA;;;{SYSTEM})")).unwrap(),
            shown: HashMap::new(),
            service: File::options().write(true).open("NUL").unwrap(),
            answers: channel().1,
        }
    }
}

/// The half of a handle that is ever used.
fn low(handle: isize) -> Result<u32, String> {
    u32::try_from(handle).map_err(|_| "a handle is out of range".to_string())
}

impl Machine {
    fn paint(&mut self, number: u32, monitor: Monitor) -> Result<Option<Shared>, String> {
        // `wire` holds each to more than zero.
        let order = Order {
            x: monitor.x,
            y: monitor.y,
            width: monitor.width.cast_unsigned(),
            height: monitor.height.cast_unsigned(),
            output_width: monitor.output_width.cast_unsigned(),
            output_height: monitor.output_height.cast_unsigned(),
            pointer: monitor.pointer,
        };
        let list = self.list.attributes();
        let started = Painter::start(order, &list, follow_to_secure_desktop, |why| {
            note_warning(&format!("The secure desktop is not shown: {why}"));
        })?;
        let Some(painter) = started else {
            return Ok(None);
        };
        let handles = painter.hand_to(HANDLE(self.server.as_raw_handle()))?;
        self.shown.insert(number, painter);
        Ok(Some(Shared {
            memory: low(handles.memory)?,
            wanted: low(handles.wanted)?,
            ready: low(handles.ready)?,
        }))
    }
}

impl Desk for Machine {
    fn look(&mut self, held: &[Event]) -> (Place, u64) {
        let mut held = Some(held).filter(|held| !held.is_empty());
        let mut release = || {
            if let Some(held) = held.take() {
                send_input(held);
            }
        };
        if follow_to_secure_desktop_after(&mut release) {
            (Place::Secure, foreground_layout().0 as u64)
        } else {
            // The thread did not leave where the input is on a desktop it may not follow to.
            release();
            (Place::User, 0)
        }
    }

    fn send(&mut self, events: &[Event]) -> usize {
        send_input(events).0
    }

    fn show(&mut self, number: u32, monitor: Monitor) -> Result<Shared, Refusal> {
        match self.paint(number, monitor) {
            Ok(Some(shared)) => Ok(shared),
            Ok(None) => Err(Refusal::Monitor),
            Err(why) => {
                note_warning(&format!("The secure desktop is not shown: {why}"));
                self.shown.remove(&number);
                Err(Refusal::Failed)
            }
        }
    }

    fn hide(&mut self, number: u32) {
        self.shown.remove(&number);
    }

    fn attention(&mut self) -> Result<(), Refusal> {
        // SAFETY: takes nothing and returns a plain number.
        if unsafe { WTSGetActiveConsoleSessionId() } != self.session {
            return press_attention(self.session);
        }
        // An answer that came too late for the one before is not this one's.
        while self.answers.try_recv().is_ok() {}
        self.service
            .write_all(&[PRESS])
            .map_err(|_| Refusal::Failed)?;
        match self.answers.recv_timeout(PRESSED) {
            Ok(0) => Ok(()),
            Ok(said) if said == Refusal::Policy as u8 => Err(Refusal::Policy),
            _ => Err(Refusal::Failed),
        }
    }
}

/// Whether the process behind `process` runs.
fn runs(process: &OwnedHandle) -> bool {
    // SAFETY: the handle is open.
    unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 0) == WAIT_TIMEOUT }
}

/// Serve the client at the other end of `pipe` until it goes, says what no server says, or this
/// process is to end. `machine` comes back for the next one.
pub(super) fn serve(pipe: &Connection, machine: Machine) -> Machine {
    let mut guard = Guard::new(machine);
    if pipe.write(&greeting(), Instant::now() + TAKE).is_ok() {
        let mut message = [0; REQUEST];
        while !LEAVING.load(Ordering::Relaxed) {
            let tick = if guard.busy() { TURN } else { IDLE };
            let length = match pipe.read(&mut message, Instant::now() + tick) {
                Ok(0) => break,
                Ok(length) => length,
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    if guard.busy() {
                        guard.look();
                    }
                    continue;
                }
                Err(_) => break,
            };
            let Some(reply) = guard.serve(&message[..length], Instant::now()) else {
                note_warning(
                    "The server sent the secure-desktop helper a message it may not send.",
                );
                break;
            };
            if pipe.write(&reply.write(), Instant::now() + TAKE).is_err() {
                break;
            }
        }
    }
    guard.end()
}

/// Hand on what the service answers, until it closes this process's input, which ends the process
/// however long its pipe waits.
fn listen() -> Receiver<u8> {
    let (sender, answers) = channel();
    std::thread::spawn(move || {
        let mut said = [0];
        while io::stdin().read_exact(&mut said).is_ok() {
            let _ = sender.send(said[0]);
        }
        LEAVING.store(true, Ordering::Relaxed);
        std::thread::sleep(ORDERLY);
        std::process::exit(0);
    });
    answers
}

/// The write end of the service's pipe, from the number of its handle.
fn service_pipe(handle: usize) -> Result<File, String> {
    let handle = HANDLE(handle as *mut std::ffi::c_void);
    // SAFETY: the call reads what kind of object a handle has, and refuses a number that is none.
    if handle.is_invalid() || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return Err("the service's pipe is missing".into());
    }
    // SAFETY: the service had this process inherit the handle for this one use of it.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// Be the helper of the server whose process is `server`, until that or the service ends. The
/// service is asked through the pipe whose handle is `asks`.
///
/// # Errors
/// This is no process of the service's, the server is gone, or the pipe cannot be made.
pub fn run(server: u32, asks: usize) -> Result<(), String> {
    if current_user().map_err(|error| error.to_string())? != SYSTEM {
        return Err("only the service starts this".into());
    }
    let service = service_pipe(asks)?;
    prepare_input_thread();
    let rights = PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    let mut session = 0;
    // SAFETY: the process is opened by its number, which the service keeps from another's use by
    // holding it open, and the handle is this function's.
    let process = unsafe {
        ProcessIdToSessionId(server, &mut session)
            .and_then(|()| OpenProcess(rights, false, server))
            .map(|process| OwnedHandle::from_raw_handle(process.0))
    }
    .map_err(|error| format!("the server is gone: {error}"))?;
    let user = process_user(HANDLE(process.as_raw_handle()))
        .map_err(|error| format!("the server's user is unknown: {error}"))?;
    let list = Descriptor::parse(&format!("O:{SYSTEM}D:P(A;;GA;;;{SYSTEM})"))
        .map_err(|error| format!("no access control list: {error}"))?;
    let name = super::pipe(session);
    let listener = Listener::bind(&name, &user).map_err(|error| error.to_string())?;
    let mut machine = Some(Machine {
        server: process,
        session,
        list,
        shown: HashMap::new(),
        service,
        answers: listen(),
    });
    while !LEAVING.load(Ordering::Relaxed)
        && let Some(waiting) = machine.take_if(|machine| runs(&machine.server))
    {
        let mut waiting = Some(waiting);
        listener
            .serve_one(|pipe| {
                // Another program of the same user is not the server.
                if pipe.client().ok() == Some(server) {
                    waiting = waiting.take().map(|machine| serve(pipe, machine));
                }
            })
            .map_err(|error| format!("the pipe broke: {error}"))?;
        machine = waiting;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_but_the_service_runs_a_helper() {
        if current_user().unwrap() != SYSTEM {
            let refused = run(std::process::id(), 0).unwrap_err();
            assert!(refused.contains("only the service"), "{refused}");
        }
    }
}
