/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The room around a SealSkin session: going in by its link, its people, its chat, and what its host
//! hands out.
//!
//! A room has a door and a socket of its own ([`selkies_sealskin::room`]) beside the session's stream,
//! which is opened as any other with what the door gave. The room outlasts the stream: where that ends,
//! as it does while its host starts another application, it is opened again for as long as the room
//! stands. What others say there is theirs to say: it reaches the interface as text, and only as much
//! of it as is shown.
//!
//! The others' voices go from the room's socket to the device that plays the session
//! ([`Voices`](selkies_client_core::audio::Voices)), and their cameras to a thread that decodes them
//! ([`Faces`]). This thread has to do with neither: it says whom to hear and to look at, and is told
//! who speaks and that there are pictures.
//!
//! The user's own camera and microphone are off until they are turned on in the room, whatever the
//! session has of them, and off again with the room. Of the microphone the room hears what is not the
//! noise of the place ([`Gate`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use selkies_client_core::audio::Gate;
use selkies_client_core::audio::voices::Said;
use selkies_client_core::camera::RawPicture;
use selkies_client_core::faces::{Face, Faces, OwnFace};
use selkies_client_core::input::encoder;
use selkies_client_core::monitors::{DisplayGeometry, PRIMARY_DISPLAY_ID};
use selkies_client_core::{AuthConfig, ClientConfig, TlsPolicy};
use selkies_sealskin::room::{
    self, Ask, DoorError, Heard, Kind, Packet, Permission, Person, PersonSize, RoomHandle,
    RoomLink, RoomSays, RoomState, Ticket,
};
use selkies_ui::contract::{ConnectionStatus, RoomAsk};
use selkies_ui::room::{
    LINE, NAME, Room, RoomAppEntry, RoomCan, RoomLine, RoomPerson, RoomRole, logo_of, show,
};
use selkies_ui::state::ToastLevel;
use selkies_ui::tree::clean_to;
use tokio::sync::{Notify, mpsc};

use crate::camera;

use super::tells::{self, Tells};
use super::{
    CertificateQuestion, FrontController, FrontMode, MAX_LOGO_WIDTH, SealSkinUpdate, Waiting,
    small_picture,
};
use crate::audio_io::TakesVoice;
use crate::failure::shown;
use crate::painter::Painter;

/// How long after its end the stream is opened again.
const AGAIN: Duration = Duration::from_secs(3);
/// How often the room is told of another size of the window at most.
const SIZED: Duration = Duration::from_millis(500);
/// How often it is looked whether those who speak still do.
const SPEAKS: Duration = Duration::from_millis(60);
/// How long a line of the chat is shown over the stream, and how much of it.
const PEEKS: u32 = 8_000;
const PEEK: usize = 140;
/// The lines of the user's own that wait for the room to say them.
const MOST_WRITTEN: usize = 32;
/// The rooms its user comes back to as who they were.
const MOST_BEEN: usize = 32;
/// How many lines are remembered for those that answer them.
const REMEMBERED: usize = selkies_ui::room::MOST_LINES;

/// What the tasks of a room tell the window's thread, each with the number of the visit it is of.
#[derive(Debug)]
enum Told {
    /// What came of going in by a link.
    Door(RoomLink, Box<Result<Ticket, DoorError>>),
    Says(RoomSays),
    /// Who speaks now, by the ids of their packets.
    Speaks(BTreeSet<u64>),
    /// There are pictures of somebody's camera.
    Faces,
    /// The stream is to be opened again.
    Again,
}

/// What is known of the room this program is in, or goes into.
pub(super) struct Rooms {
    tells: Tells<(u64, Told)>,
    told: mpsc::Receiver<(u64, Told)>,
    /// Counts the visits, so that nothing of one is taken for another's.
    visit: u64,
    /// The address that was opened, and the name given with it, until the room is entered.
    door: Option<(ClientConfig, Option<String>)>,
    /// By which its user comes back into a room they were in, for the link they came by: an invite
    /// makes somebody new of whoever opens it.
    been: Vec<(RoomLink, RoomLink)>,
    /// What the door gave somebody who has yet to say their name.
    unnamed: Option<Box<Ticket>>,
    inside: Option<Inside>,
}

