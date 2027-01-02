/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The hub a native program opens on: saved hosts, a workspace's apps and sessions, and adding
//! one or the other.

use serde_json::json;

use super::Make;
use crate::contract::{ConnectionStatus, UiCommand};
use crate::icons::ui as icon;
use crate::state::{Homes, HubTab, SavedHost, SealSkinAppCard, SealSkinWorkspace, UiState};
use crate::tree::{Act, Node, Picture, Prose, Tone, What, Width, clean};

/// The tabs of the hub, each with how many things it holds.
pub fn tabs(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let workspace = state.hub.sealskin.as_ref();
    let counted = |name: &str, count: usize| {
        let name = make.words(name);
        if count > 0 {
            format!("{name} ({count})")
        } else {
            name
        }
    };
    [
        (
            HubTab::DirectHosts,
            counted("client.hosts", state.hub.saved_hosts.len()),
            icon::MONITOR,
        ),
        (
            HubTab::SealSkinApps,
            counted("sections.apps.title", workspace.map_or(0, |w| w.apps.len())),
            icon::GRID,
        ),
        (
            HubTab::RunningSessions,
            counted("client.sessions", workspace.map_or(0, |w| w.running.len())),
            icon::PLAY,
        ),
        (HubTab::PairConnect, make.words("client.add"), icon::PLUG),
    ]
    .into_iter()
    .map(|(tab, name, mark)| {
        let id = format!("hub:tab:{}", tab.index());
        Node::new(
            id.clone(),
            name,
            What::Tab {
                on: state.hub.active_tab == tab,
            },
        )
        .with_icon(mark)
        .acting(Act::Named(id))
        .sharing(64.0)
    })
    .collect()
}

/// Whether the session hears the microphone, and whether its room does.
pub(crate) fn hears(state: &UiState) -> (bool, bool) {
    let own = state.settings.client_override("microphone_enabled");
    (
        own.and_then(serde_json::Value::as_bool) == Some(true),
        state.room.as_deref().is_some_and(|room| room.mic),
    )
}

/// That the session behind the hub, or its room, goes on hearing the microphone, with the button that
/// ends it. It goes by the switch, which ends with the session, and not by the state of the connection: a server
/// that says nothing may hear all the same.
pub fn microphone(state: &UiState) -> Option<Node> {
    let make = Make::new(state);
    let (by_session, by_room) = hears(state);
    (by_session || by_room).then(|| {
        let mut says = Node::notice(
            "hub:microphone",
            make.words("client.microphoneOpen"),
            Some(false),
        );
        let off = Act::named("hub:microphone_off");
        says.children.push(
            Node::button(
                "hub:microphone_off",
                make.words("buttons.microphoneDisableTitle"),
                off,
            )
            .with_icon(icon::MIC_SLASH)
            .sharing(180.0),
        );
        says
    })
}

/// The buttons at the end of the hub's header.
pub fn tools(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let caps = state.snapshot.capabilities;
    let mut out = Vec::new();
    let button = |id: &str, name: &str, mark| {
        Node::button(id, make.words(name), Act::named(id)).with_icon(mark)
    };
    if matches!(
        state.snapshot.status,
        ConnectionStatus::Connected | ConnectionStatus::Reconnecting
    ) {
        out.push(button("hub:resume", "client.resume", icon::PLAY).with_tone(Tone::Primary));
    }
    if state.hub.sealskin.is_some() {
        out.push(button("hub:refresh", "client.refresh", icon::REPEAT));
    }
    out.push(button(
        "theme:toggle",
        "toggleThemeTitle",
        if state.theme_dark {
            icon::SUN
        } else {
            icon::MOON
        },
    ));
    if caps.is_native && !caps.is_mobile {
        out.push(button("hub:win_min", "client.minimize", icon::MINUS));
        out.push(button("hub:win_max", "client.maximize", icon::FULLSCREEN));
        out.push(button("hub:win_close", "common.close", icon::CLOSE).with_tone(Tone::Danger));
    }
    out
}

