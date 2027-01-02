/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What is said on a room's socket, in both directions.
//!
//! The server tags what it says by `type` and hears an `action` with its fields beside it. What a
//! newer server says that this one does not know is no error: [`Heard::read`] leaves it out.

use serde_json::{Map, Value, json};

use super::media::PublicId;

/// The gamepads a session has.
pub const SLOTS: u8 = 4;
/// The longest name somebody may give themselves, in characters, and the longest line of chat.
pub const LONGEST_NAME: usize = 25;
pub const LONGEST_LINE: usize = 500;

/// What is kept of a server's lists and words, which are far shorter on one that means well.
const MOST_PEOPLE: usize = 1_024;
const MOST_APPS: usize = 1_024;
const MOST_TOKEN: usize = 256;
const MOST_WORDS: usize = 2_000;
/// A picture of 512 KiB in base64.
const MOST_LOGO: usize = 700_000;

/// What somebody is in a room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Permission {
    /// Who started it, and hands out its input.
    Controller,
    /// Who may be given input, and has a camera and a microphone.
    Participant,
    /// Who watches and chats.
    #[default]
    ReadOnly,
}

impl Permission {
    fn read(word: Option<&Value>) -> Self {
        match word.and_then(Value::as_str) {
            Some("controller") => Self::Controller,
            // A record of a server from before there were viewers names none.
            Some("participant") | None => Self::Participant,
            Some(_) => Self::ReadOnly,
        }
    }
}

/// What the administrator lets a room do, which holds for as long as it is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a switch of the server's collaboration profile"
)]
pub struct Rules {
    pub chat: bool,
    pub webcams: bool,
    pub microphones: bool,
    pub app_switcher: bool,
    pub gamepads: bool,
    pub input_handoff: bool,
    /// Whether the stream's size follows who holds the mouse and the keyboard.
    pub size_follows: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            chat: true,
            webcams: true,
            microphones: true,
            app_switcher: true,
            gamepads: true,
            input_handoff: true,
            size_follows: true,
        }
    }
}

impl Rules {
    /// The rules of a room's page; one that a server does not name is on.
    #[must_use]
    pub fn read(rules: Option<&Value>) -> Self {
        let on = |name: &str| rules.and_then(|rules| rules.get(name)) != Some(&Value::Bool(false));
        Self {
            chat: on("chat"),
            webcams: on("webcams"),
            microphones: on("microphones"),
            app_switcher: on("app_switcher"),
            gamepads: on("gamepads"),
            input_handoff: on("input_handoff"),
            size_follows: rules
                .and_then(|rules| rules.get("resolution"))
                .and_then(Value::as_str)
                != Some("controller"),
        }
    }
}

/// Somebody in a room.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Person {
    /// By which the room knows them: their own token to themselves and to the host, and an alias to
    /// everybody else.
    pub token: String,
    pub name: String,
    pub permission: Permission,
    pub online: bool,
    /// The id their packets come under while they are there.
    pub id: Option<PublicId>,
    /// Whether they hold the mouse and the keyboard.
    pub has_input: bool,
    /// The gamepads they hold, from 1 on.
    pub pads: Vec<u8>,
    pub camera: bool,
    pub mic: bool,
}

impl Person {
    fn read(person: &Value) -> Option<Self> {
        let on = |name: &str| person.get(name) == Some(&Value::Bool(true));
        let pad = |pad: &Value| {
            let pad = pad.as_u64().and_then(|pad| u8::try_from(pad).ok())?;
            (1..=SLOTS).contains(&pad).then_some(pad)
        };
        let mut pads: Vec<u8> = match person.get("slot") {
            Some(Value::Array(pads)) => pads
                .iter()
                .take(usize::from(SLOTS))
                .filter_map(pad)
                .collect(),
            Some(one) => pad(one).into_iter().collect(),
            None => Vec::new(),
        };
        pads.sort_unstable();
        pads.dedup();
        Some(Self {
            token: token(person.get("token"))?,
            name: words(person.get("username"), LONGEST_NAME * 2),
            permission: Permission::read(person.get("permission")),
            online: on("online"),
            id: person
                .get("publicId")
                .and_then(Value::as_str)
                .and_then(PublicId::read),
            has_input: on("has_mk"),
            pads,
            camera: on("camera"),
            mic: on("mic"),
        })
    }
}

