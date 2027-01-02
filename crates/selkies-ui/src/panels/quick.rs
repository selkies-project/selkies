/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What a look keeps in reach whatever view shows: the streams, what is opened often, and the
//! overview some looks open on.

use super::{Make, session, stream};
use crate::contract::{ConnectionStatus, DisplayMode, SessionRole, TransportKind, UiCommand};
use crate::icons::ui as icon;
use crate::state::{AGENT_QUESTION, AGENTS_NOTICE, DOWNLOADS, ToastLevel, UPLOADS, UiState};
use crate::tree::{Act, Node, Prose, Tone, What, Width, clean};

/// The streams' switches as buttons.
pub fn streams(state: &UiState) -> Vec<Node> {
    stream::streams(&Make::new(state))
}

/// The dialogs and modes a press away.
pub fn tools(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let r = state.renderable();
    let caps = state.snapshot.capabilities;
    let viewer = state.snapshot.role == SessionRole::Viewer;
    let primary = !viewer && !state.is_secondary_display;
    let mut out = Vec::new();
    let button = |id: &str, name: &str, mark| {
        Node::button(id, make.words(name), Act::named(id))
            .with_icon(mark)
            .sharing(108.0)
    };
    if primary && r.apps {
        out.push(button("apps:open", "sections.apps.title", icon::GRID).with_tone(Tone::Accent));
    }
    if primary && r.files && (r.file_upload || r.file_download) {
        out.push(
            button("files:open", "sections.files.title", icon::FOLDER).with_tone(Tone::Accent),
        );
    }
    if r.fullscreen {
        let on = state.snapshot.display_mode == DisplayMode::Fullscreen;
        let act = if on {
            "mode:windowed"
        } else {
            "mode:fullscreen"
        };
        out.push(
            Node::chip(
                "mode:fullscreen",
                make.words("display.fullscreen"),
                on,
                Act::named(act),
            )
            .with_icon(if on {
                icon::EXIT_FULLSCREEN
            } else {
                icon::FULLSCREEN
            })
            .sharing(108.0),
        );
    }
    if !viewer && r.gaming_mode {
        out.push(
            button(
                "control:input.gaming_mode",
                "gamingModeTitle",
                icon::GAMEPAD,
            )
            .with_hint(make.t.t("gamingModeHint")),
        );
    }
    if !viewer && caps.supports_seamless {
        let on = state.snapshot.display_mode == DisplayMode::Seamless;
        let act = if on { "mode:windowed" } else { "mode:seamless" };
        let mut chip = Node::chip(
            "mode:seamless",
            make.words("display.seamless"),
            on,
            Act::named(act),
        )
        .with_icon(icon::LAYERS)
        .sharing(108.0);
        if let Some(reason) = state.seamless_refusal.as_ref().filter(|_| !on) {
            chip = chip.with_hint(make.t.t(&crate::rules::seamless_key(reason)));
            chip.disabled = true;
        }
        out.push(chip);
    }
    out
}

/// The interface's own two buttons: find a control, and close.
pub fn chrome(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let mut out = Vec::new();
    if state.snapshot.role != SessionRole::Viewer {
        out.push(
            Node::button(
                "modal:palette",
                make.words("client.search"),
                Act::named("modal:palette"),
            )
            .with_icon(icon::SEARCH),
        );
    }
    out.push(
        Node::button(
            "close_dashboard",
            make.words("common.close"),
            Act::named("close_dashboard"),
        )
        .with_icon(icon::CLOSE),
    );
    out
}

/// The transport a session runs on, in letters.
pub fn transport(state: &UiState) -> String {
    if let Some(now) = &state.transport_in_use {
        return super::known_as(&now.carries);
    }
    let word = state.word("transport");
    if !word.is_empty() {
        return super::known_as(&word);
    }
    super::known_as(match state.snapshot.transport {
        TransportKind::WebSockets => "websockets",
        TransportKind::WebRtc => "webrtc",
    })
}

/// A round trip in words, and a dash for one nobody has measured yet.
pub(super) fn round_trip(ms: f32) -> String {
    if ms > 0.0 {
        format!("{:.0} ms", ms.max(1.0))
    } else {
        "\u{2013}".to_owned()
    }
}

