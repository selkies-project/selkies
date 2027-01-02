/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What the interface offers over a session, described once for every look.
//!
//! Each module describes panels as [`Node`]s from the [`UiState`]: [`stream`] the settings of the
//! stream, [`session`] what the session itself has, [`quick`] what a look keeps in reach
//! beside them, [`dialogs`] what opens over them, and [`hub`] what there is before a session. A panel lists only what does something here and now ([`crate::rules`]), and a card
//! with nothing in it is left out.

pub mod classic;
pub mod dialogs;
pub mod hub;
pub mod quick;
pub mod room;
pub mod session;
pub mod stream;

use serde_json::json;

use crate::contract::{SessionRole, UiCommand, UiShellId};
use crate::i18n::Translator;
use crate::icons::ui as icon;
use crate::state::{PageTool, UiState};
use crate::tree::{Act, Node, Prose, Tone, What, Width, clean};

/// How many notices show at once.
const MOST_NOTICES: usize = 4;

/// One of the views the panels are split over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum View {
    /// The picture's encoding.
    Video,
    /// The desktop's size and how it is shown.
    Display,
    /// Sound and its devices.
    Audio,
    /// Gamepads, touch, keyboard, and pointer.
    Input,
    /// What the session has besides its picture, and how the interface looks.
    Session,
    /// The stream's figures.
    Stats,
    /// The room around the session.
    Room,
}

impl View {
    /// Every view, in the order of their tabs.
    pub const ALL: [View; 7] = [
        View::Video,
        View::Display,
        View::Audio,
        View::Input,
        View::Session,
        View::Stats,
        View::Room,
    ];

    /// The key of its name and its mark.
    const fn title(self) -> (&'static str, &'static str) {
        match self {
            View::Video => ("settingsTabs.video", icon::PLAY),
            View::Display => ("settingsSections.display", icon::MONITOR),
            View::Audio => ("settingsTabs.audio", icon::SPEAKER),
            View::Input => ("category.input", icon::GAMEPAD),
            View::Session => ("client.session", icon::WRENCH),
            View::Stats => ("sections.stats.title", icon::ACTIVITY),
            View::Room => ("room.title", icon::USERS),
        }
    }

    /// Whether the server and the session's role leave it anything to show.
    fn shown(self, state: &UiState) -> bool {
        let r = state.renderable();
        let controls = state.snapshot.role != SessionRole::Viewer;
        match self {
            View::Video => controls && r.video_settings,
            View::Display => controls && r.screen_settings,
            // The volume of a program of its own is that of its sound here, a viewer's as well.
            View::Audio => (controls || state.snapshot.capabilities.is_native) && r.audio_settings,
            View::Input => controls,
            View::Session => true,
            View::Stats => r.stats,
            View::Room => state.room.is_some(),
        }
    }

    /// The views there are now, each with its place in [`View::ALL`], a room's people before the
    /// settings of its stream.
    pub fn available(state: &UiState) -> Vec<(usize, View)> {
        let mut views: Vec<(usize, View)> = View::ALL
            .into_iter()
            .enumerate()
            .filter(|(_, view)| view.shown(state))
            .collect();
        views.sort_by_key(|(_, view)| *view != View::Room);
        views
    }

    /// Its place in [`View::ALL`], by which [`UiState::active_tab`] picks it.
    pub fn place(self) -> usize {
        View::ALL.iter().position(|view| *view == self).unwrap_or(0)
    }

    /// The view that shows: the one picked, or the first there is.
    pub fn current(state: &UiState) -> View {
        let views = Self::available(state);
        views
            .iter()
            .find(|(at, _)| *at == state.active_tab)
            .or(views.first())
            .map_or(View::Session, |(_, view)| *view)
    }

    /// Its cards.
    pub fn cards(self, state: &UiState) -> Vec<Node> {
        let make = Make::new(state);
        match self {
            View::Video => stream::video(&make),
            View::Display => stream::display(&make),
            View::Audio => stream::audio(&make),
            View::Input => session::input(&make),
            View::Session => session::session(&make),
            View::Stats => session::stats(&make),
            View::Room => room::cards(&make),
        }
    }
}