/// Everybody in a room, as the server tells it at each change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomState {
    /// The host first, and then in the order they came.
    pub people: Vec<Person>,
    /// Whom alone the room hears.
    pub speaker: Option<String>,
}

impl RoomState {
    /// Somebody by their token.
    #[must_use]
    pub fn person(&self, token: &str) -> Option<&Person> {
        self.people.iter().find(|person| person.token == token)
    }

    /// Who sent a packet.
    #[must_use]
    pub fn sender(&self, id: PublicId) -> Option<&Person> {
        self.people.iter().find(|person| person.id == Some(id))
    }

    /// Who started the room.
    #[must_use]
    pub fn host(&self) -> Option<&Person> {
        let is_host = |person: &&Person| person.permission == Permission::Controller;
        self.people.iter().find(is_host)
    }
}

/// A line of the chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatLine {
    pub id: String,
    /// The name its author had then.
    pub from: String,
    pub text: String,
    /// Milliseconds since 1970.
    pub at: u64,
    /// The line it answers.
    pub answers: Option<String>,
}

/// An application the host may switch the room to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomApp {
    pub id: String,
    pub name: String,
    pub running: bool,
    /// Whether it is the one the room sees.
    pub active: bool,
    /// Its picture: a path on the server, or the picture itself as a `data:` address.
    pub logo: String,
}

/// How large somebody's window is, in their screen's pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct PersonSize {
    pub token: String,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// What the server says.
#[derive(Clone, Debug, PartialEq)]
pub enum Heard {
    State(RoomState),
    Chat(ChatLine),
    /// Somebody came, by their name.
    Joined(String),
    Left(String),
    Renamed {
        from: String,
        to: String,
    },
    /// Input changed hands, in the server's own words.
    Changed(String),
    /// Everybody is to say how large their window is.
    AsksSizes,
    Size(PersonSize),
    Apps(Vec<RoomApp>),
    /// The room has another application now, whose stream is opened anew.
    Switched(String),
    /// The host is to draw the pointer into the picture, for somebody who cannot see it otherwise.
    DrawPointer(bool),
    /// What was asked for was not done, in the server's own words.
    Failed(String),
    /// No more people are let in.
    Full,
    /// The session is over.
    Ended,
}

impl Heard {
    /// Reads a message; `None` for one that says nothing here.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        let said: Value = serde_json::from_str(text).ok()?;
        let name = |key: &str| words(said.get(key), LONGEST_NAME * 2);
        let list = |key: &str| said.get(key).and_then(Value::as_array);
        Some(match said.get("type")?.as_str()? {
            "state_update" => {
                // The server lists whoever was ever there. Who is there is not to be cut off by them.
                let is_there = |one: &&Value| one.get("online") == Some(&Value::Bool(true));
                let mut listed: Vec<&Value> = list("viewers")?.iter().collect();
                if listed.len() > MOST_PEOPLE {
                    listed.sort_by_key(|one| !is_there(one));
                    listed.truncate(MOST_PEOPLE);
                }
                Self::State(RoomState {
                    people: listed.into_iter().filter_map(Person::read).collect(),
                    speaker: token(said.get("designated_speaker")),
                })
            }
            "chat_message" => Self::Chat(ChatLine {
                id: token(said.get("messageId"))?,
                from: name("sender"),
                text: words(said.get("message"), MOST_WORDS),
                at: said.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
                answers: token(said.get("replyTo")),
            }),
            "user_joined" => Self::Joined(name("username")),
            "user_left" => Self::Left(name("username")),
            "username_changed" => Self::Renamed {
                from: name("old_username"),
                to: name("new_username"),
            },
            "gamepad_change" | "mk_change" => Self::Changed(words(said.get("message"), MOST_WORDS)),
            "request_resolutions" => Self::AsksSizes,
            "resolution_update" => {
                let side = |key: &str| {
                    let side = said.get(key)?.as_f64()?;
                    (1.0..=16_384.0).contains(&side).then_some(side as u32)
                };
                let scale = said.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
                Self::Size(PersonSize {
                    token: token(said.get("token"))?,
                    width: side("width")?,
                    height: side("height")?,
                    scale: scale.clamp(0.25, 8.0) as f32,
                })
            }
            "app_list" => Self::Apps(
                list("apps")?
                    .iter()
                    .take(MOST_APPS)
                    .filter_map(app)
                    .collect(),
            ),
            "app_swapped" => Self::Switched(words(said.get("app_name"), 200)),
            "control" => {
                let payload = said.get("payload")?;
                (payload.get("action")?.as_str()? == "force_cursor_render").then(|| {
                    let on = payload.get("state");
                    Self::DrawPointer(matches!(on.and_then(Value::as_i64), Some(1..)))
                })?
            }
            "error" => Self::Failed(words(said.get("message"), MOST_WORDS)),
            "room_full" => Self::Full,
            "session_ended" => Self::Ended,
            _ => return None,
        })
    }
}

