/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The server's side of the secure desktop: the connection to the helper, and who turns to it.
//!
//! A thread of its own ([`start`]) connects as soon as the helper is there, and again after it was
//! gone. Every [`LOOK`] it asks Windows whether the input is out of this process's reach, and only
//! then the helper where it is, which it otherwise asks now and then whether it stands. What it
//! learns is [`up`], which the captures (`pixelflux`), the input queue (`input::windows_link`), and
//! the pointer's image follow. Without the service, or with the setting off, nothing is asked and
//! all of them do as they would.
//!
//! One request is out at a time, each with a time to be answered by. A helper that is late or says
//! something no helper says is let go, and the server goes on without it until it answers a new
//! connection.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use pixelflux::windows::secure::{Handed, Handles, Order, SecureDesktop, install_secure_desktop};
use selkies_winsec::pipe::{Connection, connect_to_system};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

use super::wire::{
    EVENTS, GREETING, Monitor, Outcome, Place, REPLY, Refusal, Reply, Request, greeting,
};
use crate::input::windows_link::input_is_out_of_reach;
use crate::input::windows_queue::Event;

/// How often the input is looked for.
const LOOK: Duration = Duration::from_millis(50);
/// How often a helper is looked for, and one that has nothing to do is asked whether it stands.
const SEEK: Duration = Duration::from_secs(2);
/// How long it may take to come, which the service starts after the server.
const COMING: Duration = Duration::from_secs(10);
/// How long the helper has for an answer.
const ANSWER: Duration = Duration::from_secs(1);
/// How long it has for the one to Ctrl+Alt+Del, which it asks the service for at the console.
const PRESS: Duration = Duration::from_secs(5);

/// The connection of this process, and what it told last.
#[derive(Default)]
struct Client {
    pipe: Mutex<Option<Connection>>,
    connected: AtomicBool,
    up: AtomicBool,
    layout: AtomicU64,
    /// The number of the last monitor asked for.
    shown: AtomicU32,
}

static CLIENT: OnceLock<Arc<Client>> = OnceLock::new();

/// Whether Windows' own desktop has the input and the helper serves it.
pub fn up() -> bool {
    CLIENT.get().is_some_and(|client| client.is_up())
}

/// The keyboard layout there, while that is so and one is known.
pub fn layout() -> Option<u64> {
    let client = CLIENT.get().filter(|client| client.is_up())?;
    Some(client.layout.load(Ordering::Relaxed)).filter(|layout| *layout != 0)
}

/// Ask the helper now whether that is so.
pub fn look() -> bool {
    CLIENT.get().is_some_and(|client| client.look())
}

/// Have the helper inject `events`; how many went in.
pub fn input(events: &[Event]) -> usize {
    CLIENT.get().map_or(0, |client| client.input(events))
}

/// Connect to the helper of this server's session, now and whenever it comes back, and have what
/// follows the desktop turn to it. `supervised` says whether the service started this server;
/// nobody else starts a helper.
pub fn start(supervised: bool) {
    if !supervised {
        warn!(
            target: "main",
            "secure_desktop has no effect on a server the service did not start: the lock screen and \
             prompts for administrator rights are not shown."
        );
        return;
    }
    let mut session = 0;
    // SAFETY: the call writes the one number it is handed.
    if let Err(error) = unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } {
        warn!(target: "main", "The lock screen is not shown: the server's session is unknown: {error}");
        return;
    }
    let client = Arc::new(Client::default());
    if CLIENT.set(client.clone()).is_err() {
        return;
    }
    install_secure_desktop(client.clone());
    let name = super::pipe(session);
    let spawned = std::thread::Builder::new()
        .name("secure-desktop".into())
        .spawn(move || client.watch(&name));
    if let Err(error) = spawned {
        warn!(target: "main", "The lock screen is not shown: no thread: {error}");
    }
}

/// Say once why the desktop that just came up is not in the stream, where nobody was to show it.
pub fn tell_unseen() {
    static TOLD: std::sync::Once = std::sync::Once::new();
    if CLIENT.get().is_none() {
        TOLD.call_once(|| {
            info!(
                target: "main",
                "Windows shows the lock screen or a prompt for administrator rights, which the stream does \
                 not: that takes the service, installed with --secure-desktop=true."
            );
        });
    }
}

/// Take the greeting of the helper at the other end of `pipe`.
fn greeted(pipe: &Connection) -> io::Result<()> {
    let mut said = [0; GREETING];
    let length = pipe.read(&mut said, Instant::now() + ANSWER)?;
    if said[..length] == greeting() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "it is not of this version",
        ))
    }
}

impl Client {
    fn is_up(&self) -> bool {
        self.up.load(Ordering::Acquire)
    }