/// The tabs of the views there are.
pub fn tabs(state: &UiState) -> Vec<Node> {
    let t = state.translator();
    let current = View::current(state);
    // With the room's beside them they are too many for one row of a phone.
    let least = if state.room.is_some() { 72.0 } else { 44.0 };
    View::available(state)
        .into_iter()
        .map(|(at, view)| {
            let (name, mark) = view.title();
            let name = match state.room.as_deref().filter(|_| view == View::Room) {
                Some(room) => room::title(&Make::new(state), room),
                None => t.t(name).to_owned(),
            };
            Node::new(
                format!("tab:{at}"),
                name,
                What::Tab {
                    on: view == current,
                },
            )
            .with_icon(mark)
            .acting(Act::named(format!("tab:{at}")))
            .sharing(least)
        })
        .collect()
}

/// Makes the nodes of one state in its language.
pub struct Make<'a> {
    /// The state described.
    pub s: &'a UiState,
    /// Its language.
    pub t: Translator,
}

impl<'a> Make<'a> {
    /// The maker of `state`'s nodes.
    pub const fn new(state: &'a UiState) -> Self {
        Self {
            s: state,
            t: state.translator(),
        }
    }

    /// The string `key` names, without the colon a form's label ends in.
    pub(super) fn words(&self, key: &str) -> String {
        self.t.tl(key)
    }

    /// A card, or nothing where `rows` is empty.
    fn card(&self, id: &str, title: &str, rows: Vec<Node>) -> Option<Node> {
        (!rows.is_empty()).then(|| Node::card(format!("card:{id}"), self.words(title), rows))
    }

    /// The page's own tools that belong to a card, the ones with a short name by themselves.
    fn tools(&self, card: &str, title: &str) -> Option<Node> {
        let rows = self.tool_rows(card);
        self.card(card, title, rows)
    }

    /// The rows of the page's own tools for `card`, without a surrounding card.
    pub(super) fn tool_rows(&self, card: &str) -> Vec<Node> {
        let tool = |tool: &PageTool, least| {
            let id = format!("tool:{}", tool.id);
            let act = Act::Run(UiCommand::PageTool(tool.id.clone()));
            let node = match tool.on {
                Some(on) => Node::chip(id, clean(&tool.name), on, act),
                None => Node::button(id, clean(&tool.name), act),
            };
            if !tool.own {
                return node.sharing(least);
            }
            let away = UiCommand::PageTool(format!("chord:remove:{}", tool.name));
            let name = self.t.t_fmt("keyPalette.remove", &[("chord", &tool.name)]);
            let remove = Node::button(format!("{}:remove", node.id), name, Act::Run(away))
                .with_icon(icon::CLOSE)
                .wide(Width::Own(quick::CLOSER));
            Node::bar(
                format!("{}:own", node.id),
                vec![node.wide(Width::Full), remove],
            )
            .sharing(least + quick::CLOSER)
        };
        let tools = self.s.page_tools.iter().filter(|tool| tool.card == card);
        let (short, long): (Vec<_>, Vec<_>) = tools.partition(|tool| tool.name.chars().count() < 6);
        let row = |name: &str, tools: Vec<&PageTool>, least| {
            let shown = tools.into_iter().map(|one| tool(one, least)).collect();
            Node::group(format!("tools:{card}:{name}"), shown)
        };
        let rows = [row("short", short, 48.0), row("long", long, 120.0)];
        let mut rows: Vec<Node> = rows
            .into_iter()
            .filter(|row| !row.children.is_empty())
            .collect();
        if card == "keys" && !rows.is_empty() {
            rows.extend(self.new_chord());
        }
        rows
    }