/// What a server calls somebody or something by, where it is one.
fn token(value: Option<&Value>) -> Option<String> {
    let token = value?.as_str()?;
    (!token.is_empty() && token.len() <= MOST_TOKEN).then(|| token.to_owned())
}

/// Somebody's words, cut where they are longer than they can be meant. What of them is shown is the
/// interface's to clean.
fn words(value: Option<&Value>, most: usize) -> String {
    let words = value.and_then(Value::as_str).unwrap_or_default();
    words.chars().take(most).collect()
}

fn app(app: &Value) -> Option<RoomApp> {
    let on = |name: &str| app.get(name) == Some(&Value::Bool(true));
    let logo = app.get("logo").and_then(Value::as_str).unwrap_or_default();
    Some(RoomApp {
        id: token(app.get("id"))?,
        name: words(app.get("name"), 200),
        running: on("running"),
        active: on("active"),
        logo: if logo.len() <= MOST_LOGO {
            logo.to_owned()
        } else {
            String::new()
        },
    })
}

/// A line of chat as it is sent and as the room says it.
#[must_use]
pub fn line_of(text: &str) -> String {
    let line: String = text.trim().chars().take(LONGEST_LINE).collect();
    line.trim_end().to_owned()
}

/// What is asked of the server. It hears those of the host from the host alone.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// A guest's new name, which it takes once in two seconds.
    Name(String),
    Say {
        text: String,
        answers: Option<String>,
    },
    Camera(bool),
    Microphone(bool),
    /// How large this window is, in the screen's pixels.
    Size {
        width: u32,
        height: u32,
        scale: f32,
    },
    /// The host gives somebody a gamepad beside those they have.
    GivePad {
        to: String,
        pad: u8,
    },
    /// The host takes a gamepad back from whoever holds it.
    TakePad(u8),
    /// The host gives somebody the mouse and the keyboard, or takes them back.
    GiveInput(Option<String>),
    /// The host has the room hear one person alone, or everybody.
    Speaker(Option<String>),
    /// The host wants to know how large everybody's window is.
    Sizes,
    Apps,
    /// The host has the room see this application, which is started where it does not run.
    SwitchTo(String),
    Restart(String),
    Stop(String),
}

