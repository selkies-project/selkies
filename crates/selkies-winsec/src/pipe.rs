/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Named pipes between two accounts of one machine, each end making sure of the other.
//!
//! A pipe's name is anyone's to take while nobody has it, and a server that opens its pipe with the
//! default list lets every account read it. So a [`Listener`] makes the pipe as its first and only
//! instance, keeps it from one client to the next, and lets in SYSTEM and one account, none of them
//! from another machine and none able to make an instance of its own. [`connect`] reads who owns the
//! pipe before a byte goes out, and lets the other end learn who the caller is without acting as it.
//!
//! What is written at once is one message, read whole or refused, and every read and write has a time
//! to be done by: a client that connects and says nothing holds a listener that long and no longer.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    FILE_APPEND_DATA, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PeekNamedPipe,
    SetNamedPipeHandleState,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::HSTRING;

use crate::acl::{self, ADMINISTRATORS, Descriptor, Intruder, SYSTEM};
use crate::os_error;

/// The room for messages in the pipe's buffers. A longer one is written as the other end reads it.
pub const MESSAGE: usize = 16 * 1024;

/// What a client may do with a [`Listener`]'s pipe: read, write, and look at it. Making an instance
/// of it is the right that appending is to a file, and is left out.
const CLIENT: u32 = (FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0) & !FILE_APPEND_DATA.0;

/// How long a client sleeps before it asks again for a pipe that serves another.
const BUSY_WAIT: Duration = Duration::from_millis(50);

/// One end of a pipe, its reads and writes bounded in time.
pub struct Connection {
    pipe: File,
    event: OwnedHandle,
}

impl Connection {
    fn new(pipe: File) -> io::Result<Self> {
        // SAFETY: an unnamed event with default attributes, whose handle is this value's own.
        let event = unsafe {
            OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).map_err(os_error)?.0)
        };
        Ok(Connection { pipe, event })
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.pipe.as_raw_handle())
    }

    /// Run the operation `start` begins and wait for it until `by`, forever without one; how many
    /// bytes it moved. It is over when this returns, so what it reads into is free again.
    fn run(
        &self,
        by: Option<Instant>,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        let event = HANDLE(self.event.as_raw_handle());
        let mut state = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        match start(self.raw(), &raw mut state) {
            Err(error) if error.code() != ERROR_IO_PENDING.to_hresult() => {
                return Err(os_error(error));
            }
            _ => {}
        }
        let wait = by.map_or(INFINITE, |by| {
            let left = by.saturating_duration_since(Instant::now()).as_millis();
            u32::try_from(left).unwrap_or(INFINITE - 1)
        });
        let mut moved = 0;
        // SAFETY: the event and the pipe are this value's, and `state` outlives the operation, which
        // the last call waits out, canceled or done.
        let done = unsafe {
            let late = WaitForSingleObject(event, wait) == WAIT_TIMEOUT;
            if late {
                let _ = CancelIoEx(self.raw(), Some(&raw const state));
            }
            match GetOverlappedResult(self.raw(), &raw const state, &mut moved, true) {
                Err(error) if late && error.code() == ERROR_OPERATION_ABORTED.to_hresult() => {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                done => done,
            }
        };
        done.map_err(os_error)?;
        Ok(moved as usize)
    }

    /// Read one message into `buffer` until `by`; how long it is, 0 where the other end is gone.
    ///
    /// # Errors
    /// `TimedOut`, `InvalidData` for a message longer than `buffer`, or what the system says.
    pub fn read(&self, buffer: &mut [u8], by: Instant) -> io::Result<usize> {
        let read = self.run(Some(by), |pipe, state| {
            // SAFETY: `run` waits the operation out, and `buffer` is borrowed for as long.
            unsafe { ReadFile(pipe, Some(buffer), None, Some(state)) }
        });
        match read {
            Err(error) if error.raw_os_error() == Some(ERROR_MORE_DATA.0 as i32) => Err(
                io::Error::new(io::ErrorKind::InvalidData, "the message is too long"),
            ),
            Err(error)
                if error.kind() == io::ErrorKind::BrokenPipe
                    || [ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED]
                        .iter()
                        .any(|gone| error.raw_os_error() == Some(gone.0 as i32)) =>
            {
                Ok(0)
            }
            read => read,
        }
    }

    /// The process at the other end of a [`Listener`]'s connection, as it was when it connected.
    ///
    /// # Errors
    /// It is gone.
    pub fn client(&self) -> io::Result<u32> {
        let mut process = 0;
        // SAFETY: the pipe is this value's, and the call writes the one number.
        unsafe { GetNamedPipeClientProcessId(self.raw(), &mut process) }.map_err(os_error)?;
        Ok(process)
    }

    /// Whether the other end still has the pipe open, which a read or a write alone would tell
    /// otherwise.
    #[must_use]
    pub fn is_open(&self) -> bool {
        // SAFETY: the pipe is this value's, and the call is asked for nothing it would write.
        unsafe { PeekNamedPipe(self.raw(), None, 0, None, None, None) }.is_ok()
    }

    /// Write `message` whole until `by`.
    ///
    /// # Errors
    /// `TimedOut`, or what the system says.
    pub fn write(&self, message: &[u8], by: Instant) -> io::Result<()> {
        let written = self.run(Some(by), |pipe, state| {
            // SAFETY: `run` waits the operation out, and `message` is borrowed for as long.
            unsafe { WriteFile(pipe, Some(message), None, Some(state)) }
        })?;
        if written == message.len() {
            Ok(())
        } else {
            Err(io::ErrorKind::WriteZero.into())
        }
    }
}