    /// Where a chord of the user's own is written.
    pub(super) fn new_chord(&self) -> Vec<Node> {
        let written = self.s.text("chord:new");
        let asks = self.t.t("keyPalette.addPlaceholder");
        let add = Act::named("chord:add");
        let mut out = vec![
            Node::field("chord:new", asks, written, add.clone()),
            Node::button("chord:add", self.words("keyPalette.add"), add)
                .disabled_if(written.trim().is_empty()),
        ];
        if self.s.refused_chord.as_deref() == Some(written) {
            let why = self.t.t("keyPalette.refused");
            out.push(Node::text("chord:refused", why, Prose::Body));
        }
        out
    }

    /// The switch of a setting, where it shows.
    pub(super) fn switch(&self, key: &'static str, name: &str, hint: &str) -> Option<Node> {
        if !self.s.shown(key) {
            return None;
        }
        let fixed = self.s.fixed(key);
        let hint = fixed.unwrap_or(hint);
        Some(
            Node::new(
                format!("set:{key}"),
                self.t.name(name),
                What::Switch { on: self.s.on(key) },
            )
            .acting(Act::Flip(key))
            .with_hint(if hint.is_empty() { "" } else { self.t.t(hint) })
            .disabled_if(fixed.is_some())
            .sharing(230.0),
        )
    }

    /// The slider of a setting, where it shows.
    pub(super) fn slider(&self, key: &'static str, name: &str) -> Option<Node> {
        if !self.s.shown(key) {
            return None;
        }
        Some(
            Node::new(
                format!("set:{key}"),
                self.t.name(name),
                What::Slider {
                    at: self.s.slide(key),
                    step: self.s.step(key),
                    value: self.s.figure(key),
                },
            )
            .acting(Act::Slide(key))
            .disabled_if(self.s.fixed(key).is_some())
            .with_hint(self.s.fixed(key).map_or("", |why| self.t.t(why))),
        )
    }

    /// The picks of a setting, each with its word as `label` words it.
    fn picks(&self, key: &'static str, now: &str, label: impl Fn(&str) -> String) -> Vec<Node> {
        self.s
            .choices(key)
            .iter()
            .map(|word| {
                let value = if key == "scaling_dpi" {
                    word.parse::<u32>()
                        .map_or_else(|_| json!(word), |dpi| json!(dpi))
                } else {
                    json!(word)
                };
                let what = What::Pick {
                    on: word == now,
                    sub: String::new(),
                };
                let why = self.s.barred(key, word).map_or("", |why| self.t.t(why));
                Node::new(
                    format!("set:{key}:{word}"),
                    self.with(label(word), &[why]),
                    what,
                )
                .acting(Act::Set(key, value))
                .disabled_if(!why.is_empty())
                .with_hint(why)
                .sharing(58.0)
            })
            .collect()
    }

    /// `name`, and what is to be said of it in brackets, as the sidebar's lists have it. The other
    /// looks have small buttons in their place, which say it as they are pointed at.
    pub(super) fn with(&self, name: String, says: &[&str]) -> String {
        let says: Vec<&str> = says.iter().copied().filter(|one| !one.is_empty()).collect();
        if says.is_empty() || self.s.active_shell != UiShellId::Classic {
            return name;
        }
        format!("{name} ({})", says.join(", "))
    }

    /// What there is to say of a transport: that it is a trial, and why it cannot be used here.
    pub(super) fn of_transport(&self, mode: &str) -> [&str; 2] {
        let trial = if mode == "webtransport" {
            self.t.t("streamingModes.experimental")
        } else {
            ""
        };
        let why = self.s.device.barred.get(mode);
        [trial, why.map_or("", |key| self.t.t(key))]
    }

    /// A setting picked from a few, all in sight.
    pub(super) fn choice(
        &self,
        key: &'static str,
        name: &str,
        label: impl Fn(&str) -> String,
    ) -> Option<Node> {
        if !self.s.shown(key) {
            return None;
        }
        let mut node = Node::new(format!("choice:{key}"), self.t.name(name), What::Choice);
        node.children = self.picks(key, &self.s.word(key), label);
        (node.children.len() > 1).then_some(node)
    }

