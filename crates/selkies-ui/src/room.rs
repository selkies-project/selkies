/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A room around the session, as the host program last told of it: who is in it, what was said there,
//! and what its user may do ([`crate::panels::room`] shows it).
//!
//! A person's name and a line of chat are a stranger's words. They are kept as they came and pass
//! [`crate::tree::clean`] on their way into a node; how many there are of each is the host's to bound,
//! but for the chat, of which [`MOST_LINES`] stay.

use std::collections::{BTreeSet, VecDeque};

use crate::contract::{RoomAsk, UiCommand};

/// The lines of the chat that are kept: more of them make every frame longer.
pub const MOST_LINES: usize = 60;
/// The fields of the line that is written, of the user's name, and of the name given at the door.
pub const LINE: &str = "room:line";
pub const NAME: &str = "room:name";

/// What somebody is in a room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum RoomRole {
    /// Who started it and hands out its input.
    Host,
    /// Who may be given input.
    Participant,
    /// Who watches.
    #[default]
    Viewer,
}

/// What the room's rules leave to do in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a feature the server's administrator turns on or off"
)]
pub struct RoomCan {
    pub chat: bool,
    /// See the others' cameras, and hear them.
    pub cameras: bool,
    pub microphones: bool,
    /// Be seen by the user's own camera, and heard.
    pub show: bool,
    pub speak: bool,
    pub apps: bool,
    pub pads: bool,
    pub input: bool,
    /// Have the stream's size follow who holds the input.
    pub follow_size: bool,
}

/// Somebody in the room.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoomPerson {
    /// By which the room knows them.
    pub token: String,
    pub name: String,
    pub role: RoomRole,
    pub online: bool,
    pub has_input: bool,
    /// The gamepads they hold, from 1 on.
    pub pads: Vec<u8>,
    pub camera: bool,
    pub mic: bool,
    /// Whether they are heard to speak now.
    pub speaks: bool,
    /// The last picture of their camera: a texture, and its size.
    pub face: Option<(u32, [u32; 2])>,
}

/// A line of the chat, or something the room says of itself, which is nobody's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomLine {
    /// By which another line answers it; empty for what the room says.
    pub id: String,
    pub from: String,
    pub text: String,
    /// Whether its user wrote it.
    pub own: bool,
    /// Who wrote the line it answers, and that line.
    pub answers: Option<(String, String)>,
}

/// An application the host may have the room see.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomAppEntry {
    pub id: String,
    pub name: String,
    pub running: bool,
    pub active: bool,
    /// Whether the server was asked to start, switch, or stop it and has not answered.
    pub waits: bool,
}

/// A room as its user sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Room {
    /// The user's own token.
    pub me: String,
    pub role: RoomRole,
    pub can: RoomCan,
    /// The host first.
    pub people: Vec<RoomPerson>,
    /// Whom alone the room hears.
    pub speaker: Option<String>,
    /// Whose voice and whose camera the user turned off here.
    pub muted: BTreeSet<String>,
    pub hidden: BTreeSet<String>,
    pub lines: VecDeque<RoomLine>,
    /// The line that the one being written answers.
    pub answers: Option<String>,
    /// The lines that came since the user looked last.
    pub unread: usize,
    /// Whether there is a link for somebody who takes part, and for somebody who watches.
    pub invites: (bool, bool),
    pub apps: Vec<RoomAppEntry>,
    /// Whether the user's own camera and microphone are on in the room.
    pub camera: bool,
    pub mic: bool,
    /// Whether the connection to the room stands.
    pub connected: bool,
    /// Whether the host keeps the stream at its own size, whoever holds the input.
    pub size_kept: bool,
    /// Whether the cameras are left out over the stream.
    pub faces_hidden: bool,
}

impl Room {
    /// Somebody by their token.
    #[must_use]
    pub fn person(&self, token: &str) -> Option<&RoomPerson> {
        self.people.iter().find(|person| person.token == token)
    }

