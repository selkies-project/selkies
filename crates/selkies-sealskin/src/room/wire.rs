/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A room's socket, for as long as somebody is in the room.
//!
//! [`open`] keeps it on a task of its own. What is said comes out in order over a channel, which the
//! task waits for, and packets go to a function at once, which must not wait: a room's sound is not to
//! stand behind anything. Where the connection breaks another is made, at first after a second and
//! then up to ten apart, until the server says that this person is not let in any more. The task ends
//! with the [`RoomHandle`].
//!
//! Cameras and sound go out through an [`Outbox`]. The server lets packets go that somebody is too
//! slow for, and so does this: of each camera's pictures the newest alone waits, and half a second of
//! sound, which goes first.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use parking_lot::Mutex;
use selkies_client_core::ClientCoreError;
use selkies_client_core::ws::open_beside;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;
use tokio_websockets::{CloseCode, Message};

use super::door::Ticket;
use super::media::{Kind, Packet, PublicId};
use super::words::{Ask, Heard, Permission};

/// The largest message: for the host a list of applications with their pictures in it, and for a guest,
/// whom the server may be a stranger's to, a list of people or a packet.
const MOST: usize = 16 * 1024 * 1024;
const MOST_FOR_A_GUEST: usize = 4 * 1024 * 1024;
/// The server pings every 20 seconds, so a connection that says nothing for this long is gone.
const SILENT: Duration = Duration::from_secs(65);
/// How long a connection has to open, and the longest between two tries.
const OPENS: Duration = Duration::from_secs(20);
const APART: Duration = Duration::from_secs(10);
/// How long a message has to leave.
const LEAVES: Duration = Duration::from_secs(20);
/// The questions that wait for the connection, which its user asks one at a time.
const QUESTIONS: usize = 64;
/// The packets of sound that wait: half a second of them.
const SOUNDS: usize = 25;

/// What becomes of the socket.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomSays {
    /// It is open, to the room a new one: the camera and the microphone count as off.
    Opened,
    Heard(Heard),
    /// It broke, and another is being made.
    Lost,
    /// The same person is in the room from somewhere else, which ends it here.
    Elsewhere,
    /// The server lets this person in no more.
    Over,
}

/// What waits to be sent of the camera and the microphone.
#[derive(Debug, Default)]
pub struct Outbox {
    waits: Mutex<Waits>,
    more: Notify,
}

#[derive(Debug, Default)]
struct Waits {
    /// By which the packets name who sends them, once the room has said it.
    id: Option<PublicId>,
    picture: Option<Vec<u8>>,
    sounds: VecDeque<Bytes>,
}

impl Outbox {
    /// Sends a picture of the camera, in place of one that still waits. Each is to stand alone.
    pub fn picture(&self, picture: Vec<u8>) {
        self.waits.lock().picture = Some(picture);
        self.more.notify_one();
    }

    /// Sends a packet of the microphone's Opus.
    pub fn sound(&self, sound: Bytes) {
        let mut waits = self.waits.lock();
        if waits.sounds.len() >= SOUNDS {
            waits.sounds.pop_front();
        }
        waits.sounds.push_back(sound);
        drop(waits);
        self.more.notify_one();
    }

    /// Whether the last picture is still here, so that no other need be made.
    #[must_use]
    pub fn is_behind(&self) -> bool {
        self.waits.lock().picture.is_some()
    }

    /// The next packet, sound before pictures; nothing where nobody has an id to send it by.
    fn take(&self) -> Option<Vec<u8>> {
        let mut waits = self.waits.lock();
        let Some(from) = waits.id else {
            (waits.picture, waits.sounds) = (None, VecDeque::new());
            return None;
        };
        let packet = |kind, payload: &[u8]| {
            let packet = Packet {
                from,
                kind,
                payload,
            };
            packet.to_bytes()
        };
        if let Some(sound) = waits.sounds.pop_front() {
            return Some(packet(Kind::Opus, &sound));
        }
        let picture = waits.picture.take()?;
        Some(packet(Kind::Picture { key: true }, &picture))
    }

