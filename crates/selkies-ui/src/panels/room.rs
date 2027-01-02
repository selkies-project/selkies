/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The room around the session: its people, its chat, and what its host hands out.
//!
//! What the room's rules leave out is not here, and what the host alone may do nobody else sees.

use super::Make;
use crate::icons::ui as icon;
use crate::room::{LINE, NAME, Room, RoomAppEntry, RoomLine, RoomPerson, RoomRole, logo_of};
use crate::state::UiState;
use crate::tree::{Act, Node, Picture, Prose, Tone, What, Width, clean, clean_to};

/// The longest line of the chat, in characters.
const LONGEST_LINE: usize = 500;
/// As much of a line as another that answers it repeats.
const SNIPPET: usize = 70;
/// The gamepads a session has.
const PADS: u8 = 4;
/// The least a camera is wide in the panel: two of them stand beside each other on a phone.
const FACE: f32 = 156.0;

/// What a control of the room does.
fn does(name: impl std::fmt::Display) -> Act {
    Act::named(format!("room:{name}"))
}

/// The cards of the room, none where there is no room.
pub fn cards(make: &Make<'_>) -> Vec<Node> {
    let Some(room) = make.s.room.as_deref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    out.extend(standing(make, room));
    out.extend(people(make, room));
    out.extend(chat(make, room));
    out.extend(invites(make, room));
    out.extend(apps(make, room));
    out.extend(own(make, room));
    out
}

/// The same as one list under headings, for a look that has no cards.
pub fn rows(make: &Make<'_>) -> Vec<Node> {
    let mut out = Vec::new();
    for card in cards(make) {
        if card.children.is_empty() {
            out.push(card);
            continue;
        }
        out.push(Node::text(
            format!("{}:title", card.id),
            card.name,
            Prose::Heading,
        ));
        out.extend(card.children);
    }
    out
}

/// What the user is to know of the room now: that its connection broke, or that its host is away.
fn standing(make: &Make<'_>, room: &Room) -> Option<Node> {
    let away = room.role != RoomRole::Host && room.host().is_some_and(|host| !host.online);
    let (says, good) = if !room.connected {
        ("room.lost", Some(false))
    } else if away {
        ("room.hostAway", None)
    } else {
        return None;
    };
    let goes_on = true;
    let what = What::Status { good, goes_on };
    Some(Node::new("room:standing", make.t.t(says), what))
}

/// What somebody is called: the host has no name of their own.
fn name_of(make: &Make<'_>, person: &RoomPerson) -> String {
    if person.role == RoomRole::Host {
        return make.words("room.host");
    }
    clean(&person.name)
}

/// The glyphs of what somebody has.
fn marks(room: &Room, person: &RoomPerson) -> Vec<&'static str> {
    let mut marks = Vec::new();
    if room.can.microphones && person.role != RoomRole::Viewer {
        let is_heard = person.mic && !room.muted.contains(&person.token);
        marks.push(if is_heard { icon::MIC } else { icon::MIC_SLASH });
    }
    if room.can.input && person.has_input {
        marks.push(icon::KEYBOARD);
    }
    if room.can.pads && !person.pads.is_empty() {
        marks.push(icon::GAMEPAD);
    }
    marks
}

/// Somebody's camera as a tile.
fn face(make: &Make<'_>, room: &Room, person: &RoomPerson, act: Act) -> Node {
    let picture = match person.face.filter(|_| room.sees(person)) {
        Some((texture, size)) => Picture::Texture(texture, size),
        None => Picture::Letter,
    };
    let what = What::Face {
        picture,
        marks: marks(room, person),
        speaks: person.speaks,
    };
    let id = format!("room:face:{}", person.token);
    Node::new(id, name_of(make, person), what).acting(act)
}

/// Whether the user's own camera or microphone is open, for the room or for its session.
pub fn is_open(state: &UiState) -> bool {
    let own = |key: &str| state.settings.client_override(key) == Some(&true.into());
    let in_room = |room: &Room| room.camera || room.mic;
    state.room.as_deref().is_some_and(in_room) || own("webcam_enabled") || own("microphone_enabled")
}