struct Inside {
    handle: RoomHandle,
    ticket: Ticket,
    /// The name this user has there, where it was theirs to give.
    name: Option<String>,
    state: RoomState,
    faces: Faces,
    /// What the room is shown of the user's own camera, until it was drawn here.
    own_face: Arc<Mutex<Option<Face>>>,
    /// Whether the room was told that the user's own camera is on, and that their microphone is.
    films: bool,
    speaks: bool,
    /// What the user wrote and the room did not say yet.
    wrote: VecDeque<String>,
    /// Whether the cameras could be seen when it was last said whom to look at.
    sees: bool,
    sizes: BTreeMap<String, PersonSize>,
    /// The size of the window the room was told, and when.
    sized: Option<((u32, u32, f32), Instant)>,
    /// The size the stream has for somebody else, who holds the mouse and the keyboard.
    fitted: Option<DisplayGeometry>,
    /// Whether the pointer is in the picture for somebody else, who plays with theirs locked.
    draws_pointer: bool,
    /// Whether the stream waits to be opened again.
    waits: bool,
}

impl Rooms {
    pub(super) fn new(painter: &Arc<Painter>) -> Self {
        let (tells, told) = tells::channel(256, painter);
        Self {
            tells,
            told,
            visit: 0,
            door: None,
            been: Vec::new(),
            unnamed: None,
            inside: None,
        }
    }

    /// Keeps that who comes by `link` is who comes by `own`.
    fn keep(&mut self, link: &RoomLink, own: &RoomLink) {
        self.been.retain(|(by, _)| by != link);
        if link != own {
            self.been.push((link.clone(), own.clone()));
            let over = self.been.len().saturating_sub(MOST_BEEN);
            self.been.drain(..over);
        }
    }

    /// The address of the room whose door waits, without what lets in.
    pub(super) fn address(&self) -> Option<String> {
        Some(self.unnamed.as_ref()?.link.address())
    }

    pub(super) const fn is_inside(&self) -> bool {
        self.inside.is_some()
    }
}

/// The room an address leads to, `None` where it leads to a session itself.
pub(super) fn link_of(config: &ClientConfig) -> Option<RoomLink> {
    RoomLink::parse(&config.endpoint).or_else(|| {
        // What was read already has its token apart.
        let AuthConfig::Token { token } = &config.auth else {
            return None;
        };
        let mut url = url::Url::parse(&config.endpoint).ok()?;
        url.query_pairs_mut().append_pair("token", token);
        RoomLink::parse(url.as_str())
    })
}

const fn role_of(permission: Permission) -> RoomRole {
    match permission {
        Permission::Controller => RoomRole::Host,
        Permission::Participant => RoomRole::Participant,
        Permission::ReadOnly => RoomRole::Viewer,
    }
}

fn person_of(person: &Person) -> RoomPerson {
    RoomPerson {
        token: person.token.clone(),
        name: person.name.clone(),
        role: role_of(person.permission),
        online: person.online,
        has_input: person.has_input,
        pads: person.pads.clone(),
        camera: person.camera,
        mic: person.mic,
        speaks: false,
        face: None,
    }
}

impl FrontController {
    /// Whether the session is one of a room.
    #[must_use]
    pub const fn is_in_room(&self) -> bool {
        self.rooms.is_inside()
    }

    /// Goes to the door of the room at `config`'s address. Its host is let in at once, and anybody else
    /// once they have a name there: `name`, or the one they are asked for.
    pub(super) fn go_to_room(
        &mut self,
        mut config: ClientConfig,
        link: RoomLink,
        name: Option<String>,
    ) {
        self.disconnect();
        self.certificate_question = None;
        self.blocked = None;
        if matches!(config.tls_policy, TlsPolicy::SystemRoots) && config.tls_fingerprint.is_none() {
            config.tls_policy = TlsPolicy::Tofu {
                store: Arc::clone(&self.pin_store) as Arc<dyn selkies_client_core::TlsPinStore>,
            };
        }
        self.mode = FrontMode::Connecting;
        self.ui.state.snapshot.status = ConnectionStatus::Connecting;
        self.ui.mark_dirty();
        let (tls, reach) = (config.effective_tls_policy(), config.reach);
        let (tells, visit) = (self.rooms.tells.clone(), self.rooms.visit);
        self.rooms.door = Some((config, name));
        let been = self.rooms.been.iter().find(|(by, _)| *by == link);
        let own = been.map(|(_, own)| own.clone());
        self.runtime.spawn(async move {
            let mut ticket = match &own {
                Some(own) => room::enter(own, &tls, reach).await,
                None => Err(DoorError::Refused),
            };
            if matches!(ticket, Err(DoorError::Refused)) {
                ticket = room::enter(&link, &tls, reach).await;
            }
            let ticket = Box::new(ticket);
            let _ = tells.send((visit, Told::Door(link, ticket))).await;
        });
    }

    /// Goes on with the name its user gave at the door, or away from it.
    pub(super) fn answer_door(&mut self, enters: bool) {
        let Some(ticket) = self.rooms.unnamed.take() else {
            return;
        };
        match self.room_name().filter(|_| enters) {
            Some(name) => self.enter_room(*ticket, Some(name)),
            None => self.disconnect(),
        }
        self.ui.mark_dirty();
    }