    /// Stay connected to the helper at `name`, and know where the input is.
    fn watch(&self, name: &str) {
        let mut said = None;
        let (mut asked, mut missed) = (Instant::now(), Instant::now());
        loop {
            if self.connected.load(Ordering::Acquire) {
                if self.is_up() || asked.elapsed() >= SEEK || input_is_out_of_reach() {
                    self.look();
                    asked = Instant::now();
                }
                missed = Instant::now();
                std::thread::sleep(LOOK);
                continue;
            }
            let found = connect_to_system(name, Instant::now() + ANSWER)
                .and_then(|pipe| greeted(&pipe).map(|()| pipe));
            match found {
                Ok(pipe) => {
                    info!(target: "main", "The lock screen and prompts for administrator rights are shown and take input.");
                    self.take(pipe);
                    said = None;
                    continue;
                }
                Err(error) => {
                    let coming =
                        error.kind() == io::ErrorKind::NotFound && missed.elapsed() < COMING;
                    if !coming && said != Some(error.kind()) {
                        warn!(target: "main", "The lock screen and prompts for administrator rights are not shown until the service's helper answers: {error}");
                        said = Some(error.kind());
                    }
                }
            }
            std::thread::sleep(SEEK);
        }
    }

    /// Speak through `pipe` from now on.
    fn take(&self, pipe: Connection) {
        *self.pipe.lock().unwrap_or_else(|e| e.into_inner()) = Some(pipe);
        self.connected.store(true, Ordering::Release);
    }

    /// Have the helper do `request`; `None` where there is none, or no longer one.
    fn ask(&self, request: &Request) -> Option<Reply> {
        let mut pipe = self.pipe.lock().unwrap_or_else(|e| e.into_inner());
        let answer = if *request == Request::Attention {
            PRESS
        } else {
            ANSWER
        };
        let by = Instant::now() + answer;
        let mut said = [0; REPLY];
        let connection = pipe.as_ref()?;
        let read = connection
            .write(&request.write(), by)
            .and_then(|()| connection.read(&mut said, by));
        let reply = match read {
            Ok(length) => Reply::read(&said[..length]).ok_or_else(|| "it ended".to_string()),
            Err(error) => Err(error.to_string()),
        };
        match reply {
            Ok(reply) => {
                self.layout.store(reply.layout, Ordering::Relaxed);
                let up = reply.place == Place::Secure;
                if self.up.swap(up, Ordering::AcqRel) != up {
                    let what = if up { "came up" } else { "went" };
                    debug!(target: "main", "The desktop Windows keeps for itself {what}.");
                }
                Some(reply)
            }
            Err(error) => {
                *pipe = None;
                self.up.store(false, Ordering::Release);
                self.connected.store(false, Ordering::Release);
                warn!(target: "main", "The lock screen and prompts for administrator rights are not shown: the service's helper is gone: {error}");
                None
            }
        }
    }

    fn look(&self) -> bool {
        self.ask(&Request::Look)
            .is_some_and(|reply| reply.place == Place::Secure)
    }

    fn input(&self, events: &[Event]) -> usize {
        let mut taken = 0;
        for batch in events.chunks(EVENTS) {
            let outcome = self.ask(&Request::Input(batch.to_vec())).map(|r| r.outcome);
            let Some(Outcome::Took(count)) = outcome else {
                break;
            };
            taken += usize::from(count);
            if usize::from(count) < batch.len() {
                break;
            }
        }
        taken
    }

    /// Have Ctrl+Alt+Del pressed.
    fn attention(&self) -> Result<(), String> {
        match self.ask(&Request::Attention).map(|reply| reply.outcome) {
            Some(Outcome::Done) => Ok(()),
            Some(Outcome::Refused(refusal)) => Err(refusal.to_string()),
            Some(_) => Err("the helper answered something else".into()),
            None => Err("the service's helper does not answer".into()),
        }
    }
}

/// Have Ctrl+Alt+Del pressed, which takes a moment.
///
/// # Errors
/// Why it was not.
pub fn attention() -> Result<(), String> {
    let client = CLIENT
        .get()
        .ok_or("it takes the service and secure_desktop")?;
    client.attention()
}

impl SecureDesktop for Client {
    fn up(&self) -> bool {
        self.is_up()
    }

    fn show(&self, order: Order) -> Result<Handed, String> {
        let number = self.shown.fetch_add(1, Ordering::Relaxed);
        let side = |length: u32| i32::try_from(length).unwrap_or(i32::MAX);
        let request = Request::Show {
            number,
            monitor: Monitor {
                x: order.x,
                y: order.y,
                width: side(order.width),
                height: side(order.height),
                output_width: side(order.output_width),
                output_height: side(order.output_height),
                pointer: order.pointer,
            },
        };
        let shared = match self.ask(&request).map(|reply| reply.outcome) {
            Some(Outcome::Shown(shared)) => shared,
            Some(Outcome::Refused(Refusal::NotNeeded)) => return Err("it is gone again".into()),
            Some(Outcome::Refused(refusal)) => return Err(refusal.to_string()),
            _ => return Err("the service's helper does not answer".into()),
        };
        let handles = Handles {
            memory: shared.memory as isize,
            wanted: shared.wanted as isize,
            ready: shared.ready as isize,
        };
        let end = Box::new(move || {
            if let Some(client) = CLIENT.get() {
                client.ask(&Request::Hide(number));
            }
        });
        // SAFETY: SYSTEM's helper, whom `connect_to_system` made sure of, made the handles for this
        // process, and they are nobody else's.
        unsafe { Handed::open(order, handles, end) }
    }
}