/// What the stream is now, in one line.
pub fn summary(state: &UiState) -> String {
    let latest = state.telemetry.latest().copied().unwrap_or_default();
    let mut parts = vec![super::known_as(&state.encoder())];
    if !state.telemetry.is_empty() {
        parts.push(format!("{:.0} fps", latest.fps));
        if latest.rtt_ms > 0.0 {
            parts.push(round_trip(latest.rtt_ms));
        }
        parts.push(format!(
            "{:.1} Mbps",
            latest.video_bitrate_kbps as f32 / 1_000.0
        ));
    }
    parts.join(" \u{b7} ")
}

/// How the connection does: the key of the word for it.
fn health(state: &UiState) -> &'static str {
    match state.snapshot.status {
        ConnectionStatus::Connected if state.poor_connection => "notifications.poorConnection",
        ConnectionStatus::Connected => "client.connected",
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => "client.connecting",
        _ => "client.disconnected",
    }
}

/// The overview: the connection, the streams, presets, and a few cards of what is changed often.
pub fn overview(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let latest = state.telemetry.latest().copied().unwrap_or_default();
    let target = state.number("framerate").max(1.0) as f32;
    let ring = What::Ring {
        at: (latest.fps / target).clamp(0.0, 1.0),
        value: format!("{:.0}", latest.fps),
        sub: summary(state),
    };
    let mut first = Node::card(
        "card:now",
        "",
        vec![Node::new("now", make.words(health(state)), ring).sharing(300.0)],
    );
    first.width = crate::tree::Width::Full;
    let running = streams(state);
    if !running.is_empty() {
        first
            .children
            .push(Node::group("now:streams", running).sharing(300.0));
    }
    let mut out = vec![first];
    if state.snapshot.role != SessionRole::Viewer {
        out.extend(soft_keys(state));
        out.extend(make.tools("displays", "sections.screen.displaySwitcherTitle"));
        out.extend(make.tools("midi", "topMenu.midi"));
        out.extend(stream::presets(&make));
        let mut sound: Vec<Node> = make
            .slider("audio_volume", "audio.volume")
            .into_iter()
            .collect();
        sound.extend(stream::devices(&make));
        out.extend(make.card("sound", "sections.audio.title", sound));
    }
    out.extend(make.card(
        "appearance",
        "client.appearance",
        session::appearance(&make),
    ));
    out
}

/// The keys a phone lacks, which are what the interface is opened for most on one.
pub fn soft_keys(state: &UiState) -> Option<Node> {
    let types = state.device.touch && state.snapshot.role != SessionRole::Viewer;
    let keys = types.then(|| Make::new(state).tools("keys", "keyPalette.title"));
    keys.flatten()
}

/// What Pulse keeps beside its panels: the volume and the figures over the stream.
pub fn reach(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let mut rows: Vec<Node> = Vec::new();
    if state.snapshot.role != SessionRole::Viewer {
        rows.extend(make.slider("audio_volume", "audio.volume"));
    }
    rows.extend(session::overlay(&make));
    make.card("reach", "client.quick", rows)
        .into_iter()
        .collect()
}

/// A button of the figures over the stream: the one that changes how much they show, or closes them.
pub fn overlay_button(state: &UiState, id: &'static str) -> Node {
    let make = Make::new(state);
    let (name, mark) = match (id, state.stats_overlay.mode) {
        ("stats_overlay:close", _) => ("common.close", icon::CLOSE),
        (_, crate::state::StatsOverlayMode::FullPanel) => {
            ("stats.compactView", icon::EXIT_FULLSCREEN)
        }
        _ => ("stats.detailedView", icon::FULLSCREEN),
    };
    Node::button(id, make.words(name), Act::named(id))
        .with_icon(mark)
        .wide(Width::Own(34.0))
}

/// The figures of the strip over the stream, with its two buttons.
pub fn strip(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let latest = state.telemetry.latest().copied().unwrap_or_default();
    let figure = |id: &str, name: &str, value: String, bad: bool| {
        Node::new(
            format!("strip:{id}"),
            make.words(name),
            What::Figure { value, bad },
        )
    };
    vec![
        figure(
            "fps",
            "sections.stats.fpsLabel",
            format!("{:.0}", latest.fps),
            false,
        ),
        figure(
            "latency",
            "sections.stats.latencyLabel",
            round_trip(latest.rtt_ms),
            latest.rtt_ms > 150.0,
        ),
        figure(
            "bandwidth",
            "sections.stats.bandwidthLabel",
            format!("{:.1} Mbps", latest.video_bitrate_kbps as f32 / 1_000.0),
            false,
        ),
        overlay_button(state, "stats_overlay:expand"),
        overlay_button(state, "stats_overlay:close"),
    ]
}