/// What the tab in front shows.
pub fn body(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let mut out = Vec::new();
    if let Some(launch) = state
        .hub
        .sealskin
        .as_ref()
        .and_then(|w| w.active_launch.as_ref())
    {
        let what = match &launch.error {
            Some(error) => Node::text("launch:error", clean(error), Prose::Alarm),
            None => Node::new(
                "launch:progress",
                format!(
                    "{} \u{b7} {}",
                    clean(&launch.app_name),
                    clean(&launch.stage)
                ),
                What::Meter {
                    at: f32::from(launch.pct) / 100.0,
                    value: format!("{}%", launch.pct),
                },
            ),
        };
        out.push(what);
    }
    match state.hub.active_tab {
        HubTab::DirectHosts => out.extend(hosts(&make)),
        HubTab::SealSkinApps => out.extend(apps(&make)),
        HubTab::RunningSessions => out.extend(sessions(&make)),
        HubTab::PairConnect => out.extend(add(&make)),
    }
    out
}

/// A hint with the button that leads to adding something.
fn nothing(make: &Make<'_>, says: &str) -> Vec<Node> {
    vec![
        Node::text("hub:nothing", make.t.t(says), Prose::Body),
        Node::button(
            "hub:tab:3:go",
            make.words("client.add"),
            Act::named("hub:tab:3"),
        )
        .with_icon(icon::PLUG)
        .with_tone(Tone::Primary)
        .sharing(200.0),
    ]
}

/// The hosts that were saved.
fn hosts(make: &Make<'_>) -> Vec<Node> {
    let saved = &make.s.hub.saved_hosts;
    let mut out = if saved.is_empty() {
        nothing(make, "client.noHosts")
    } else {
        saved.iter().map(|host| one_host(make, host)).collect()
    };
    out.extend(newer(make));
    out.extend(kept(make));
    out
}

/// Where the program keeps the user's things, with what moves all of it beside the program and what
/// removes it, which asks first.
fn kept(make: &Make<'_>) -> Option<Node> {
    const FORGET: &str = "kept:forget";
    let place = make.s.kept.as_ref()?;
    let run = |tool: &str| Act::Run(UiCommand::PageTool(tool.to_owned()));
    let said = |id: &str, text: &str, folder: &str| {
        let text = make.t.t_fmt(text, &[("folder", &clean(folder))]);
        Node::text(id, text, Prose::Body)
    };
    let mut rows = vec![said("kept:folder", "client.keptIn", &place.folder)];
    if let Some(folder) = &place.refused {
        let why = if place.from_internet {
            "client.keptInternet"
        } else {
            "client.keptRefused"
        };
        rows.push(said("kept:refused", why, folder));
    }
    if make.s.asked == FORGET {
        let sure = make.t.t("client.forgetSure");
        rows.push(Node::text("kept:sure", sure, Prose::Body));
        // Behind the question and where the button was, so that a second click of the first removes nothing.
        let none = Act::Ask(String::new());
        rows.push(Node::button("ask:none", make.words("files.cancel"), none));
        let yes = Node::button("kept:forget:yes", make.words("client.remove"), run(FORGET));
        rows.push(yes.with_tone(Tone::Danger));
    } else {
        let mut tools = Vec::new();
        if let Some(folder) = &place.beside {
            rows.push(said("kept:beside:what", "client.keepBesideTitle", folder));
            let name = make.words("client.keepBeside");
            tools.push(Node::button("kept:beside", name, run("kept:beside")).sharing(200.0));
        }
        let ask = Act::Ask(FORGET.to_owned());
        tools.push(Node::button(FORGET, make.words("client.forgetAll"), ask).sharing(200.0));
        rows.push(Node::group("kept:tools", tools));
    }
    let card = make.card("kept", "client.keptTitle", rows)?;
    Some(card.wide(Width::Full))
}

/// The program's version, with the switches for being told of a newer one and for its place in the
/// desktop's menu, and what each of them does.
fn newer(make: &Make<'_>) -> Option<Node> {
    let mut card = make.tools("newer", "client.newerLabel")?;
    concat!("Selkies Client ", env!("CARGO_PKG_VERSION")).clone_into(&mut card.name);
    for (tool, what) in [
        ("newer_version", "client.newerTitle"),
        ("menu_entry", "client.menuTitle"),
    ] {
        if make.s.page_tools.iter().any(|one| one.id == tool) {
            let id = format!("{tool}:what");
            card.children
                .push(Node::text(id, make.t.t(what), Prose::Body));
        }
    }
    Some(card.wide(Width::Full))
}