#[cfg(test)]
mod tests {
    use super::super::helper::{Machine, serve};
    use super::*;
    use pixelflux::capturer::Capturer;
    use selkies_winsec::acl::current_user;
    use selkies_winsec::pipe::{Listener, connect};
    use std::thread::JoinHandle;

    const PRESS_SHIFT: Event = Event::Key {
        vk: 0xa0,
        scan: 0x2a,
        extended: false,
        down: true,
    };

    /// A client connected to a helper on a thread of this process.
    fn connected(name: &str) -> (Arc<Client>, JoinHandle<()>) {
        let name = format!(r"\\.\pipe\selkies-test-{name}-{}", std::process::id());
        let listener = Listener::bind(&name, &current_user().unwrap()).unwrap();
        let helper = std::thread::spawn(move || {
            crate::input::windows_link::prepare_input_thread();
            let machine = Machine::of_this_process();
            listener
                .serve_one(|pipe| drop(serve(pipe, machine)))
                .unwrap();
        });
        let pipe = connect(&name, &[], Instant::now() + ANSWER).unwrap();
        greeted(&pipe).unwrap();
        let client = Arc::new(Client::default());
        client.take(pipe);
        (client, helper)
    }

    fn order() -> Order {
        let (_, x, y, width, height, ..) = pixelflux::ScreenCapture::new()
            .list_outputs()
            .unwrap()
            .remove(0);
        let side = |length: i32| u32::try_from(length).unwrap();
        Order {
            x,
            y,
            width: side(width),
            height: side(height),
            output_width: side(width) / 2,
            output_height: side(height) / 2,
            pointer: true,
        }
    }

    #[test]
    fn the_users_own_desktop_is_the_servers_to_drive() {
        let (client, helper) = connected("own");
        assert!(!client.look());
        assert_eq!(client.input(&[PRESS_SHIFT]), 0);
        assert!(client.show(order()).is_err());
        assert!(client.connected.load(Ordering::Relaxed), "it is no fault");
        drop(client);
        helper.join().unwrap();
    }

    #[test]
    fn a_helper_that_is_gone_leaves_the_server_as_it_was() {
        let (client, helper) = connected("gone");
        let pipe = client.pipe.lock().unwrap().take().unwrap();
        // Nothing the helper knows, which ends the connection.
        pipe.write(&[9; 40], Instant::now() + ANSWER).unwrap();
        helper.join().unwrap();
        client.take(pipe);
        client.up.store(true, Ordering::Relaxed);
        assert!(!client.look());
        assert!(!client.is_up() && !client.connected.load(Ordering::Relaxed));
        assert_eq!(client.input(&[PRESS_SHIFT]), 0);
    }

    /// Both sides through a desktop of the name Windows gives its own coming up and going.
    #[test]
    #[ignore = "switches the session's desktop, and needs one that has no Winlogon, as Wine's is"]
    fn the_desktop_windows_keeps_for_itself_is_shown_and_driven() {
        use windows::Win32::System::StationsAndDesktops::{
            CreateDesktopW, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, SwitchDesktop,
        };
        use windows::Win32::System::Threading::GetCurrentThreadId;
        let (client, helper) = connected("secure");
        // SAFETY: the desktop lasts until the process ends, and the session is given back its own.
        let users = unsafe {
            let users = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let name = windows::core::w!("Winlogon");
            let flags = DESKTOP_CONTROL_FLAGS(0);
            let secure = CreateDesktopW(name, None, None, flags, 0x1000_0000, None).unwrap();
            SwitchDesktop(secure).unwrap();
            users
        };
        assert!(client.look() && client.is_up());
        let word = [
            PRESS_SHIFT,
            Event::Unicode {
                unit: 0x41,
                down: true,
            },
        ];
        assert_eq!(client.input(&word.repeat(20)), 40);
        let mut shown = client.show(order()).unwrap();
        let by = Instant::now() + Duration::from_secs(20);
        while !shown.poll(Duration::from_millis(50)).unwrap() {
            assert!(Instant::now() < by, "no picture came");
        }
        let rows = shown.picture().unwrap().payload.rows().0.len();
        let (width, height) = (order().output_width, order().output_height);
        assert_eq!(rows, (width * height * 4) as usize);
        // SAFETY: the desktop is the session's own.
        unsafe { SwitchDesktop(users) }.unwrap();
        let by = Instant::now() + Duration::from_secs(5);
        while shown.poll(Duration::from_millis(50)).is_ok() {
            assert!(Instant::now() < by, "the pictures go on");
        }
        assert!(!client.look() && !client.is_up());
        assert_eq!(client.input(&[PRESS_SHIFT]), 0);
        drop((shown, client));
        helper.join().unwrap();
    }
}