impl Ask {
    /// The message, for somebody in `timezone`, which a started application is given.
    #[must_use]
    pub fn to_text(&self, timezone: Option<&str>) -> String {
        let (action, fields) = match self {
            Self::Name(name) => {
                let name: String = name.trim().chars().take(LONGEST_NAME).collect();
                ("set_username", json!({ "username": name }))
            }
            Self::Say { text, answers } => {
                let text = line_of(text);
                let mut fields = json!({ "message": text });
                if let Some(answers) = answers {
                    fields["replyTo"] = json!(answers);
                }
                ("send_chat_message", fields)
            }
            Self::Camera(on) => ("video_state", json!({ "state": on })),
            Self::Microphone(on) => ("audio_state", json!({ "state": on })),
            Self::Size {
                width,
                height,
                scale,
            } => (
                "client_resolution",
                json!({ "width": width, "height": height, "scale": scale }),
            ),
            Self::GivePad { to, pad } => {
                ("assign_slot", json!({ "viewer_token": to, "slot": pad }))
            }
            Self::TakePad(pad) => ("release_slot", json!({ "slot": pad })),
            Self::GiveInput(to) => ("assign_mk", json!({ "token": to })),
            Self::Speaker(who) => ("set_designated_speaker", json!({ "token": who })),
            Self::Sizes => ("request_resolutions", json!({})),
            Self::Apps => ("get_apps", json!({})),
            Self::SwitchTo(app) => ("swap_app", json!({ "app_id": app, "timezone": timezone })),
            Self::Restart(app) => (
                "restart_app",
                json!({ "app_id": app, "timezone": timezone }),
            ),
            Self::Stop(app) => ("stop_app", json!({ "app_id": app })),
        };
        let mut message = Map::new();
        message.insert("action".to_owned(), json!(action));
        if let Value::Object(fields) = fields {
            message.extend(fields);
        }
        Value::Object(message).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What SealSkin's server said to the host and to a guest of the same room.
    const RECORDED: &str = include_str!("recorded.jsonl");

    fn recorded(to: &str) -> Vec<Heard> {
        let lines = RECORDED
            .lines()
            .filter_map(|line| line.strip_prefix(to)?.strip_prefix(' '));
        // That a camera went on is said twice, and the state has it.
        let lines = lines.filter(|line| !line.contains(r#""type":"control""#));
        lines
            .map(|line| Heard::read(line).unwrap_or_else(|| panic!("{line}")))
            .collect()
    }

    #[test]
    fn who_is_there_is_not_cut_off_by_all_who_left() {
        let person = |n: usize, online: bool| json!({ "token": n.to_string(), "username": "a", "online": online });
        let gone = (0..3_000).map(|n| person(n, false));
        let viewers: Vec<Value> = gone.chain([person(9_999, true)]).collect();
        let said = json!({ "type": "state_update", "viewers": viewers });
        let Some(Heard::State(state)) = Heard::read(&said.to_string()) else {
            panic!("a state");
        };
        assert!(state.person("9999").is_some(), "the one who reads this");
        assert!(state.people.len() <= MOST_PEOPLE);
    }

    #[test]
    fn a_recorded_room_is_read_whole_by_its_host_and_its_guest() {
        let (host, guest) = (recorded("host"), recorded("guest"));
        let last = |heard: &[Heard]| {
            let mut states = heard.iter().rev().filter_map(|heard| match heard {
                Heard::State(state) => Some(state.clone()),
                _ => None,
            });
            states.next().expect("a state")
        };
        for heard in [&host, &guest] {
            assert!(
                heard
                    .iter()
                    .any(|h| matches!(h, Heard::Chat(line) if line.answers.is_some()))
            );
            assert!(heard.iter().any(|h| matches!(h, Heard::Changed(_))));
            assert!(heard.iter().any(|h| matches!(h, Heard::Renamed { .. })));
            assert!(heard.iter().any(|h| matches!(h, Heard::Size(_))));
        }
        assert!(host.iter().any(|h| matches!(h, Heard::Apps(_))));
        let (host, guest) = (last(&host), last(&guest));
        assert_eq!(host.people.len(), guest.people.len());
        assert_eq!(
            host.host().map(|h| h.permission),
            Some(Permission::Controller)
        );
        // To a guest everybody else's token is an alias, which the host is not told.
        let alias = |state: &RoomState| {
            let is_alias = |person: &&Person| person.token.starts_with("p-");
            state.people.iter().filter(is_alias).count()
        };
        assert_eq!(alias(&host), 0);
        assert_eq!(alias(&guest), guest.people.len() - 1);
    }

    #[test]
    fn a_person_holds_no_pad_one_or_several() {
        let pads = |slot: Value| {
            let person = json!({ "token": "t", "slot": slot });
            Person::read(&person).expect("a person").pads
        };
        assert!(pads(Value::Null).is_empty());
        assert_eq!(pads(json!(2)), [2]);
        assert_eq!(pads(json!([4, 1, 1])), [1, 4]);
        assert!(pads(json!([0, 5, -1, 1.5, "2", 300])).is_empty());
    }

    #[test]
    fn what_is_not_of_a_room_is_left_out() {
        for text in [
            "",
            "[]",
            "null",
            "{}",
            r#"{"type":7}"#,
            r#"{"type":"something_new"}"#,
            r#"{"type":"state_update"}"#,
            r#"{"type":"state_update","viewers":{}}"#,
            r#"{"type":"chat_message","message":"without an id"}"#,
            r#"{"type":"resolution_update","token":"t","width":0,"height":900}"#,
            r#"{"type":"resolution_update","token":"t","width":1e9,"height":900}"#,
            r#"{"type":"control","payload":{"action":"video_state","state":true}}"#,
        ] {
            assert_eq!(Heard::read(text), None, "{text}");
        }
    }

    #[test]
    fn what_a_server_says_has_an_end() {
        let people: Vec<Value> = (0..5_000)
            .map(|n| json!({ "token": format!("t{n}"), "username": "n".repeat(10_000) }))
            .collect();
        let text = json!({ "type": "state_update", "viewers": people }).to_string();
        let Some(Heard::State(state)) = Heard::read(&text) else {
            panic!("a state");
        };
        assert_eq!(state.people.len(), MOST_PEOPLE);
        assert_eq!(state.people[0].name.len(), LONGEST_NAME * 2);
        let long = json!({
            "type": "chat_message", "messageId": "1", "sender": "a", "message": "\u{d55c}".repeat(50_000),
        });
        let Some(Heard::Chat(line)) = Heard::read(&long.to_string()) else {
            panic!("a line");
        };
        assert_eq!(line.text.chars().count(), MOST_WORDS);
        let nameless = json!({ "type": "state_update", "viewers": [{ "token": "t".repeat(300) }] });
        assert_eq!(
            Heard::read(&nameless.to_string()),
            Some(Heard::State(RoomState::default()))
        );
    }

    #[test]
    fn what_is_asked_has_the_fields_the_server_reads() {
        let asked = |ask: &Ask| -> Value {
            serde_json::from_str(&ask.to_text(Some("Asia/Seoul"))).expect("JSON")
        };
        let to = || "viewer".to_owned();
        for (ask, text) in [
            (
                Ask::Name(format!("  {}  ", "x".repeat(40))),
                json!({ "action": "set_username", "username": "x".repeat(25) }),
            ),
            (
                Ask::Say {
                    text: " hi ".into(),
                    answers: None,
                },
                json!({ "action": "send_chat_message", "message": "hi" }),
            ),
            (
                Ask::Say {
                    text: "hi".into(),
                    answers: Some("7-ab".into()),
                },
                json!({ "action": "send_chat_message", "message": "hi", "replyTo": "7-ab" }),
            ),
            (
                Ask::Camera(true),
                json!({ "action": "video_state", "state": true }),
            ),
            (
                Ask::Microphone(false),
                json!({ "action": "audio_state", "state": false }),
            ),
            (
                Ask::GivePad { to: to(), pad: 3 },
                json!({ "action": "assign_slot", "viewer_token": "viewer", "slot": 3 }),
            ),
            (
                Ask::TakePad(3),
                json!({ "action": "release_slot", "slot": 3 }),
            ),
            (
                Ask::GiveInput(Some(to())),
                json!({ "action": "assign_mk", "token": "viewer" }),
            ),
            (
                Ask::GiveInput(None),
                json!({ "action": "assign_mk", "token": null }),
            ),
            (
                Ask::Speaker(None),
                json!({ "action": "set_designated_speaker", "token": null }),
            ),
            (
                Ask::SwitchTo("firefox".into()),
                json!({ "action": "swap_app", "app_id": "firefox", "timezone": "Asia/Seoul" }),
            ),
        ] {
            assert_eq!(asked(&ask), text);
        }
    }

    #[test]
    fn a_rule_is_on_until_the_server_turns_it_off() {
        assert_eq!(Rules::read(None), Rules::default());
        let rules = json!({ "chat": false, "resolution": "controller", "max_viewers": 3 });
        let rules = Rules::read(Some(&rules));
        assert!(!rules.chat && !rules.size_follows && rules.webcams);
    }
}