/// The cameras that are seen over the stream while the interface is closed; a press on one opens the
/// room.
pub fn faces(state: &UiState) -> Vec<Node> {
    let Some(room) = state.room.as_deref().filter(|room| !room.faces_hidden) else {
        return Vec::new();
    };
    let make = Make::new(state);
    let seen = room.people.iter().filter(|person| room.sees(person));
    seen.map(|person| face(&make, room, person, does("open")))
        .collect()
}

fn people(make: &Make<'_>, room: &Room) -> Option<Node> {
    let mut present: Vec<&RoomPerson> = room.present().collect();
    present.sort_by_key(|person| person.role);
    let there = present.iter().filter(|person| person.online).count();
    let seen: Vec<Node> = present
        .iter()
        .filter(|person| room.sees(person))
        .map(|person| face(make, room, person, Act::None).sharing(FACE))
        .collect();
    let mut rows = Vec::new();
    rows.extend(streams(make.s));
    if !seen.is_empty() {
        rows.push(Node::group("room:cameras", seen));
    }
    rows.extend(present.iter().map(|person| one(make, room, person)));
    let card = make.card("room_people", "room.people", rows)?;
    Some(card.with_sub(there.to_string()))
}

/// Somebody, with what the user can do about them.
fn one(make: &Make<'_>, room: &Room, person: &RoomPerson) -> Node {
    let token = &person.token;
    let own = *token == room.me;
    let role = match person.role {
        RoomRole::Host if !person.online => "room.away",
        RoomRole::Host => "room.hostRole",
        RoomRole::Participant => "room.participant",
        RoomRole::Viewer => "room.viewer",
    };
    // The host's own buttons say what anybody has.
    let mut has = Vec::new();
    if room.role != RoomRole::Host {
        if room.can.input && person.has_input {
            has.push(make.words("room.hasInput"));
        }
        if room.can.pads {
            let pad = |pad: &u8| {
                make.t
                    .t_fmt("room.gamepad", &[("number", &pad.to_string())])
            };
            has.extend(person.pads.iter().map(pad));
        }
        if room.speaker.as_ref() == Some(token) {
            has.push(make.words("room.speaker"));
        }
    }
    let what = What::Item {
        sub: make.words(role),
        badges: Vec::new(),
        picture: Picture::Letter,
        tile: true,
    };
    let mut name = name_of(make, person);
    if own {
        name = format!("{name} {}", make.t.t("room.you"));
    }
    let mut node = Node::new(format!("room:person:{token}"), name, what);
    let takes_part = person.role != RoomRole::Viewer;
    let chip = |verb: &str, name: &str, mark, on| {
        Node::chip(
            format!("room:{verb}:{token}"),
            make.words(name),
            on,
            does(format!("{verb}:{token}")),
        )
        .with_icon(mark)
        .sharing(118.0)
    };
    let mut buttons = Vec::new();
    if !own && takes_part && person.online {
        if room.can.microphones {
            let off = room.muted.contains(token);
            buttons.push(chip("mute", "room.mute", icon::SPEAKER_SLASH, off));
        }
        if room.can.cameras && person.camera {
            let off = room.hidden.contains(token);
            buttons.push(chip("hide", "room.hide", icon::VIDEO_SLASH, off));
        }
    }
    if room.role == RoomRole::Host && person.online && takes_part {
        if room.can.input && !own {
            let on = person.has_input;
            let mut give = chip("input", "room.input", icon::KEYBOARD, on);
            give.hint = make.words(if on {
                "room.takeInput"
            } else {
                "room.giveInput"
            });
            if on {
                give.act = does("input:back");
            }
            buttons.push(give);
        }
        if room.can.microphones {
            let on = room.speaker.as_ref() == Some(token);
            let mut name = chip("speaker", "room.speaker", icon::MIC, on);
            name.hint = make.words("room.nameSpeaker");
            buttons.push(name);
        }
        if room.can.pads {
            buttons.push(pads(make, person));
        }
    }
    if !has.is_empty() {
        let has = has.join(" \u{b7} ");
        node.children
            .push(Node::text(format!("room:has:{token}"), has, Prose::Body));
    }
    if !buttons.is_empty() {
        node.children
            .push(Node::group(format!("room:can:{token}"), buttons));
    }
    node
}