    fn known_as(&self, id: Option<PublicId>) {
        self.waits.lock().id = id;
    }
}

/// An open room, which its drop leaves.
#[derive(Debug)]
pub struct RoomHandle {
    asks: mpsc::Sender<Ask>,
    /// Where the camera's pictures and the microphone's sound go.
    pub outbox: Arc<Outbox>,
    task: AbortHandle,
}

impl RoomHandle {
    /// Asks the server for something; false where the connection has had no room for that in a while.
    pub fn ask(&self, ask: Ask) -> bool {
        self.asks.try_send(ask).is_ok()
    }
}

impl Drop for RoomHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Where packets go, on the socket's own task.
pub type TakesPackets = Arc<dyn Fn(Packet<'_>) + Send + Sync>;

/// Opens the socket of the room `ticket` lets in to, on `runtime`. What becomes of it goes to `says`,
/// and the others' cameras and microphones to `packets`; a started application is given `timezone`.
#[must_use]
pub fn open(
    runtime: &Handle,
    ticket: Ticket,
    timezone: Option<String>,
    says: mpsc::Sender<RoomSays>,
    packets: TakesPackets,
) -> RoomHandle {
    let (asks, asked) = mpsc::channel(QUESTIONS);
    let outbox = Arc::<Outbox>::default();
    let wire = Wire {
        ticket,
        timezone,
        says,
        packets,
        outbox: Arc::clone(&outbox),
        asked,
    };
    let task = runtime.spawn(wire.keep()).abort_handle();
    RoomHandle { asks, outbox, task }
}

/// Why a connection ended.
enum Ended {
    /// Another may be made.
    Broke(String),
    Elsewhere,
    Over,
    /// Nobody listens any more.
    Left,
}

struct Wire {
    ticket: Ticket,
    timezone: Option<String>,
    says: mpsc::Sender<RoomSays>,
    packets: TakesPackets,
    outbox: Arc<Outbox>,
    asked: mpsc::Receiver<Ask>,
}

impl Wire {
    async fn keep(mut self) {
        let mut apart = Duration::from_secs(1);
        loop {
            let (ended, opened) = self.once().await;
            self.outbox.known_as(None);
            let last = match ended {
                Ended::Broke(why) => {
                    log::info!(target: "room", "the room's connection ended: {why}");
                    RoomSays::Lost
                }
                Ended::Elsewhere => RoomSays::Elsewhere,
                Ended::Over => RoomSays::Over,
                Ended::Left => return,
            };
            let goes_on = last == RoomSays::Lost;
            if self.says.send(last).await.is_err() || !goes_on {
                return;
            }
            if opened {
                apart = Duration::from_secs(1);
            }
            tokio::time::sleep(apart).await;
            apart = (apart * 2).min(APART);
            // What was asked of the connection that broke is not meant for the next.
            while self.asked.try_recv().is_ok() {}
        }
    }

    /// One connection from its beginning to its end, and whether it opened.
    async fn once(&mut self) -> (Ended, bool) {
        let token: String =
            url::form_urlencoded::byte_serialize(self.ticket.token().as_bytes()).collect();
        let path = format!("/ws/room/{}?token={token}", self.ticket.link.session());
        let config = self.ticket.config("/");
        let most = match self.ticket.permission {
            Permission::Controller => MOST,
            Permission::Participant | Permission::ReadOnly => MOST_FOR_A_GUEST,
        };
        let opened = tokio::time::timeout(OPENS, open_beside(&config, &path, most)).await;
        let socket = match opened {
            Ok(Ok(socket)) => socket,
            // The token is nobody's any more, or the session is over.
            Ok(Err(ClientCoreError::Auth(_))) => return (Ended::Over, false),
            Ok(Err(err)) => return (Ended::Broke(err.to_string()), false),
            Err(_) => return (Ended::Broke("it does not open".to_owned()), false),
        };
        if self.says.send(RoomSays::Opened).await.is_err() {
            return (Ended::Left, true);
        }
        (self.carry(socket).await, true)
    }

    async fn carry(&mut self, socket: selkies_client_core::link::Socket) -> Ended {
        let (mut sink, mut stream) = socket.split();
        let (outbox, timezone) = (Arc::clone(&self.outbox), self.timezone.clone());
        let asked = &mut self.asked;
        // Each way waits for nothing of the other's.
        let sends = async {
            loop {
                let text = |ask: Ask| Message::text(ask.to_text(timezone.as_deref()));
                let message = if let Ok(ask) = asked.try_recv() {
                    text(ask)
                } else if let Some(packet) = outbox.take() {
                    Message::binary(packet)
                } else {
                    tokio::select! {
                        ask = asked.recv() => match ask {
                            Some(ask) => text(ask),
                            None => return Ended::Left,
                        },
                        () = outbox.more.notified() => continue,
                    }
                };
                if let Err(ended) = send(&mut sink, message).await {
                    return ended;
                }
            }
        };
        let hears = async {
            loop {
                let message = match tokio::time::timeout(SILENT, stream.next()).await {
                    Ok(Some(Ok(message))) => message,
                    Ok(Some(Err(err))) => return Ended::Broke(err.to_string()),
                    Ok(None) => return Ended::Broke("the server ended it".to_owned()),
                    Err(_) => return Ended::Broke("the server says nothing".to_owned()),
                };
                if let Some((code, _)) = message.as_close() {
                    return match code {
                        CloseCode::POLICY_VIOLATION => Ended::Over,
                        CloseCode::NORMAL_CLOSURE => Ended::Elsewhere,
                        code => Ended::Broke(format!("the server closed it ({})", u16::from(code))),
                    };
                }
                if message.is_binary() {
                    if let Some(packet) = Packet::read(message.as_payload()) {
                        (self.packets)(packet);
                    }
                    continue;
                }
                let Some(heard) = message.as_text().and_then(Heard::read) else {
                    continue;
                };
                if let Heard::State(state) = &heard {
                    let own = state.person(self.ticket.token());
                    outbox.known_as(own.and_then(|own| own.id));
                }
                let ends = heard == Heard::Ended;
                if self.says.send(RoomSays::Heard(heard)).await.is_err() {
                    return Ended::Left;
                }
                if ends {
                    return Ended::Over;
                }
            }
        };
        tokio::select! {
            ended = sends => ended,
            ended = hears => ended,
        }
    }
}

async fn send<S>(sink: &mut S, message: Message) -> Result<(), Ended>
where
    S: futures_util::Sink<Message, Error = tokio_websockets::Error> + Unpin,
{
    match tokio::time::timeout(LEAVES, sink.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(Ended::Broke(err.to_string())),
        Err(_) => Err(Ended::Broke("nothing leaves any more".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_goes_before_pictures_and_neither_piles_up() {
        let outbox = Outbox::default();
        outbox.picture(vec![1]);
        assert_eq!(outbox.take(), None, "the room has not said who this is");
        outbox.known_as(PublicId::read("a1b2c3d4"));
        assert_eq!(
            outbox.take(),
            None,
            "and what was made before that is let go"
        );
        for n in 0..40 {
            outbox.picture(vec![n]);
            outbox.sound(Bytes::from(vec![n]));
        }
        assert!(outbox.is_behind());
        let sent: Vec<Vec<u8>> = std::iter::from_fn(|| outbox.take()).collect();
        assert_eq!(sent.len(), SOUNDS + 1);
        assert_eq!(sent[0], b"a1b2c3d4\x02\x00\x0f");
        assert_eq!(sent[SOUNDS], b"a1b2c3d4\x01\x01\x27");
        assert!(!outbox.is_behind());
    }
}