    /// The name written in the interface's field, which is kept for the next room.
    pub(super) fn room_name(&mut self) -> Option<String> {
        let name = self.ui.state.text(NAME);
        let name: String = name.trim().chars().take(room::LONGEST_NAME).collect();
        if name.is_empty() {
            return None;
        }
        if self.vault.prefs.room_name != name {
            self.vault.prefs.room_name.clone_from(&name);
            let _ = self.vault.save_prefs();
        }
        Some(name)
    }

    /// Writes the name of the last room in the field that asks for one.
    pub(super) fn suggest_room_name(&mut self) {
        if self.ui.state.text(NAME).is_empty() {
            let name = self.vault.prefs.room_name.clone();
            self.ui.state.set_text(NAME, &name);
        }
    }

    fn at_door(&mut self, ticket: Result<Ticket, DoorError>) {
        let Some((config, name)) = self.rooms.door.take() else {
            return;
        };
        let why = match ticket {
            Ok(ticket) if ticket.permission == Permission::Controller => {
                return self.enter_room(ticket, None);
            }
            Ok(ticket) => match name {
                Some(name) => return self.enter_room(ticket, Some(name)),
                None => {
                    self.rooms.unnamed = Some(Box::new(ticket));
                    self.mode = FrontMode::Hub;
                    self.ui.state.snapshot.status = ConnectionStatus::Disconnected;
                    self.suggest_room_name();
                    return;
                }
            },
            Err(why) => why,
        };
        self.disconnect();
        if let DoorError::Failed(err) = &why
            && let Some(certificate) = err.untrusted().cloned()
        {
            let waits = Waiting::Session(Box::new(config));
            self.ask_about(CertificateQuestion { certificate, waits });
            return;
        }
        let t = self.ui.state.translator();
        let words = match &why {
            DoorError::Refused => t.t("room.refused").to_owned(),
            DoorError::Gone => t.t("room.gone").to_owned(),
            DoorError::Full => t.t("room.full").to_owned(),
            DoorError::NotHere(says) => clean_to(says, 300),
            DoorError::Failed(err) => {
                let reason = clean_to(&err.to_string(), 300);
                let address = shown(&config.endpoint);
                let vars = [("address", address.as_str()), ("reason", reason.as_str())];
                t.t_fmt("failure.other", &vars)
            }
        };
        self.mode = FrontMode::Error(words.clone());
        self.ui.state.snapshot.status = ConnectionStatus::Failed;
        self.ui.state.push_toast(ToastLevel::Error, words, 15_000);
    }

    fn enter_room(&mut self, ticket: Ticket, name: Option<String>) {
        let (says, mut said) = mpsc::channel(256);
        let (tells, visit) = (self.rooms.tells.clone(), self.rooms.visit);
        let pictures = tells.clone();
        let faces = Faces::open(move || drop(pictures.blocking_send((visit, Told::Faces))));
        let (lens, voices) = (faces.lens(), self.voices.clone());
        let lit = Arc::new(Notify::new());
        let lights = Arc::clone(&lit);
        let takes = move |packet: Packet<'_>| {
            let who = packet.from.into();
            let said = match packet.kind {
                Kind::Picture { key } => return lens.put(who, key, packet.payload),
                Kind::Opus => Said::Opus(packet.payload),
                Kind::Samples => Said::Samples(packet.payload),
            };
            if voices.hear(who, said, Instant::now()) {
                lights.notify_one();
            }
        };
        let runtime = self.runtime.handle();
        let handle = room::open(
            runtime,
            ticket.clone(),
            crate::timezone::here(),
            says,
            Arc::new(takes),
        );
        let voices = self.voices.clone();
        // It ends with the task of the socket.
        self.runtime.spawn(async move {
            let mut speaks = BTreeSet::new();
            loop {
                tokio::select! {
                    says = said.recv() => {
                        let Some(says) = says else {
                            return;
                        };
                        if tells.send((visit, Told::Says(says))).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    () = lit.notified(), if speaks.is_empty() => {}
                    () = tokio::time::sleep(SPEAKS), if !speaks.is_empty() => {}
                }
                let now = voices.speaking(Instant::now());
                if now != speaks {
                    speaks = now;
                    let _ = tells.send((visit, Told::Speaks(speaks.clone()))).await;
                }
            }
        });
        let rules = &ticket.rules;
        let takes_part = ticket.permission != Permission::ReadOnly;
        self.ui.state.room = Some(Box::new(Room {
            me: ticket.token().to_owned(),
            role: role_of(ticket.permission),
            can: RoomCan {
                chat: rules.chat,
                cameras: rules.webcams,
                microphones: rules.microphones,
                show: rules.webcams && takes_part && camera::SUPPORTED,
                speak: rules.microphones && takes_part,
                apps: rules.app_switcher,
                pads: rules.gamepads,
                input: rules.input_handoff,
                follow_size: rules.size_follows && ticket.permission == Permission::Controller,
            },
            invites: (
                ticket.invites.participant.is_some(),
                ticket.invites.viewer.is_some(),
            ),
            ..Room::default()
        }));
        self.ui
            .state
            .set_text(NAME, name.as_deref().unwrap_or_default());
        self.ui.state.active_tab = selkies_ui::panels::View::Room.place();
        self.rooms.inside = Some(Inside {
            handle,
            ticket,
            name,
            state: RoomState::default(),
            faces,
            own_face: Arc::default(),
            films: false,
            speaks: false,
            wrote: VecDeque::new(),
            sees: false,
            sizes: BTreeMap::new(),
            sized: None,
            fitted: None,
            draws_pointer: false,
            waits: false,
        });
        self.open_room_stream();
    }