/// A pipe this process serves, one client after the other.
pub struct Listener(Connection);

impl Listener {
    /// Make the pipe `name`, which SYSTEM and the account `user` (its SID) may connect to.
    ///
    /// # Errors
    /// `PermissionDenied` where another program has a pipe of that name.
    pub fn bind(name: &str, user: &str) -> io::Result<Self> {
        Self::owned(name, user, &acl::current_user()?)
    }

    /// [`Listener::bind`] for a program an administrator runs for another account: the
    /// Administrators own the pipe where this process has their rights, whom that account's
    /// [`connect`] trusts, as it does not this one.
    ///
    /// # Errors
    /// As [`Listener::bind`].
    pub fn bind_as_administrator(name: &str, user: &str) -> io::Result<Self> {
        if acl::is_elevated()? {
            Self::owned(name, user, ADMINISTRATORS)
        } else {
            Self::bind(name, user)
        }
    }

    fn owned(name: &str, user: &str, owner: &str) -> io::Result<Self> {
        let own = Descriptor::parse(&format!(
            "O:{owner}D:P(A;;{CLIENT:#x};;;{SYSTEM})(A;;{CLIENT:#x};;;{user})"
        ))?;
        let attributes = own.attributes();
        // SAFETY: the name and the descriptor outlive the call; the handle is the file's to close.
        let pipe = unsafe {
            let pipe = CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                MESSAGE as u32,
                MESSAGE as u32,
                0,
                Some(&raw const attributes),
            );
            if pipe.is_invalid() {
                let error = os_error(windows::core::Error::from_thread());
                // A pipe whose one instance is there is busy, or not this caller's to extend.
                return Err(match error.raw_os_error().map(i32::cast_unsigned) {
                    Some(code) if code == ERROR_PIPE_BUSY.0 || code == ERROR_ACCESS_DENIED.0 => {
                        let text = format!("another program serves {name}");
                        io::Error::new(io::ErrorKind::PermissionDenied, text)
                    }
                    _ => error,
                });
            }
            File::from_raw_handle(pipe.0)
        };
        Connection::new(pipe).map(Listener)
    }

    /// Wait for the next client, for as long as it takes, hand it to `serve`, and let it go: what it
    /// did not read by then is lost.
    ///
    /// # Errors
    /// The pipe takes no more clients.
    pub fn serve_one<T>(&self, serve: impl FnOnce(&Connection) -> T) -> io::Result<Option<T>> {
        self.serve_next(None, serve)
    }

    /// [`Listener::serve_one`] that waits until `by` and no longer; `None` where nobody came.
    ///
    /// # Errors
    /// The pipe takes no more clients.
    pub fn serve_one_until<T>(
        &self,
        by: Instant,
        serve: impl FnOnce(&Connection) -> T,
    ) -> io::Result<Option<T>> {
        self.serve_next(Some(by), serve)
    }

    fn serve_next<T>(
        &self,
        by: Option<Instant>,
        serve: impl FnOnce(&Connection) -> T,
    ) -> io::Result<Option<T>> {
        let connected = self.0.run(by, |pipe, state| {
            // SAFETY: `run` waits the operation out.
            match unsafe { ConnectNamedPipe(pipe, Some(state)) } {
                Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {
                    // SAFETY: the event is this connection's; a client that was sooner sets none.
                    unsafe { windows::Win32::System::Threading::SetEvent((*state).hEvent) }
                }
                started => started,
            }
        });
        let served = match connected {
            Ok(_) => Some(serve(&self.0)),
            // It came and went before it was waited for.
            Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA.0 as i32) => None,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(None),
            Err(error) => return Err(error),
        };
        // SAFETY: the pipe is this value's own.
        let _ = unsafe { DisconnectNamedPipe(self.0.raw()) };
        Ok(served)
    }
}