/// The session's gamepads, of which the host gives somebody one or several.
fn pads(make: &Make<'_>, person: &RoomPerson) -> Node {
    let token = &person.token;
    let pick = |pad: u8| {
        let act = does(format!("pad:{pad}:{token}"));
        let words = make
            .t
            .t_fmt("room.gamepad", &[("number", &pad.to_string())]);
        let mut chip = Node::chip(
            format!("room:pad:{pad}:{token}"),
            pad.to_string(),
            person.pads.contains(&pad),
            act,
        );
        chip.hint = words;
        chip.with_icon(icon::GAMEPAD).sharing(52.0)
    };
    Node::group(format!("room:pads:{token}"), (1..=PADS).map(pick).collect())
}

fn chat(make: &Make<'_>, room: &Room) -> Option<Node> {
    if !room.can.chat {
        return None;
    }
    let mut rows = Vec::new();
    if let Some(line) = room.answers.as_deref().and_then(|id| room.line(id)) {
        let to = make
            .t
            .t_fmt("room.answering", &[("sender", &clean(&line.from))]);
        let none = Node::button(
            "room:answer:none",
            make.words("files.cancel"),
            does("answer:none"),
        )
        .with_icon(icon::CLOSE)
        .wide(Width::Own(48.0));
        let to = Node::text("room:answering", to, Prose::Body).wide(Width::Full);
        rows.push(Node::bar("room:answers", vec![to, none]));
    }
    let asks = make.t.t("room.write");
    let field = Node::field(LINE, asks, make.s.text(LINE), does("say"));
    let ready = room.connected && !make.s.text(LINE).trim().is_empty();
    let send = Node::button("room:say", make.words("room.send"), does("say"))
        .with_icon(icon::CHEVRON_RIGHT)
        .with_tone(if ready { Tone::Primary } else { Tone::Plain })
        .disabled_if(!ready)
        .wide(Width::Own(48.0));
    rows.push(Node::bar("room:write", vec![field.wide(Width::Full), send]));
    rows.extend(room.lines.iter().rev().enumerate().map(|(at, line)| {
        let id = if line.id.is_empty() {
            // Counted from the oldest, so that it keeps its name as others come.
            format!("room:note:{}", room.lines.len() - at)
        } else {
            format!("room:said:{}", line.id)
        };
        said(make, id, line)
    }));
    make.card("room_chat", "room.chat", rows)
}

fn said(make: &Make<'_>, id: String, line: &RoomLine) -> Node {
    let from = if line.own {
        make.words("room.youSaid")
    } else {
        clean(&line.from)
    };
    let answers = line
        .answers
        .as_ref()
        .map_or_else(String::new, |(who, what)| {
            format!("{}: {}", clean(who), clean_to(what, SNIPPET))
        });
    let own = line.own;
    let what = What::Said { from, answers, own };
    let node = Node::new(id, clean_to(&line.text, LONGEST_LINE), what);
    if line.id.is_empty() {
        return node;
    }
    node.acting(does(format!("answer:{}", line.id)))
        .with_hint(make.t.t("room.answer"))
}

fn invites(make: &Make<'_>, room: &Room) -> Option<Node> {
    let copy = |kind: &str, name: &str| {
        let id = format!("room:invite:{kind}");
        Node::button(id, make.words(name), does(format!("invite:{kind}")))
            .with_icon(icon::COPY)
            .sharing(130.0)
    };
    let mut links = Vec::new();
    if room.invites.0 {
        links.push(copy("participant", "room.participant"));
    }
    if room.invites.1 {
        links.push(copy("viewer", "room.viewer"));
    }
    if links.is_empty() {
        return None;
    }
    let says = Node::text(
        "room:invites:says",
        make.t.t("room.inviteSays"),
        Prose::Body,
    );
    let rows = vec![Node::group("room:invites", links), says];
    make.card("room_invites", "room.invite", rows)
}