    /// The user.
    #[must_use]
    pub fn own(&self) -> Option<&RoomPerson> {
        self.person(&self.me)
    }

    /// Who started the room.
    #[must_use]
    pub fn host(&self) -> Option<&RoomPerson> {
        self.people
            .iter()
            .find(|person| person.role == RoomRole::Host)
    }

    /// Who is there, and the host whether or not.
    pub fn present(&self) -> impl Iterator<Item = &RoomPerson> {
        let is_shown = |person: &&RoomPerson| person.online || person.role == RoomRole::Host;
        self.people.iter().filter(is_shown)
    }

    /// Whether the user sees the camera of `person`.
    #[must_use]
    pub fn sees(&self, person: &RoomPerson) -> bool {
        person.camera && person.face.is_some() && !self.hidden.contains(&person.token)
    }

    /// Adds a line to the chat, and lets go of the oldest where there are too many.
    pub fn add(&mut self, line: RoomLine) {
        if self.lines.len() >= MOST_LINES
            && let Some(gone) = self.lines.pop_front()
            && self.answers.as_ref() == Some(&gone.id)
        {
            self.answers = None;
        }
        self.lines.push_back(line);
    }

    /// The line called `id`, while it is kept.
    #[must_use]
    pub fn line(&self, id: &str) -> Option<&RoomLine> {
        self.lines.iter().rev().find(|line| line.id == id)
    }

    /// Does what the name of one of the room's controls stands for, as [`crate::act::named`] does,
    /// with what is written in the fields [`LINE`] and [`NAME`]. What of them is done with is to be
    /// emptied is told by the second value.
    pub(crate) fn act(
        &mut self,
        name: &str,
        line: &str,
        own_name: &str,
    ) -> (Option<RoomAsk>, Option<&'static str>) {
        let flip = |of: &mut BTreeSet<String>, who: &str| {
            let off = !of.remove(who);
            if off {
                of.insert(who.to_owned());
            }
            off
        };
        let after = |prefix: &str| name.strip_prefix(prefix);
        let asks = |ask| (Some(ask), None);
        match name {
            "say" => {
                let text = line.trim();
                if text.is_empty() || !self.connected {
                    return (None, None);
                }
                let say = RoomAsk::Say {
                    text: text.to_owned(),
                    answers: self.answers.take(),
                };
                return (Some(say), Some(LINE));
            }
            "answer:none" => self.answers = None,
            "rename" => {
                let name = own_name.trim();
                let same = self.own().is_some_and(|own| own.name == name);
                if !name.is_empty() && !same {
                    return asks(RoomAsk::Name(name.to_owned()));
                }
            }
            "camera" => return asks(RoomAsk::Camera(!self.camera)),
            "mic" => return asks(RoomAsk::Microphone(!self.mic)),
            "faces" => {
                self.faces_hidden = !self.faces_hidden;
                return asks(RoomAsk::ShowFaces(!self.faces_hidden));
            }
            "size" => {
                self.size_kept = !self.size_kept;
                return asks(RoomAsk::KeepSize(self.size_kept));
            }
            "invite:participant" => return asks(RoomAsk::CopyInvite { takes_part: true }),
            "invite:viewer" => return asks(RoomAsk::CopyInvite { takes_part: false }),
            "input:back" => return asks(RoomAsk::GiveInput(None)),
            _ => {}
        }
        if let Some(id) = after("answer:") {
            self.answers = self.line(id).map(|line| line.id.clone());
        } else if let Some(who) = after("mute:") {
            let off = flip(&mut self.muted, who);
            let who = who.to_owned();
            return asks(RoomAsk::Mute { who, off });
        } else if let Some(who) = after("hide:") {
            let off = flip(&mut self.hidden, who);
            let who = who.to_owned();
            return asks(RoomAsk::Hide { who, off });
        } else if let Some(who) = after("input:") {
            return asks(RoomAsk::GiveInput(Some(who.to_owned())));
        } else if let Some(who) = after("speaker:") {
            let named = self.speaker.as_deref() == Some(who);
            return asks(RoomAsk::Speaker((!named).then(|| who.to_owned())));
        } else if let Some((pad, who)) = after("pad:").and_then(|rest| rest.split_once(':')) {
            let Ok(pad) = pad.parse::<u8>() else {
                return (None, None);
            };
            let holds = self.person(who).is_some_and(|p| p.pads.contains(&pad));
            let to = (!holds).then(|| who.to_owned());
            return asks(RoomAsk::Pad { pad, to });
        }
        for (verb, ask) in [
            ("app:see:", RoomAsk::SwitchApp as fn(String) -> RoomAsk),
            ("app:stop:", RoomAsk::StopApp),
            ("app:restart:", RoomAsk::RestartApp),
        ] {
            if let Some(id) = after(verb) {
                if let Some(app) = self.apps.iter_mut().find(|app| app.id == id) {
                    app.waits = true;
                }
                return asks(ask(id.to_owned()));
            }
        }
        (None, None)
    }
}