    /// A setting picked from a list that opens.
    pub(super) fn select(
        &self,
        key: &'static str,
        name: &str,
        label: impl Fn(&str) -> String,
    ) -> Option<Node> {
        if !self.s.shown(key) {
            return None;
        }
        let now = if key == "scaling_dpi" {
            format!("{:.0}", self.s.number(key))
        } else {
            self.s.word(key)
        };
        let picks = self.picks(key, &now, &label);
        let fixed = self.s.fixed(key);
        (picks.len() > 1).then(|| {
            self.list(
                &format!("list:{key}"),
                self.t.name(name),
                label(&now),
                picks,
            )
            .disabled_if(fixed.is_some())
            .with_hint(fixed.map_or("", |why| self.t.t(why)))
        })
    }

    /// One of many, whose list opens on a press.
    pub(super) fn list(
        &self,
        id: &str,
        name: impl Into<String>,
        value: impl Into<String>,
        picks: Vec<Node>,
    ) -> Node {
        let mut node = Node::new(
            id,
            name,
            What::Select {
                value: value.into(),
            },
        )
        .acting(Act::List(id.to_owned()))
        .sharing(230.0);
        node.children = picks
            .into_iter()
            .map(|pick| Node {
                width: crate::tree::Width::Full,
                ..pick
            })
            .collect();
        node
    }

    /// One pick of a choice that is not a setting's, by the shared dispatcher's name for it.
    pub(super) fn pick(&self, id: String, name: impl Into<String>, on: bool) -> Node {
        let act = Act::named(id.clone());
        Node::new(
            id,
            name,
            What::Pick {
                on,
                sub: String::new(),
            },
        )
        .acting(act)
        .sharing(72.0)
    }

    /// A choice of `picks`, or nothing where there is nothing to choose.
    pub(super) fn choose(
        &self,
        id: &str,
        name: impl Into<String>,
        picks: Vec<Node>,
    ) -> Option<Node> {
        (picks.len() > 1).then(|| Node {
            children: picks,
            ..Node::new(format!("choice:{id}"), name, What::Choice)
        })
    }
}

/// An encoder, codec, or mode in the letters it is known by.
pub fn known_as(word: &str) -> String {
    match word {
        "h264enc" | "h264" | "x264enc" => "H.264",
        "h265enc" | "h265" => "H.265",
        "vp8enc" | "vp8" => "VP8",
        "vp9enc" | "vp9" => "VP9",
        "av1enc" | "av1" => "AV1",
        "jpeg" => "JPEG",
        "mjpeg" => "MJPEG",
        "cbr" => "CBR",
        "crf" => "CRF",
        "vbr" => "VBR",
        "websockets" => "WebSocket",
        "webrtc" => "WebRTC",
        "webtransport" => "WebTransport",
        other => return crate::tree::clean(other),
    }
    .to_owned()
}

/// The buttons that leave the session. A viewer's page has none, which its user leaves as any page;
/// in a program of its own they lead back to the hub.
pub fn leaving(state: &UiState) -> Vec<Node> {
    if state.snapshot.role == SessionRole::Viewer && !state.snapshot.capabilities.is_native {
        Vec::new()
    } else {
        leave(&Make::new(state))
    }
}

/// The button that ends the session, or leaves it for the hub where there is one.
fn leave(make: &Make<'_>) -> Vec<Node> {
    let mut out = Vec::new();
    if make.s.snapshot.capabilities.supports_sealskin_hub {
        out.push(
            Node::button(
                "session:return_hub",
                make.words("hub.title"),
                Act::named("session:return_hub"),
            )
            .with_icon(icon::GRID)
            .sharing(120.0),
        );
    }
    out.push(
        Node::button(
            "disconnect",
            make.words("hub.disconnect"),
            Act::named("disconnect"),
        )
        .with_icon(icon::POWER)
        .with_tone(Tone::Danger)
        .sharing(120.0),
    );
    out
}