/// One saved host.
fn one_host(make: &Make<'_>, host: &SavedHost) -> Node {
    let mut badges = Vec::new();
    if host.tls_fingerprint.is_some() {
        badges.push((make.words("client.pinned"), true));
    }
    let what = What::Item {
        sub: clean(&host.url),
        badges,
        picture: Picture::Mark(icon::MONITOR),
        tile: true,
    };
    let mut node = Node::new(format!("host:{}", host.id), clean(&host.name), what)
        .acting(Act::Named(format!("hub:connect:{}", host.id)))
        .sharing(300.0);
    let removing = format!("host:{}", host.id);
    node.children = if make.s.asked == removing {
        vec![
            Node::button(
                "ask:none",
                make.words("files.cancel"),
                Act::Ask(String::new()),
            )
            .sharing(90.0),
            Node::button(
                format!("host:forget:{}", host.id),
                make.words("client.remove"),
                Act::Run(UiCommand::HubRemoveHost {
                    id: host.id.clone(),
                }),
            )
            .with_tone(Tone::Danger)
            .sharing(90.0),
        ]
    } else {
        vec![
            Node::button(
                format!("host:connect:{}", host.id),
                make.words("hub.connect"),
                Act::Named(format!("hub:connect:{}", host.id)),
            )
            .with_icon(icon::PLAY)
            .with_tone(Tone::Primary)
            .sharing(90.0),
            Node::button(
                format!("host:edit:{}", host.id),
                make.words("client.edit"),
                Act::Named(format!("hub:edit:{}", host.id)),
            )
            .with_icon(icon::PENCIL)
            .sharing(90.0),
            Node::button(
                format!("host:remove:{}", host.id),
                make.words("client.remove"),
                Act::Ask(removing),
            )
            .with_icon(icon::CLOSE)
            .sharing(90.0),
        ]
    };
    node
}

/// The workspace's name and whether it answers.
fn workspace(make: &Make<'_>, held: &SealSkinWorkspace) -> Node {
    let (words, good) = if held.connected {
        ("client.connected", true)
    } else {
        ("client.disconnected", false)
    };
    Node::new(
        "workspace",
        clean(&held.server_url),
        What::Line {
            value: make.words(words),
            good: Some(good),
        },
    )
}

/// The apps the workspace offers.
fn apps(make: &Make<'_>) -> Vec<Node> {
    let Some(held) = &make.s.hub.sealskin else {
        return nothing(make, "client.noWorkspace");
    };
    let words = make.s.text("hub:search").to_lowercase();
    let mut out = vec![
        workspace(make, held),
        Node::field(
            "hub:search",
            make.words("client.search"),
            make.s.text("hub:search"),
            Act::None,
        )
        .saying_while_empty(make.t.t("client.search")),
    ];
    out.extend(opening(make, held));
    if let Some(homes) = &held.homes {
        out.push(Node {
            width: Width::Full,
            ..home_pick(make, homes)
        });
    }
    if held.connected {
        let what = What::Switch { on: held.in_room };
        let name = make.words("room.inRoom");
        out.push(Node::new("hub:in_room", name, what).acting(Act::named("hub:in_room")));
    }
    let opening = held.opening.as_ref();
    let is_named = |app: &&SealSkinAppCard| {
        app.name.to_lowercase().contains(&words) || app.category.to_lowercase().contains(&words)
    };
    let opens =
        |app: &&SealSkinAppCard| app.url_support || opening.is_none_or(|opening| !opening.is_link);
    let mut apps: Vec<_> = held.apps.iter().filter(is_named).filter(opens).collect();
    let file = opening.filter(|opening| !opening.is_link);
    if let Some((_, ending)) = file.and_then(|file| file.name.rsplit_once('.')) {
        // Those that open such a file by their own word come first; any other may as well.
        let takes = |known: &String| known.eq_ignore_ascii_case(ending);
        apps.sort_by_key(|app| !app.extensions.iter().any(takes));
    }
    for app in apps {
        let picture = make
            .s
            .hub_app_logo(&app.id)
            .map_or(Picture::Letter, |(id, icon)| {
                Picture::Texture(id, [icon.width, icon.height])
            });
        let mut badges = Vec::new();
        if app.running_count > 0 {
            badges.push((format!("{} \u{25b6}", app.running_count), true));
        }
        if app.nvidia_support || app.dri3_support {
            badges.push(("GPU".to_owned(), false));
        }
        let what = What::Item {
            sub: clean(&app.category),
            badges,
            picture,
            tile: true,
        };
        out.push(
            Node::new(format!("hub:app:{}", app.id), clean(&app.name), what)
                .acting(Act::Named(format!("hub:launch:{}", app.id)))
                .sharing(180.0),
        );
    }
    if let Some(homes) = &held.homes {
        out.extend(home_folders(make, homes).map(|card| Node {
            width: Width::Full,
            ..card
        }));
    }
    out
}