/// How wide the mark that takes a notice away is: a finger can hit it.
pub(super) const CLOSER: f32 = 48.0;

/// The notices, each with the name of its part.
pub fn notices(state: &UiState) -> Vec<(&'static str, Node)> {
    let make = Make::new(state);
    let mut out: Vec<(&'static str, Node)> = Vec::new();
    if state.poor_connection && !state.is_in_hub() {
        let words = make.words("notifications.poorConnection");
        out.push((
            "poor_connection",
            Node::notice("poor_connection", words, Some(false)),
        ));
    }
    out.extend(state.toasts.iter().map(|toast| {
        let good = match toast.level {
            ToastLevel::Info => None,
            ToastLevel::Success => Some(true),
            ToastLevel::Warn | ToastLevel::Error => Some(false),
        };
        let mut node = Node::new(
            format!("toast:{}", toast.id),
            clean(&toast.message),
            What::Status {
                good,
                goes_on: [DOWNLOADS, UPLOADS].contains(&toast.about.as_str()),
            },
        );
        if let Some((name, command)) = &toast.offer {
            node.children.push(
                Node::button(
                    format!("toast:{}:offer", toast.id),
                    make.words(name),
                    Act::Run(command.clone()),
                )
                .with_tone(Tone::Primary),
            );
        }
        ("toast", node)
    }));
    out.extend(state.page_notices.iter().map(|notice| {
        let good = match notice.level {
            ToastLevel::Info => None,
            ToastLevel::Success => Some(true),
            ToastLevel::Warn | ToastLevel::Error => Some(false),
        };
        let id = format!("notice:{}", notice.id);
        let mut node = Node::notice(id.clone(), clean(&notice.message), good);
        for (part, words, prose) in [
            ("quote", &notice.quote, Prose::Quote),
            ("note", &notice.note, Prose::Body),
        ] {
            if !words.is_empty() {
                let words = Node::text(format!("{id}:{part}"), clean(words), prose);
                node.children.push(words);
            }
        }
        if !notice.action.is_empty() {
            let act = Act::Run(UiCommand::UsePageNotice(notice.id.clone()));
            let button = Node::button(format!("{id}:use"), clean(&notice.action), act);
            // No answer to another's question is the one to give.
            let tone = if notice.quote.is_empty() {
                Tone::Primary
            } else {
                Tone::Plain
            };
            node.children.push(button.with_tone(tone).sharing(100.0));
        }
        if !notice.other.is_empty() {
            let act = Act::Run(UiCommand::OtherPageNotice(notice.id.clone()));
            let button = Node::button(format!("{id}:other"), clean(&notice.other), act);
            node.children.push(button.sharing(100.0));
        }
        if !notice.always.is_empty() {
            let act = Act::Run(UiCommand::AlwaysUsePageNotice(notice.id.clone()));
            // A switch shows its words whole, however long they are.
            let what = What::Switch { on: false };
            let always = Node::new(format!("{id}:always"), clean(&notice.always), what);
            node.children.push(always.acting(act).wide(Width::Full));
        }
        if notice.closable {
            let act = Act::Run(UiCommand::ClosePageNotice(notice.id.clone()));
            let button = Node::button(format!("{id}:close"), make.words("common.close"), act);
            node.children
                .push(button.with_icon(icon::CLOSE).wide(Width::Own(CLOSER)));
        }
        ("toast", node)
    }));
    // The agents' own is on top of the question, so that none of its buttons gives way to an answer.
    let mut standing = Vec::new();
    for id in [AGENT_QUESTION, AGENTS_NOTICE] {
        let is = |(_, node): &(&str, Node)| node.id.strip_prefix("notice:") == Some(id);
        standing.extend(out.iter().position(is).map(|at| out.remove(at)));
    }
    let most = super::MOST_NOTICES - standing.len();
    let over = out.len().saturating_sub(most);
    out.drain(..over);
    out.extend(standing);
    out
}