/// The applications the host can have the room see: those that run first.
fn apps(make: &Make<'_>, room: &Room) -> Option<Node> {
    if room.role != RoomRole::Host || !room.can.apps {
        return None;
    }
    let order = |app: &&RoomAppEntry| (!app.active, !app.running);
    let mut apps: Vec<&RoomAppEntry> = room.apps.iter().collect();
    apps.sort_by_key(order);
    let words = make.s.text("room:app").to_lowercase();
    let is_named = |app: &&&RoomAppEntry| app.name.to_lowercase().contains(&words);
    let mut rows = Vec::new();
    if apps.len() > 8 {
        let asks = make.words("client.search");
        let field = Node::field("room:app", asks.clone(), make.s.text("room:app"), Act::None);
        rows.push(field.saying_while_empty(asks));
    }
    for app in apps.iter().filter(is_named).take(24) {
        let sub = match (app.active, app.running) {
            (true, _) => make.words("room.appSeen"),
            (_, true) => make.words("room.appRuns"),
            _ => String::new(),
        };
        let logo = make.s.hub_app_logo(&logo_of(&app.id));
        let logo = logo.or_else(|| make.s.hub_app_logo(&app.id));
        let what = What::Item {
            sub,
            badges: Vec::new(),
            picture: logo.map_or(Picture::Letter, |(id, logo)| {
                Picture::Texture(id, [logo.width, logo.height])
            }),
            tile: false,
        };
        let mut node = Node::new(format!("room:app:{}", app.id), clean(&app.name), what);
        let button = |verb: &str, name: &str, mark| {
            let id = format!("room:app:{verb}:{}", app.id);
            Node::button(id, make.words(name), does(format!("app:{verb}:{}", app.id)))
                .with_icon(mark)
                .disabled_if(app.waits || !room.connected)
                .wide(Width::Own(44.0))
        };
        if !app.active {
            node.children
                .push(button("see", "room.appSwitch", icon::PLAY));
        }
        if app.running {
            node.children
                .push(button("restart", "room.appRestart", icon::REPEAT));
        }
        if app.running && !app.active {
            node.children
                .push(button("stop", "room.appStop", icon::STOP));
        }
        rows.push(node);
    }
    make.card("room_apps", "sections.apps.title", rows)
}

/// What is the user's own in the room beside the camera and the microphone: the name, and how the room
/// is shown.
fn own(make: &Make<'_>, room: &Room) -> Option<Node> {
    let mut rows = Vec::new();
    if room.role != RoomRole::Host {
        let asks = make.words("room.name");
        let field = Node::field(NAME, asks, make.s.text(NAME), does("rename"));
        let name = make.words("room.rename");
        let keep = Node::button("room:rename", name, does("rename")).wide(Width::Words);
        rows.push(Node::bar("room:named", vec![field.wide(Width::Full), keep]));
    }
    let switch = |id: &str, name: &str, on| {
        Node::new(format!("room:{id}"), make.words(name), What::Switch { on }).acting(does(id))
    };
    if room.can.cameras {
        rows.push(switch("faces", "room.showFaces", !room.faces_hidden));
    }
    if room.role == RoomRole::Host && room.can.follow_size && room.can.input {
        rows.push(switch("size", "room.keepSize", room.size_kept));
    }
    make.card("room_own", "room.own", rows)
}

/// The switches of the user's camera and microphone in the room, which are not those of the session:
/// these go to its people, and those to its applications.
fn streams(state: &UiState) -> Option<Node> {
    let room = state.room.as_deref()?;
    let make = Make::new(state);
    let chip = |id: &str, name: &str, on, marks: [&'static str; 2]| {
        Node::chip(format!("room:{id}"), make.words(name), on, does(id))
            .with_icon(marks[usize::from(on)])
            .sharing(150.0)
    };
    let mut chips = Vec::new();
    if room.can.speak {
        let marks = [icon::MIC_SLASH, icon::MIC];
        chips.push(chip("mic", "room.microphone", room.mic, marks));
    }
    if room.can.show {
        let marks = [icon::VIDEO_SLASH, icon::VIDEO];
        chips.push(chip("camera", "room.camera", room.camera, marks));
    }
    (!chips.is_empty()).then(|| Node::group("room:streams", chips))
}

/// The tab's name: the lines that came while nobody looked stand beside it.
pub fn title(make: &Make<'_>, room: &Room) -> String {
    let name = make.words("room.title");
    match room.unread {
        0 => name,
        more => format!("{name} ({})", more.min(99)),
    }
}