/// What is in hand to open, or the ways to take something.
fn opening(make: &Make<'_>, held: &SealSkinWorkspace) -> Vec<Node> {
    if let Some(opening) = &held.opening {
        let says = make.t.t("client.openingSays");
        let says = says.replace("{name}", &clean(&opening.name));
        return vec![
            Node::text("opening:say", says, Prose::Body).sharing(420.0),
            Node::button(
                "hub:open_nothing",
                make.words("fileDialog.cancel"),
                Act::named("hub:open_nothing"),
            )
            .sharing(110.0),
        ];
    }
    let link = make.s.text("hub:link");
    vec![
        Node::field(
            "hub:link",
            make.words("client.address"),
            link,
            Act::named("hub:open_link"),
        )
        .saying_while_empty("https://")
        .sharing(420.0),
        Node::button(
            "hub:open_link",
            make.words("client.launch"),
            Act::named("hub:open_link"),
        )
        .disabled_if(!crate::act::is_link(link.trim()))
        .sharing(110.0),
        Node {
            width: Width::Full,
            ..Node::button(
                "hub:choose_file",
                make.words("client.openFile"),
                Act::named("hub:choose_file"),
            )
        },
    ]
}

/// Where the next launch keeps its files.
fn home_pick(make: &Make<'_>, homes: &Homes) -> Node {
    let label = |pick: &str| match pick {
        "auto" => make.words("client.homeAuto"),
        "cleanroom" => make.words("client.homeNone"),
        name => clean(name),
    };
    let picks = ["auto", "cleanroom"].into_iter();
    let picks = picks.chain(homes.names.iter().map(String::as_str));
    let picks = picks
        .map(|pick| {
            make.pick(
                format!("hub:home:{pick}"),
                label(pick),
                pick == homes.picked,
            )
        })
        .collect();
    make.list(
        "list:home",
        make.words("client.home"),
        label(&homes.picked),
        picks,
    )
}

/// The home folders the user named, and the way to another.
fn home_folders(make: &Make<'_>, homes: &Homes) -> Option<Node> {
    let name = make.s.text("home:name");
    let mut inside = vec![
        Node::text("homes:say", make.t.t("client.homesSay"), Prose::Body),
        Node::field(
            "home:name",
            make.words("client.homeName"),
            name,
            Act::named("hub:home_create"),
        )
        .with_hint(make.t.t("client.homeNameHint"))
        .sharing(220.0),
        Node::button(
            "hub:home_create",
            make.words("client.homeCreate"),
            Act::named("hub:home_create"),
        )
        .with_icon(icon::CHECK)
        .disabled_if(!crate::act::is_home_name(name.trim()))
        .sharing(140.0),
    ];
    for home in &homes.names {
        inside.push(Node {
            children: vec![
                Node::text(format!("home:{home}"), clean(home), Prose::Body).sharing(220.0),
                Node::button(
                    format!("hub:home_delete:{home}"),
                    make.words("client.remove"),
                    Act::Named(format!("hub:home_delete:{home}")),
                )
                .with_tone(Tone::Danger)
                .sharing(90.0),
            ],
            ..Node::new(format!("home:line:{home}"), "", What::Bar)
        });
    }
    make.card("homes", "client.homes", inside)
}