/// Connect to the pipe `name` until `by`, where this account, SYSTEM, the Administrators, or one of
/// `owners` serves it.
///
/// # Errors
/// `NotFound` where nobody serves it, `TimedOut` where it stays busy, and `PermissionDenied` where
/// it is another account's or does not let this one in.
pub fn connect(name: &str, owners: &[&str], by: Instant) -> io::Result<Connection> {
    let me = acl::current_user()?;
    connect_where(name, by, |owner| {
        acl::trusted(owner, &me) || owners.contains(&owner)
    })
}

/// Connect to the pipe `name` until `by`, where SYSTEM serves it and no one else.
///
/// # Errors
/// As [`connect`].
pub fn connect_to_system(name: &str, by: Instant) -> io::Result<Connection> {
    connect_where(name, by, |owner| owner == SYSTEM)
}

/// Connect to the pipe `name` until `by`, where whoever owns it is `known`.
fn connect_where(name: &str, by: Instant, known: impl Fn(&str) -> bool) -> io::Result<Connection> {
    let mut options = OpenOptions::new();
    options
        .access_mode(CLIENT)
        .custom_flags((FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION).0);
    let pipe = loop {
        match options.open(name) {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                if Instant::now() >= by {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(BUSY_WAIT);
            }
            opened => break opened?,
        }
    };
    let connection = Connection::new(pipe)?;
    let owner = Descriptor::of_pipe(connection.raw())?.owner();
    // A pipe without an owner is nobody's, which has a name of its own.
    let owner = owner.unwrap_or_else(|| "S-1-0-0".to_string());
    if !known(&owner) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name} is refused: {}", Intruder::Owns(owner)),
        ));
    }
    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: a call on this connection's own pipe; a byte pipe refuses it and has no messages.
    let _ = unsafe { SetNamedPipeHandleState(connection.raw(), Some(&raw const mode), None, None) };
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn named(test: &str) -> String {
        format!(r"\\.\pipe\selkies-test-{test}-{}", std::process::id())
    }

    /// A listener that answers `count` clients with what they said, in capitals.
    fn echo(name: &str, count: usize, within: Duration) -> std::thread::JoinHandle<Vec<String>> {
        let listener = Listener::bind(name, &acl::current_user().unwrap()).unwrap();
        std::thread::spawn(move || {
            let serve = |client: &Connection| {
                let by = Instant::now() + within;
                let mut line = [0; 16];
                match client.read(&mut line, by) {
                    Ok(read) => {
                        let said = String::from_utf8_lossy(&line[..read]).into_owned();
                        let _ = client.write(said.to_uppercase().as_bytes(), by);
                        let _ = client.read(&mut line, by);
                        said
                    }
                    Err(error) => format!("{:?}", error.kind()),
                }
            };
            let served = (0..count).map(|_| listener.serve_one(serve).unwrap());
            served.map(Option::unwrap_or_default).collect()
        })
    }

    #[test]
    fn a_client_is_answered_and_the_next_one_too() {
        let name = named("echo");
        let server = echo(&name, 2, Duration::from_secs(5));
        for line in ["status", "restore"] {
            let client = connect(&name, &[], soon()).unwrap();
            client.write(line.as_bytes(), soon()).unwrap();
            let mut reply = [0; 64];
            let read = client.read(&mut reply, soon()).unwrap();
            assert_eq!(&reply[..read], line.to_uppercase().as_bytes());
        }
        assert_eq!(server.join().unwrap(), ["status", "restore"]);
    }

    #[test]
    fn a_pipe_that_is_not_systems_is_refused_where_system_is_expected() {
        let name = named("system");
        let listener = Listener::bind(&name, &acl::current_user().unwrap()).unwrap();
        let refused = connect_to_system(&name, soon());
        if acl::current_user().unwrap() == SYSTEM {
            refused.unwrap();
        } else {
            let refused = refused.err().unwrap();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{refused}");
        }
        drop(listener);
    }

    #[test]
    fn a_listener_knows_the_process_of_its_client() {
        let name = named("who");
        let listener = Listener::bind(&name, &acl::current_user().unwrap()).unwrap();
        let server = std::thread::spawn(move || listener.serve_one(|c| c.client()).unwrap());
        let _client = connect(&name, &[], soon()).unwrap();
        assert_eq!(server.join().unwrap().unwrap().unwrap(), std::process::id());
    }

    #[test]
    fn a_client_that_went_without_a_word_is_known_to_be_gone() {
        let name = named("gone");
        let listener = Listener::bind(&name, &acl::current_user().unwrap()).unwrap();
        let (says, hears) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let looked = listener.serve_one(|client| {
                says.send(client.is_open()).unwrap();
                while client.is_open() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            looked.unwrap()
        });
        let client = connect(&name, &[], soon()).unwrap();
        assert!(hears.recv_timeout(Duration::from_secs(5)).unwrap());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn a_listener_that_waited_in_vain_serves_the_next_client() {
        let name = named("vain");
        let listener = Listener::bind(&name, &acl::current_user().unwrap()).unwrap();
        let by = Instant::now() + Duration::from_millis(50);
        assert!(listener.serve_one_until(by, |_| ()).unwrap().is_none());
        // The system counts a wait in ticks of its clock and may end it up to one early
        assert!(Instant::now() + Duration::from_millis(16) >= by);
        let server = std::thread::spawn(move || listener.serve_one_until(soon(), |c| c.client()));
        let _client = connect(&name, &[], soon()).unwrap();
        let served = server.join().unwrap().unwrap().unwrap();
        assert_eq!(served.unwrap(), std::process::id());
    }

    #[test]
    fn a_silent_client_and_a_long_line_hold_the_pipe_no_longer_than_the_deadline() {
        let name = named("silent");
        let server = echo(&name, 2, Duration::from_millis(300));
        let started = Instant::now();
        let silent = connect(&name, &[], soon()).unwrap();
        let mut reply = [0; 64];
        assert_eq!(silent.read(&mut reply, soon()).unwrap(), 0, "let go");
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(silent);
        let long = connect(&name, &[], soon()).unwrap();
        long.write(&[b'a'; 17], soon()).unwrap();
        assert_eq!(server.join().unwrap(), ["TimedOut", "InvalidData"]);
    }

    #[test]
    fn a_pipe_for_another_account_is_owned_by_whom_that_account_trusts() {
        let name = named("administrator");
        let me = acl::current_user().unwrap();
        let listener = Listener::bind_as_administrator(&name, &me).unwrap();
        let owner = Descriptor::of_pipe(listener.0.raw()).unwrap().owner();
        let elevated = acl::is_elevated().unwrap();
        let expected = if elevated { ADMINISTRATORS } else { &me };
        assert_eq!(owner.as_deref(), Some(expected));
        connect(&name, &[], soon()).unwrap();
    }

    #[test]
    fn a_read_ends_at_its_deadline() {
        let name = named("mute");
        let _listener = Listener::bind(&name, &acl::current_user().unwrap()).unwrap();
        let client = connect(&name, &[], soon()).unwrap();
        let error = client
            .read(&mut [0; 8], Instant::now() + Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let error = connect(&name, &[], Instant::now() + Duration::from_millis(100));
        assert_eq!(error.err().unwrap().kind(), io::ErrorKind::TimedOut, "busy");
    }

    #[test]
    fn a_name_is_taken_once_and_free_when_its_listener_is_gone() {
        let name = named("taken");
        let me = acl::current_user().unwrap();
        let missing = connect(&name, &[], soon()).err().unwrap();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let first = Listener::bind(&name, &me).unwrap();
        let second = Listener::bind(&name, &me).err().unwrap();
        assert_eq!(second.kind(), io::ErrorKind::PermissionDenied, "{second}");
        drop(first);
        Listener::bind(&name, &me).unwrap();
    }
}