    /// Opens the stream of the room's session, in place of the one there was.
    fn open_room_stream(&mut self) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        inside.waits = false;
        let (stream, session) = (inside.ticket.stream(), inside.ticket.link.session());
        let session = session.to_owned();
        self.stream_from(stream);
        self.active_sealskin_session_id = Some(session);
    }

    /// Ends and opens streams by `change` while the user stays where they are in the room: what they have
    /// open stays open, and what they type goes on going there and not to the session.
    fn stay_in_room(&mut self, change: impl FnOnce(&mut Self)) {
        let behind = self.mode == FrontMode::Hub;
        let state = &self.ui.state;
        let (open, owner) = (state.dashboard_open, state.snapshot.input_ownership);
        change(self);
        if behind {
            self.mode = FrontMode::Hub;
        } else if self.rooms.inside.is_some() {
            let state = &mut self.ui.state;
            (state.dashboard_open, state.snapshot.input_ownership) = (open, owner);
            // The hub would cover the room while it is another.
            state.snapshot.status = ConnectionStatus::Reconnecting;
        }
    }

    /// Takes the end of the room's stream, which is opened again in a moment; false where there is no
    /// room around the session, whose end is then the whole of it.
    pub(super) fn room_lost_stream(&mut self) -> bool {
        if self.rooms.inside.is_none() {
            return false;
        }
        self.stay_in_room(|front| {
            front.end_session(if front.mode == FrontMode::Hub {
                FrontMode::Hub
            } else {
                FrontMode::Connecting
            });
        });
        self.ui.state.snapshot.status = ConnectionStatus::Reconnecting;
        self.ui.state.say_lost(true);
        if let Some(inside) = &mut self.rooms.inside
            && !std::mem::replace(&mut inside.waits, true)
        {
            let (tells, visit) = (self.rooms.tells.clone(), self.rooms.visit);
            self.runtime.spawn(async move {
                tokio::time::sleep(AGAIN).await;
                let _ = tells.send((visit, Told::Again)).await;
            });
        }
        true
    }

    /// Leaves the room, or its door.
    pub(super) fn leave_room(&mut self) {
        self.rooms.visit += 1;
        (self.rooms.door, self.rooms.unnamed) = (None, None);
        if self.rooms.inside.take().is_some() {
            self.film_for_room(None);
            self.room_mic.turn(None);
            self.voices.keep(BTreeSet::new());
            self.ui.state.leave_room();
        }
    }

    /// Hears what the tasks of the room tell, and returns whether the interface changed by it.
    pub(super) fn tend_room(&mut self) -> bool {
        let mut changed = false;
        // As many as the channel holds: more wake this thread again.
        for _ in 0..256 {
            let Ok((visit, told)) = self.rooms.told.try_recv() else {
                break;
            };
            if visit != self.rooms.visit {
                continue;
            }
            changed = true;
            match told {
                Told::Door(link, ticket) => {
                    if let Ok(ticket) = &*ticket {
                        self.rooms.keep(&link, &ticket.link);
                    }
                    self.at_door(*ticket);
                }
                Told::Says(says) => self.hear_room(says),
                Told::Speaks(who) => self.light_room(&who),
                Told::Faces => self.show_faces(),
                Told::Again => {
                    if self
                        .rooms
                        .inside
                        .as_ref()
                        .is_some_and(|inside| inside.waits)
                    {
                        self.stay_in_room(Self::open_room_stream);
                    }
                }
            }
        }
        self.tell_size(false);
        let sees = self.sees_faces();
        if self.rooms.inside.as_ref().is_some_and(|i| i.sees != sees) {
            self.attend();
        }
        if changed {
            self.ui.mark_dirty();
        }
        changed
    }

    /// Whether cameras can be seen now: in the room's view, or over the stream.
    fn sees_faces(&self) -> bool {
        let state = &self.ui.state;
        let room = state.room.as_ref();
        state.dashboard_open || room.is_some_and(|room| !room.faces_hidden)
    }

    /// Hears and looks at those its user wants to, of the others who are there.
    fn attend(&mut self) {
        let sees = self.sees_faces();
        let (Some(inside), Some(room)) = (&mut self.rooms.inside, &self.ui.state.room) else {
            return;
        };
        let others = |off: &BTreeSet<String>| -> BTreeSet<u64> {
            let people = inside.state.people.iter();
            let people = people.filter(|p| p.token != room.me && !off.contains(&p.token));
            people
                .filter_map(|person| Some(person.id?.into()))
                .collect()
        };
        self.voices.keep(others(&room.muted));
        let seen = if sees {
            others(&room.hidden)
        } else {
            BTreeSet::new()
        };
        inside.faces.watch(seen);
        inside.sees = sees;
    }

    /// Lights those who speak.
    fn light_room(&mut self, who: &BTreeSet<u64>) {
        let (Some(inside), Some(room)) = (&self.rooms.inside, &mut self.ui.state.room) else {
            return;
        };
        for person in &mut room.people {
            let id = inside
                .state
                .person(&person.token)
                .and_then(|known| known.id);
            person.speaks = id.is_some_and(|id| who.contains(&id.into()));
        }
    }

    /// Shows the pictures there are of the cameras.
    fn show_faces(&mut self) {
        let Some(inside) = &self.rooms.inside else {
            return;
        };
        let faces = inside.faces.take();
        for person in &inside.state.people {
            let face = person.id.and_then(|id| faces.get(&id.into()));
            if let Some(face) = face.filter(|_| person.camera) {
                let pixels = face.pixels.clone();
                let (who, size) = (&person.token, (face.width, face.height));
                self.ui.state.set_room_face(who, size.0, size.1, pixels);
            }
        }
        let face = inside.own_face.lock().take();
        let own = inside.ticket.token();
        if let Some(face) = face.filter(|_| inside.state.person(own).is_some_and(|own| own.camera))
        {
            let (width, height) = (face.width, face.height);
            self.ui.state.set_room_face(own, width, height, face.pixels);
        }
    }

    /// Shows the room the user's own camera, or no more.
    pub(super) fn turn_room_camera(&mut self, on: bool) {
        let (Some(inside), Some(room)) = (&self.rooms.inside, &mut self.ui.state.room) else {
            return;
        };
        if std::mem::replace(&mut room.camera, on) == on {
            return;
        }
        let shows = on.then(|| {
            let (tells, visit) = (self.rooms.tells.clone(), self.rooms.visit);
            let outbox = Arc::clone(&inside.handle.outbox);
            let (own, shown) = (Mutex::<OwnFace>::default(), Arc::clone(&inside.own_face));
            let shows = move |raw: &RawPicture<'_>| {
                if outbox.is_behind() {
                    return Ok(());
                }
                let (face, frame) = own.lock().take(raw)?;
                outbox.picture(frame);
                if shown.lock().replace(face).is_none() {
                    let _ = tells.try_send((visit, Told::Faces));
                }
                Ok(())
            };
            Arc::new(shows) as camera::uplink::Shows
        });
        self.film_for_room(shows);
        self.ui.mark_dirty();
    }

    /// Tells the room that the user's own camera is on or off, where that changed: it is off in the hub
    /// and while the program is put away, and the others are to see no picture that stands still.
    pub(super) fn tell_room_camera(&mut self, on: bool) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        if std::mem::replace(&mut inside.films, on) != on {
            *inside.own_face.lock() = None;
            let _ = inside.handle.ask(Ask::Camera(on));
        }
    }

    /// Has the room hear the user's microphone, or no more.
    pub(super) fn turn_room_mic(&mut self, on: bool) {
        let Some(room) = self.ui.state.room.as_deref_mut() else {
            return;
        };
        if std::mem::replace(&mut room.mic, on) == on {
            return;
        }
        self.tend_room_mic();
        self.ui.mark_dirty();
    }

    /// Opens and closes the microphone for the room as its user has it, and tells the room. A phone hears
    /// nothing for a program that is out of sight, or stops it, so it is off meanwhile for all to see.
    pub(super) fn tend_room_mic(&mut self) {
        let (Some(inside), Some(room)) = (&mut self.rooms.inside, &self.ui.state.room) else {
            return;
        };
        let on = room.mic && !self.capture.is_put_away();
        if std::mem::replace(&mut inside.speaks, on) == on {
            return;
        }
        let _ = inside.handle.ask(Ask::Microphone(on));
        self.room_mic.turn(on.then(|| {
            let outbox = Arc::clone(&inside.handle.outbox);
            let mut gate = Gate::default();
            // The one before the first that passes has the beginning of its word.
            let mut before: Option<Bytes> = None;
            let hears = move |sound: &[f32], packet: &Bytes| {
                if !gate.hear(sound) {
                    before = Some(packet.clone());
                    return;
                }
                if let Some(before) = before.take() {
                    outbox.sound(before);
                }
                outbox.sound(packet.clone());
            };
            Box::new(hears) as TakesVoice
        }));
    }

    /// Ends the room with a word on why.
    fn room_ended(&mut self, level: ToastLevel, key: &str) {
        self.disconnect();
        self.notice(level, key, "");
    }

    fn hear_room(&mut self, says: RoomSays) {
        match says {
            RoomSays::Opened => self.room_opened(),
            RoomSays::Lost => {
                if let Some(room) = self.ui.state.room.as_deref_mut() {
                    room.connected = false;
                }
            }
            RoomSays::Elsewhere => self.room_ended(ToastLevel::Warn, "room.elsewhere"),
            RoomSays::Over | RoomSays::Heard(Heard::Ended) => {
                self.room_ended(ToastLevel::Info, "room.ended");
            }
            RoomSays::Heard(Heard::Full) => self.room_ended(ToastLevel::Warn, "room.full"),
            RoomSays::Heard(heard) => self.heard_in_room(heard),
        }
    }

    fn room_opened(&mut self) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        inside.sized = None;
        if let Some(name) = &inside.name {
            let _ = inside.handle.ask(Ask::Name(name.clone()));
        }
        if inside.ticket.permission == Permission::Controller {
            if inside.ticket.rules.app_switcher {
                let _ = inside.handle.ask(Ask::Apps);
            }
            let _ = inside.handle.ask(Ask::Sizes);
        }
        if let Some(room) = self.ui.state.room.as_deref_mut() {
            room.connected = true;
            if inside.films {
                let _ = inside.handle.ask(Ask::Camera(true));
            }
            if inside.speaks {
                let _ = inside.handle.ask(Ask::Microphone(true));
            }
        }
        self.tell_size(true);
    }

    /// Tells the room how large this window shows the stream, where that changed or the room asks.
    fn tell_size(&mut self, asked: bool) {
        let connected = self
            .ui
            .state
            .room
            .as_ref()
            .is_some_and(|room| room.connected);
        // The window's own, which the stream may have another than.
        let (width, height) = self.window.aligned_stream_size();
        let size = (width, height, self.window.scale_factor);
        let Some(inside) = self.rooms.inside.as_mut().filter(|_| connected) else {
            return;
        };
        let is_told = |(told, at): (_, Instant)| told == size || at.elapsed() < SIZED;
        if asked || !inside.sized.is_some_and(is_told) {
            inside.sized = Some((size, Instant::now()));
            let (width, height, scale) = size;
            let _ = inside.handle.ask(Ask::Size {
                width,
                height,
                scale,
            });
        }
    }

    fn heard_in_room(&mut self, heard: Heard) {
        match heard {
            Heard::State(state) => self.take_room_state(state),
            Heard::Chat(line) => self.take_chat(line),
            Heard::Joined(name) => self.note_in_room("room.joined", &[("username", &name)]),
            Heard::Left(name) => self.note_in_room("room.left", &[("username", &name)]),
            Heard::Renamed { from, to } => {
                let names = [("old_username", from.as_str()), ("new_username", &to)];
                self.note_in_room("room.renamed", &names);
            }
            Heard::Changed(says) => self.add_note(says),
            Heard::AsksSizes => self.tell_size(true),
            Heard::Size(size) => {
                if let Some(inside) = &mut self.rooms.inside
                    && inside.state.person(&size.token).is_some()
                {
                    inside.sizes.insert(size.token.clone(), size);
                }
                self.fit_room(false);
            }
            Heard::Apps(apps) => {
                self.take_logos(&apps);
                if let Some(room) = self.ui.state.room.as_deref_mut() {
                    let entry = |app: room::RoomApp| RoomAppEntry {
                        id: app.id,
                        name: app.name,
                        running: app.running,
                        active: app.active,
                        waits: false,
                    };
                    room.apps = apps.into_iter().map(entry).collect();
                }
            }
            Heard::Switched(name) => {
                self.note_in_room("room.switched", &[("app_name", &name)]);
                self.stay_in_room(Self::open_room_stream);
                if let Some(inside) = &self.rooms.inside
                    && inside.ticket.permission == Permission::Controller
                {
                    let _ = inside.handle.ask(Ask::Apps);
                }
            }
            Heard::Failed(why) => {
                if let Some(room) = self.ui.state.room.as_deref_mut() {
                    room.apps.iter_mut().for_each(|app| app.waits = false);
                }
                let why = clean_to(&why, 300);
                self.notice(ToastLevel::Error, "client.failed", &why);
            }
            Heard::DrawPointer(on) => self.draw_pointer_in_room(on),
            Heard::Full | Heard::Ended => {}
        }
    }

    fn take_room_state(&mut self, state: RoomState) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        inside
            .sizes
            .retain(|token, _| state.person(token).is_some());
        let people = state.people.iter().map(person_of).collect();
        self.ui.state.set_room_people(people);
        if let Some(room) = self.ui.state.room.as_deref_mut() {
            room.speaker.clone_from(&state.speaker);
            let is_there = |who: &String| state.person(who).is_some();
            room.muted.retain(is_there);
            room.hidden.retain(is_there);
        }
        let own = inside.ticket.token();
        let plays = |person: &Person| person.online && person.has_input && person.token != own;
        let is_played = state.people.iter().any(plays);
        inside.state = state;
        if !is_played {
            self.draw_pointer_in_room(false);
        }
        self.attend();
        self.fit_room(false);
    }

    /// Puts the pointer into the picture for somebody who plays with theirs locked, and takes it out
    /// again. The host's window alone can have that done.
    fn draw_pointer_in_room(&mut self, on: bool) {
        if let Some(inside) = &mut self.rooms.inside
            && inside.ticket.permission == Permission::Controller
            && std::mem::replace(&mut inside.draws_pointer, on) != on
        {
            self.draw_pointer_for_others(on);
        }
    }

    /// The window the stream is to fit, of somebody else who holds the mouse and the keyboard.
    fn window_of_holder(&self) -> Option<DisplayGeometry> {
        let (inside, room) = (self.rooms.inside.as_ref()?, self.ui.state.room.as_deref()?);
        if !room.can.follow_size || room.size_kept {
            return None;
        }
        let holds = |person: &&Person| person.online && person.has_input;
        let holder = inside.state.people.iter().find(holds)?;
        let size = inside.sizes.get(&holder.token)?;
        (holder.token != inside.ticket.token()).then(|| {
            DisplayGeometry::from_physical(PRIMARY_DISPLAY_ID, size.width, size.height, size.scale)
        })
    }

    /// Gives the stream the size of the window of whoever holds the mouse and the keyboard, where that
    /// is another than it has, or the stream is `anew`.
    pub(super) fn fit_room(&mut self, anew: bool) {
        let wanted = self.window_of_holder();
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        let before = std::mem::replace(&mut inside.fitted, wanted.clone());
        if before == wanted && !anew {
            return;
        }
        if let Some(window) = wanted {
            let (width, height) = window.aligned_stream_size();
            self.send_control(encoder::resize(width, height));
            self.send_control(encoder::scaling_dpi(window.scaling_dpi));
        } else if before.is_some() {
            self.ask_own_size();
        }
    }

    /// Whether the stream has the size of somebody else's window.
    pub(super) fn is_fitted_to_another(&self) -> bool {
        let inside = self.rooms.inside.as_ref();
        inside.is_some_and(|inside| inside.fitted.is_some())
    }

    /// Reads the pictures of the room's applications that came with their names.
    fn take_logos(&mut self, apps: &[room::RoomApp]) {
        let listed: BTreeSet<String> = apps.iter().map(|app| logo_of(&app.id)).collect();
        self.ui.state.keep_room_logos(&listed);
        let known = |app: &&room::RoomApp| self.ui.state.hub_app_logo(&logo_of(&app.id)).is_some();
        let new = apps.iter().filter(|app| !known(app));
        let new = new.filter(|app| app.logo.starts_with("data:"));
        let new: Vec<(String, String)> = new
            .map(|app| (logo_of(&app.id), app.logo.clone()))
            .collect();
        if new.is_empty() {
            return;
        }
        let tx = self.sealskin_tx.clone();
        self.runtime.spawn_blocking(move || {
            for (app_id, logo) in new {
                match small_picture(logo.as_bytes(), MAX_LOGO_WIDTH) {
                    Ok((width, height, rgba)) => {
                        let _ = tx.blocking_send(SealSkinUpdate::AppLogoDecoded {
                            app_id,
                            width,
                            height,
                            rgba,
                        });
                    }
                    Err(err) => log::debug!(target: "room", "a logo is left out: {err}"),
                }
            }
        });
    }

    fn take_chat(&mut self, line: room::ChatLine) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        // The room says a line's author by their name alone, which others may take. So it is the user's own
        // where they wrote it too.
        let own = inside.state.person(inside.ticket.token());
        let wrote = inside.wrote.iter().position(|wrote| *wrote == line.text);
        let wrote = wrote.filter(|_| own.is_some_and(|own| own.name == line.from));
        let own = wrote.is_some_and(|at| inside.wrote.remove(at).is_some());
        let looks = self.ui.state.dashboard_open;
        let Some(room) = self.ui.state.room.as_deref_mut() else {
            return;
        };
        let answered = line.answers.as_deref().and_then(|id| room.line(id));
        let answers = answered.map(|line| (line.from.clone(), line.text.clone()));
        let peek = format!(
            "{}: {}",
            clean_to(&line.from, 60),
            clean_to(&line.text, PEEK)
        );
        room.add(RoomLine {
            id: line.id,
            from: line.from,
            text: line.text,
            own,
            answers,
        });
        if own {
            return;
        }
        room.unread = (room.unread + 1).min(REMEMBERED);
        if !looks && self.mode != FrontMode::Hub {
            let toast = self.ui.state.push_toast(ToastLevel::Info, peek, PEEKS);
            let toasts = &mut self.ui.state.toasts;
            if let Some(toast) = toasts.iter_mut().find(|held| held.id == toast) {
                toast.offer = Some(("room.answer".to_owned(), show()));
            }
        }
    }

    /// Adds what the room says of itself to the chat.
    fn note_in_room(&mut self, key: &str, vars: &[(&str, &str)]) {
        self.add_note(self.ui.state.translator().t_fmt(key, vars));
    }

    fn add_note(&mut self, text: String) {
        if let Some(room) = self.ui.state.room.as_deref_mut() {
            room.add(RoomLine {
                text,
                ..RoomLine::default()
            });
        }
    }

    /// Does what the interface asks of the room.
    pub(super) fn ask_room(&mut self, asked: RoomAsk) {
        let Some(inside) = &mut self.rooms.inside else {
            return;
        };
        let ask = match asked {
            RoomAsk::Show => {
                for command in selkies_ui::act::open_room(&mut self.ui.state) {
                    self.execute_ui_command(command);
                }
                self.ui.write_in(LINE);
                self.ui.mark_dirty();
                return;
            }
            RoomAsk::Name(_) => {
                let Some(name) = self.room_name() else {
                    return;
                };
                if let Some(inside) = &mut self.rooms.inside {
                    inside.name = Some(name.clone());
                }
                Ask::Name(name)
            }
            RoomAsk::Say { text, answers } => {
                if inside.wrote.len() >= MOST_WRITTEN {
                    inside.wrote.pop_front();
                }
                inside.wrote.push_back(room::words::line_of(&text));
                Ask::Say { text, answers }
            }
            RoomAsk::Pad { pad, to } => match to {
                Some(to) => Ask::GivePad { to, pad },
                None => Ask::TakePad(pad),
            },
            RoomAsk::GiveInput(to) => Ask::GiveInput(to),
            RoomAsk::Speaker(who) => Ask::Speaker(who),
            RoomAsk::SwitchApp(app) => Ask::SwitchTo(app),
            RoomAsk::StopApp(app) => Ask::Stop(app),
            RoomAsk::RestartApp(app) => Ask::Restart(app),
            RoomAsk::CopyInvite { takes_part } => {
                let invites = &inside.ticket.invites;
                let link = if takes_part {
                    &invites.participant
                } else {
                    &invites.viewer
                };
                if let Some(link) = link.as_ref().map(RoomLink::to_url) {
                    self.clipboard.put_text(link);
                    self.notice(ToastLevel::Success, "room.copied", "");
                }
                return;
            }
            RoomAsk::Mute { .. } | RoomAsk::Hide { .. } | RoomAsk::ShowFaces(_) => {
                self.attend();
                return;
            }
            RoomAsk::Camera(on) => {
                self.turn_room_camera(on);
                return;
            }
            RoomAsk::Microphone(on) => {
                self.turn_room_mic(on);
                return;
            }
            RoomAsk::KeepSize(_) => {
                self.fit_room(false);
                return;
            }
        };
        let taken = self
            .rooms
            .inside
            .as_ref()
            .is_some_and(|inside| inside.handle.ask(ask));
        if !taken {
            self.notice(ToastLevel::Warn, "room.lost", "");
        }
    }
}

#[cfg(test)]
mod tests;