/// The sessions that run in the workspace.
fn sessions(make: &Make<'_>) -> Vec<Node> {
    let Some(held) = &make.s.hub.sealskin else {
        return nothing(make, "client.noWorkspace");
    };
    let mut out = vec![workspace(make, held)];
    out.extend(opening(make, held));
    if held.running.is_empty() {
        out.push(Node::text(
            "hub:none",
            make.t.t("client.noSessions"),
            Prose::Body,
        ));
    }
    for session in &held.running {
        let id = &session.session_id;
        let picture = make
            .s
            .hub_session_preview(id)
            .or_else(|| make.s.hub_app_logo(&session.app_id))
            .map_or(Picture::Mark(icon::MONITOR), |(tex, icon)| {
                Picture::Texture(tex, [icon.width, icon.height])
            });
        // All that is listed here runs, so only another state is worth a word.
        let says = Some(&session.status).filter(|now| !now.eq_ignore_ascii_case("running"));
        let what = What::Item {
            sub: says.map(|now| clean(now)).unwrap_or_default(),
            badges: Vec::new(),
            picture,
            tile: true,
        };
        let mut node =
            Node::new(format!("hub:session:{id}"), clean(&session.app_name), what).sharing(280.0);
        let opens = held.opening.as_ref().is_some_and(|opening| {
            let app = held.apps.iter().find(|app| app.id == session.app_id);
            !opening.is_link || app.is_some_and(|app| app.url_support)
        });
        if opens && session.can_reattach {
            node.act = Act::Named(format!("hub:open_in:{id}"));
            node.children.push(
                Node::button(
                    format!("hub:open_in:{id}"),
                    make.words("client.launch"),
                    node.act.clone(),
                )
                .with_icon(icon::PLAY)
                .with_tone(Tone::Primary)
                .sharing(90.0),
            );
        } else if session.can_reattach {
            node.act = Act::Named(format!("hub:reattach:{id}"));
            node.children.push(
                Node::button(
                    format!("hub:reattach:{id}"),
                    make.words("client.resume"),
                    node.act.clone(),
                )
                .with_icon(icon::PLAY)
                .with_tone(Tone::Primary)
                .sharing(90.0),
            );
        }
        node.children.push(
            Node::button(
                format!("hub:stop:{id}"),
                make.words("sections.media.stop"),
                Act::Named(format!("hub:stop:{id}")),
            )
            .with_icon(icon::STOP)
            .with_tone(Tone::Danger)
            .sharing(90.0),
        );
        out.push(node);
    }
    out
}

/// The forms that add a host or a workspace.
fn add(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let field = |id: &str, name: &str, empty: &str, secret: bool| {
        let mut node = Node::field(
            id,
            make.words(name),
            s.text(id),
            Act::named("hub:host:connect"),
        )
        .saying_while_empty(empty);
        if let What::Field {
            secret: covered, ..
        } = &mut node.what
        {
            *covered = secret;
        }
        node.sharing(220.0)
    };
    let ready = !s.text("host:url").trim().is_empty();
    let editing = !s.text("host:id").is_empty();
    let mut host = vec![
        field("host:url", "client.address", "https://", false),
        field("host:name", "files.name", "", false),
        field("host:user", "client.user", "", false),
        field("host:password", "client.password", "", true),
        Node::button(
            "hub:host:save",
            make.words(if editing {
                "client.save"
            } else {
                "client.saveHost"
            }),
            Act::named("hub:host:save"),
        )
        .with_icon(icon::CHECK)
        .disabled_if(!ready)
        .sharing(140.0),
        Node::button(
            "hub:host:connect",
            make.words("hub.connect"),
            Act::named("hub:host:connect"),
        )
        .with_icon(icon::PLAY)
        .with_tone(Tone::Primary)
        .disabled_if(!ready)
        .sharing(140.0),
    ];
    if s.hub.leaves_login {
        let says = make.t.t("client.loginStays");
        host.insert(4, Node::text("host:says", says, Prose::Body));
    }
    let code = s.text("pair:code");
    let pair = vec![
        Node::text("pair:says", make.t.t("client.pairSays"), Prose::Body),
        Node::field(
            "pair:code",
            make.words("client.pairCode"),
            code,
            Act::named("hub:pair"),
        )
        .saying_while_empty("sealskin://"),
        Node::button(
            "hub:pair",
            make.words("client.pair"),
            Act::Run(UiCommand::HubPairSealSkin {
                target: code.trim().to_owned(),
            }),
        )
        .with_icon(icon::PLUG)
        .with_tone(Tone::Primary)
        .disabled_if(code.trim().is_empty()),
    ];
    [
        make.card("host", "client.host", host),
        make.card("pair", "client.workspace", pair),
    ]
    .into_iter()
    .flatten()
    .map(|card| Node {
        width: Width::Share(360.0),
        ..card
    })
    .collect()
}

/// The host the form describes, as the host program takes it.
pub fn typed_host(state: &UiState) -> serde_json::Value {
    let url = state.text("host:url").trim().to_owned();
    let url = if url.contains("://") {
        url
    } else {
        format!("https://{url}")
    };
    let name = state.text("host:name").trim();
    json!({
        "id": state.text("host:id"),
        "url": url,
        "name": if name.is_empty() { url.as_str() } else { name },
        "username": state.text("host:user"),
        "password": state.text("host:password"),
    })
}