/// By which the logo of a room's application is kept among those of the hub, whose server may be another.
#[must_use]
pub fn logo_of(app_id: &str) -> String {
    format!("room:{app_id}")
}

/// Whether an id is one of those.
#[must_use]
pub fn is_logo(id: &str) -> bool {
    id.starts_with("room:")
}

/// The command that shows the room, for a notice of it.
#[must_use]
pub const fn show() -> UiCommand {
    UiCommand::Room(RoomAsk::Show)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room() -> Room {
        let person = |token: &str, role, pads: &[u8]| RoomPerson {
            token: token.to_owned(),
            name: token.to_uppercase(),
            role,
            online: true,
            pads: pads.to_vec(),
            ..RoomPerson::default()
        };
        Room {
            me: "me".to_owned(),
            people: vec![
                person("me", RoomRole::Host, &[]),
                person("ann", RoomRole::Participant, &[2]),
            ],
            connected: true,
            ..Room::default()
        }
    }

    #[test]
    fn a_line_answers_the_one_that_was_picked_once() {
        let mut room = room();
        room.add(RoomLine {
            id: "7-a".to_owned(),
            ..RoomLine::default()
        });
        assert_eq!(room.act("answer:7-a", "", ""), (None, None));
        assert_eq!(room.act("say", "   ", ""), (None, None), "nothing to say");
        let said = |text: &str, answers: Option<&str>| {
            let ask = RoomAsk::Say {
                text: text.to_owned(),
                answers: answers.map(str::to_owned),
            };
            (Some(ask), Some(LINE))
        };
        assert_eq!(room.act("say", " yes ", ""), said("yes", Some("7-a")));
        assert_eq!(room.act("say", "no", ""), said("no", None));
        room.connected = false;
        assert_eq!(
            room.act("say", "no", ""),
            (None, None),
            "what was typed stays"
        );
    }

    #[test]
    fn a_pad_goes_to_who_has_it_not_and_comes_back_from_who_has() {
        let mut room = room();
        let pad = |pad, to: Option<&str>| {
            let to = to.map(str::to_owned);
            (Some(RoomAsk::Pad { pad, to }), None)
        };
        assert_eq!(room.act("pad:1:ann", "", ""), pad(1, Some("ann")));
        assert_eq!(room.act("pad:2:ann", "", ""), pad(2, None));
        assert_eq!(room.act("pad:x:ann", "", ""), (None, None));
    }

    #[test]
    fn the_chat_keeps_its_newest_lines() {
        let mut room = room();
        for n in 0..MOST_LINES + 5 {
            room.add(RoomLine {
                id: n.to_string(),
                ..RoomLine::default()
            });
            if n == 3 {
                room.answers = Some("3".to_owned());
            }
        }
        assert_eq!(room.lines.len(), MOST_LINES);
        assert_eq!(room.lines[0].id, "5");
        assert_eq!(room.answers, None, "a line that is gone is not answered");
    }
}
