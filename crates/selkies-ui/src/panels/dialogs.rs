/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What opens over everything else: the files, the apps, finding a control, a file an application
//! asks for, the side a second screen goes, and the diagnostics.

use serde_json::json;

use super::{Make, View};
use crate::contract::UiCommand;
use crate::icons::ui as icon;
use crate::room::NAME;
use crate::state::{
    AppEntry, AppJobInfo, CertificateAsk, FileEntry, HomeAsk, LinkAsk, ModalKind, UiState,
};
use crate::tree::{Act, Node, Picture, Prose, Tone, What, Width, clean};

/// What is open over the interface.
pub struct Dialog {
    /// What it is called.
    pub title: String,
    /// The widest and tallest it gets.
    pub size: [f32; 2],
    /// Whether the dialog keeps its full window height instead of shrinking around an empty body.
    pub fill_height: bool,
    /// The rows that stay above what scrolls.
    pub head: Vec<Node>,
    /// What scrolls.
    pub body: Vec<Node>,
    /// The buttons that stay below it.
    pub foot: Vec<Node>,
}

/// The target size of the currently open dialog, if any, without allocating its node tree.
pub fn dialog_size(state: &UiState) -> Option<[f32; 2]> {
    if state.certificate.is_some() {
        return Some([480.0, 560.0]);
    }
    if state.link.is_some() {
        return Some([480.0, 480.0]);
    }
    if state.home_ask.is_some() {
        return Some([480.0, 380.0]);
    }
    if state.screen_placement.open {
        return Some([380.0, 260.0]);
    }
    if let Some(asked) = state.file_prompts.first() {
        return Some(if asked.in_session {
            [640.0, 560.0]
        } else {
            [520.0, 280.0]
        });
    }
    match state.modal {
        ModalKind::None => None,
        ModalKind::Files => Some([820.0, 620.0]),
        ModalKind::Apps => {
            if state.apps.selected_app.is_some() {
                Some(
                    if state.active_shell == crate::contract::UiShellId::Classic {
                        [580.0, 580.0]
                    } else {
                        [640.0, 640.0]
                    },
                )
            } else {
                Some([920.0, 720.0])
            }
        }
        ModalKind::CommandPalette => Some([560.0, 620.0]),
        ModalKind::Diagnostics => Some([640.0, 640.0]),
    }
}

/// The dialog that is open, if one is.
pub fn dialog(state: &UiState) -> Option<Dialog> {
    let make = Make::new(state);
    if let Some(asked) = &state.certificate {
        return Some(certificate(&make, asked));
    }
    if let Some(asked) = &state.link {
        return Some(link(&make, asked));
    }
    if let Some(asked) = &state.home_ask {
        return Some(home(&make, asked));
    }
    if state.screen_placement.open {
        return Some(sides(&make));
    }
    if let Some(asked) = state.file_prompts.first() {
        return Some(file_prompt(&make, asked));
    }
    match state.modal {
        ModalKind::None => None,
        ModalKind::Files => Some(files(&make)),
        ModalKind::Apps => Some(apps(&make)),
        ModalKind::CommandPalette => Some(find(&make)),
        ModalKind::Diagnostics => Some(diagnostics(&make)),
    }
}

/// The controls of every view whose name or hint has the words typed, usable where they are found.
fn find(make: &Make<'_>) -> Dialog {
    let words = make.s.text("find").to_lowercase();
    let field = Node::field(
        "find",
        make.words("client.search"),
        make.s.text("find"),
        Act::None,
    )
    .saying_while_empty(make.t.t("palette.placeholder"));
    let mut body = Vec::new();
    for (_, view) in View::available(make.s) {
        for card in view.cards(make.s) {
            let hits: Vec<Node> = card
                .children
                .into_iter()
                .filter(|node| {
                    (node.is_control() || !node.children.is_empty())
                        && (node.name.to_lowercase().contains(&words)
                            || node.hint.to_lowercase().contains(&words))
                })
                .collect();
            if !hits.is_empty() {
                body.push(Node {
                    width: Width::Full,
                    children: hits,
                    ..Node::card(format!("found:{}", card.id), card.name, Vec::new())
                });
            }
        }
    }
    Dialog {
        title: make.words("client.search"),
        size: [560.0, 620.0],
        fill_height: false,
        head: vec![field],
        body,
        foot: Vec::new(),
    }
}

/// The four sides a second screen can go to.
fn sides(make: &Make<'_>) -> Dialog {
    let sides = [
        ("up", "sections.screen.sideUp"),
        ("left", "sections.screen.sideLeft"),
        ("right", "sections.screen.sideRight"),
        ("down", "sections.screen.sideDown"),
    ];
    let body = sides
        .into_iter()
        .zip(make.s.screen_placement.available_sides)
        .filter(|(_, open)| *open)
        .map(|((side, name), _)| {
            let id = format!("display2:launch:{side}");
            Node::button(id.clone(), make.words(name), Act::Named(id))
                .with_icon(icon::MONITOR)
                .sharing(150.0)
        })
        .collect();
    Dialog {
        title: make.words("sections.screen.addScreenTitle"),
        size: [380.0, 260.0],
        fill_height: false,
        head: Vec::new(),
        body,
        foot: Vec::new(),
    }
}

/// A fingerprint as it is compared by eye: pairs of digits, eight to a line, as a server's own tools
/// write them.
fn fingerprint_lines(fingerprint: &str) -> Vec<String> {
    let digits = fingerprint.rsplit(':').next().unwrap_or_default();
    let whole = digits.len() == 64 && digits.bytes().all(|b| b.is_ascii_hexdigit());
    if !whole {
        // Not one this knows how to group: shown as it is, never cut to what fits.
        return vec![clean(fingerprint)];
    }
    let digits = digits.to_ascii_uppercase();
    let pairs: Vec<&str> = (0..64).step_by(2).map(|at| &digits[at..at + 2]).collect();
    pairs.chunks(8).map(|line| line.join(":")).collect()
}

/// Whether to trust a certificate nobody has vouched for. One that took the place of a trusted one
/// is a warning, and is trusted only after the user has said they know why.
fn certificate(make: &Make<'_>, asked: &CertificateAsk) -> Dialog {
    let answer = |word: &str| {
        Act::Run(UiCommand::SetSetting {
            key: "certificate".to_owned(),
            value: json!(word),
        })
    };
    let address = clean(&asked.address);
    let (title, says, prose) = if asked.changed {
        (
            "certificate.changedTitle",
            "certificate.changedSays",
            Prose::Alarm,
        )
    } else {
        ("certificate.newTitle", "certificate.newSays", Prose::Body)
    };
    let mut body = vec![
        Node::text("certificate:address", address, Prose::Heading),
        Node::text("certificate:says", make.t.t(says), prose),
        Node::text(
            "certificate:kind",
            make.t.t("certificate.fingerprint"),
            Prose::Body,
        ),
    ];
    let lines = fingerprint_lines(&asked.fingerprint);
    body.extend(
        lines
            .into_iter()
            .enumerate()
            .map(|(at, line)| Node::text(format!("certificate:line:{at}"), line, Prose::Console)),
    );
    let mut trust = Node::button(
        "certificate:trust",
        make.words("certificate.trust"),
        answer("trust"),
    )
    .sharing(180.0);
    if asked.changed {
        body.push(
            Node::new(
                "certificate:sure",
                make.words("certificate.sure"),
                What::Switch { on: asked.sure },
            )
            .acting(Act::named("certificate:sure")),
        );
        trust.disabled = !asked.sure;
        if asked.sure {
            trust = trust.with_tone(Tone::Danger);
        }
    }
    Dialog {
        title: make.words(title),
        size: [480.0, 560.0],
        fill_height: false,
        head: Vec::new(),
        body,
        foot: vec![
            Node::button(
                "certificate:cancel",
                make.words("fileDialog.cancel"),
                answer("cancel"),
            )
            .with_tone(Tone::Primary)
            .sharing(120.0),
            trust,
        ],
    }
}

/// Whether to go where a link leads that this program did not make.
fn link(make: &Make<'_>, asked: &LinkAsk) -> Dialog {
    let answer = |word: &str| {
        Act::Run(UiCommand::SetSetting {
            key: "link".to_owned(),
            value: json!(word),
        })
    };
    if asked.room {
        return door(make, asked, answer);
    }
    let mut body = vec![
        Node::text("link:address", clean(&asked.address), Prose::Heading),
        Node::text("link:says", make.t.t("link.says"), Prose::Body),
    ];
    if asked.signs_in {
        let says = make.t.t("link.signsIn");
        body.push(Node::text("link:signs_in", says, Prose::Body));
    }
    if let Some(app) = &asked.starts {
        body.extend([
            Node::text("link:starts", make.t.t("link.starts"), Prose::Body),
            Node::text("link:app", clean(app), Prose::Console),
        ]);
    }
    if let Some(page) = asked.opens.as_deref().map(clean) {
        let says = match asked.starts {
            Some(_) => page,
            None => make.t.t("client.openingSays").replace("{name}", &page),
        };
        body.push(Node::text("link:opens", says, Prose::Body));
    }
    Dialog {
        title: make.words("link.title"),
        size: [480.0, 480.0],
        fill_height: false,
        head: Vec::new(),
        body,
        foot: vec![
            Node::button(
                "link:cancel",
                make.words("fileDialog.cancel"),
                answer("cancel"),
            )
            .with_tone(Tone::Primary)
            .sharing(120.0),
            Node::button("link:open", make.words("hub.connect"), answer("open")).sharing(180.0),
        ],
    }
}

/// Whether to go into a room, and under what name.
fn door(make: &Make<'_>, asked: &LinkAsk, answer: impl Fn(&str) -> Act) -> Dialog {
    let asks = make.t.t("room.name");
    let name = make.s.text(NAME);
    let named = !name.trim().is_empty();
    // A key that is pressed in the field is meant for it.
    let enter = if named { answer("open") } else { Act::None };
    let mut body = vec![Node::text(
        "link:address",
        clean(&asked.address),
        Prose::Heading,
    )];
    if !asked.typed {
        body.push(Node::text("link:says", make.t.t("link.says"), Prose::Body));
    }
    body.extend([
        Node::text("link:room", make.t.t("room.joinSays"), Prose::Body),
        Node::field(NAME, asks, name, enter),
    ]);
    Dialog {
        title: make.words("room.joinTitle"),
        size: [480.0, 480.0],
        fill_height: false,
        head: Vec::new(),
        body,
        foot: vec![
            Node::button(
                "link:cancel",
                make.words("fileDialog.cancel"),
                answer("cancel"),
            )
            .sharing(120.0),
            Node::button("link:open", make.words("room.join"), answer("open"))
                .with_tone(Tone::Primary)
                .disabled_if(!named)
                .sharing(180.0),
        ],
    }
}

/// Whether to delete a home folder, or what to do about one that a session has already.
fn home(make: &Make<'_>, asked: &HomeAsk) -> Dialog {
    let answer = |word: &str, name: &str| {
        let act = Act::Run(UiCommand::SetSetting {
            key: "home_ask".to_owned(),
            value: json!(word),
        });
        Node::button(format!("home_ask:{word}"), make.words(name), act).sharing(150.0)
    };
    let cancel = answer("cancel", "fileDialog.cancel");
    let (title, name, says, foot) = match asked {
        HomeAsk::Delete { home } => (
            "client.homeDeleteTitle",
            home,
            make.t
                .t("client.homeDeleteSays")
                .replace("{home}", &clean(home)),
            vec![
                cancel.with_tone(Tone::Primary),
                answer("delete", "client.remove").with_tone(Tone::Danger),
            ],
        ),
        HomeAsk::InUse { home, app } => (
            "client.homeUsedTitle",
            home,
            make.t
                .t("client.homeUsedSays")
                .replace("{app}", &clean(app))
                .replace("{home}", &clean(home)),
            vec![
                cancel,
                answer("launch", "client.homeShare"),
                answer("open", "client.homeOpen").with_tone(Tone::Primary),
            ],
        ),
    };
    Dialog {
        title: make.words(title),
        size: [480.0, 380.0],
        fill_height: false,
        head: Vec::new(),
        body: vec![
            Node::text("home_ask:name", clean(name), Prose::Heading),
            Node::text("home_ask:says", says, Prose::Body),
        ],
        foot,
    }
}

/// After how many refusals in a row a question can be answered for all that are still to come.
const ENOUGH: u8 = 2;

/// An application of the session asks for a file, or for a place to save one.
fn file_prompt(make: &Make<'_>, asked: &crate::state::FilePrompt) -> Dialog {
    let answer = |what: &str| {
        Act::Run(UiCommand::AnswerFilePrompt {
            id: asked.id.clone(),
            answer: what.to_owned(),
        })
    };
    if asked.in_session {
        return session_prompt(make, asked);
    }
    let name = clean(&asked.name);
    let (title, says, choose) = match (asked.save, asked.directory) {
        (true, _) => (
            "fileDialog.saveTitle",
            make.t
                .t_fmt("fileDialog.saveDescription", &[("name", &name)]),
            "fileDialog.save",
        ),
        (false, true) => (
            "fileDialog.openTitle",
            make.t.t("fileDialog.openDescription").to_owned(),
            "fileDialog.chooseFolder",
        ),
        (false, false) => (
            "fileDialog.openTitle",
            make.t.t("fileDialog.openDescription").to_owned(),
            "fileDialog.choose",
        ),
    };
    Dialog {
        title: make.words(title),
        size: [520.0, 280.0],
        fill_height: false,
        head: Vec::new(),
        body: vec![Node::text("prompt:says", says, Prose::Body)],
        foot: [
            Some(
                Node::button(
                    "prompt:cancel",
                    make.words("fileDialog.cancel"),
                    answer("cancel"),
                )
                .sharing(100.0),
            ),
            (make.s.file_refusals >= ENOUGH).then(|| {
                let name = make.words("fileDialog.noMore");
                Node::button("prompt:never", name, answer("never")).sharing(200.0)
            }),
            Some(
                Node::button(
                    "prompt:session",
                    make.words("fileDialog.sessionFiles"),
                    Act::named("prompt:session"),
                )
                .sharing(120.0),
            ),
            Some(
                Node::button("prompt:choose", make.words(choose), answer("device"))
                    .with_tone(Tone::Primary)
                    .sharing(180.0),
            ),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// What the application is answered with from the session's files, once enough is picked.
pub(crate) fn from_session(state: &UiState) -> Option<UiCommand> {
    let asked = state.file_prompts.first()?;
    let folder = state.files.cwd.trim_matches('/');
    let name = state.text("prompt:name").trim();
    let (at, name) = if asked.save {
        let is_name = !name.is_empty() && !name.contains('/');
        (vec![folder.to_owned()], Some(is_name.then_some(name)?))
    } else if asked.directory {
        let folder = if folder.is_empty() { "." } else { folder };
        (vec![folder.to_owned()], None)
    } else {
        (asked.picked.clone(), None)
    };
    let is_listed = !state.files.loading && state.files.error.is_none();
    (is_listed && !at.is_empty()).then(|| UiCommand::AnswerFromSession {
        id: asked.id.clone(),
        at,
        name: name.map(str::to_owned),
    })
}

/// The session's own files, for an application that asks for one or for a place to save one.
fn session_prompt(make: &Make<'_>, asked: &crate::state::FilePrompt) -> Dialog {
    let s = make.s;
    let name = s.text("prompt:name").trim();
    let mut head = vec![
        Node::text(
            "prompt:says",
            make.t.t("fileDialog.sessionDescription"),
            Prose::Body,
        ),
        crumbs(make),
    ];
    let replaces = asked.save && s.files.entries.iter().any(|f| !f.is_dir && f.name == name);
    if asked.save {
        head.push(Node::field(
            "prompt:name",
            make.words("fileDialog.fileName"),
            s.text("prompt:name"),
            Act::named("prompt:take"),
        ));
    }
    if replaces {
        let says = make
            .t
            .t_fmt("fileDialog.replaceWarning", &[("name", &clean(name))]);
        head.push(Node::text("prompt:replaces", says, Prose::Alarm));
    }
    let row = |file: &&FileEntry| {
        let row = file_row(file, None, s.finger_sized);
        if file.is_dir || asked.directory {
            return row;
        }
        let what = What::Chip {
            on: asked.picked.contains(&file.path),
            sub: about(file),
        };
        let mut node = Node::new(row.id, row.name, what).with_icon(icon::FILE);
        node.act = Act::Named(format!("prompt:pick:{}", file.path));
        node
    };
    let mut body: Vec<Node> = listed(s).iter().map(row).collect();
    if body.is_empty() || s.files.error.is_some() {
        body = vec![none_listed(make, "fileDialog.empty")];
    }
    let (title, take) = match (asked.save, asked.directory) {
        (true, _) if replaces => ("fileDialog.saveTitle", "fileDialog.replace"),
        (true, _) => ("fileDialog.saveTitle", "fileDialog.saveHere"),
        (false, true) => ("fileDialog.openTitle", "fileDialog.useFolder"),
        (false, false) => ("fileDialog.openTitle", "fileDialog.open"),
    };
    let button =
        |id: &'static str, words: &str| Node::button(id, make.words(words), Act::named(id));
    Dialog {
        title: make.words(title),
        size: [640.0, 560.0],
        fill_height: true,
        head,
        body,
        foot: vec![
            Node::button(
                "prompt:cancel",
                make.words("fileDialog.cancel"),
                Act::Run(UiCommand::AnswerFilePrompt {
                    id: asked.id.clone(),
                    answer: "cancel".to_owned(),
                }),
            )
            .sharing(100.0),
            button("prompt:device", "fileDialog.thisComputer").sharing(120.0),
            if from_session(s).is_some() {
                button("prompt:take", take).with_tone(Tone::Primary)
            } else {
                button("prompt:take", take).disabled_if(true)
            }
            .sharing(140.0),
        ],
    }
}

/// Why no file is listed: the server's error, that the list still comes, or that the folder is `empty`.
fn none_listed(make: &Make<'_>, empty: &str) -> Node {
    let held = &make.s.files;
    match &held.error {
        Some(error) => Node::text("files:error", clean(error), Prose::Alarm),
        None if held.loading => Node::text("files:none", make.t.t("files.loading"), Prose::Body),
        None => Node::text("files:none", make.t.t(empty), Prose::Body),
    }
}

/// The way to the folder that is listed, each part of which leads there.
fn crumbs(make: &Make<'_>) -> Node {
    let cwd = &make.s.files.cwd;
    let classic = make.s.active_shell == crate::contract::UiShellId::Classic;
    if classic && !make.s.finger_sized {
        let mut path = vec![
            Node::button(
                "files:up",
                make.words("files.goBack"),
                Act::named("files:up"),
            )
            .with_icon(back(make))
            .with_hint(make.t.t("files.goBack"))
            .disabled_if(cwd.trim_matches('/').is_empty())
            .wide(Width::Own(38.0)),
            Node::button(
                "files:cd:",
                make.words("files.rootLabel"),
                Act::named("files:cd:"),
            )
            .wide(Width::Words),
        ];
        let parts: Vec<&str> = cwd.split('/').filter(|part| !part.is_empty()).collect();
        for (at, part) in parts.iter().enumerate().skip(parts.len().saturating_sub(3)) {
            let to = format!("files:cd:{}", parts[..=at].join("/"));
            path.push(Node::button(to.clone(), clean(part), Act::Named(to)).wide(Width::Words));
        }
        path.push(Node::group("files:crumb_pad", Vec::new()));
        return Node::bar("files:path", path);
    }
    let mut path = vec![
        Node::button(
            "files:up",
            make.words("files.goBack"),
            Act::named("files:up"),
        )
        .with_icon(back(make))
        .disabled_if(cwd.trim_matches('/').is_empty())
        .sharing(44.0),
        Node::button(
            "files:cd:",
            make.words("files.rootLabel"),
            Act::named("files:cd:"),
        )
        .sharing(44.0),
    ];
    let parts: Vec<&str> = cwd.split('/').filter(|part| !part.is_empty()).collect();
    for (at, part) in parts.iter().enumerate().skip(parts.len().saturating_sub(3)) {
        let to = format!("files:cd:{}", parts[..=at].join("/"));
        path.push(Node::button(to.clone(), clean(part), Act::Named(to)).sharing(44.0));
    }
    Node::group("files:path", path)
}

/// The stream's figures and settings as text to hand on.
fn diagnostics(make: &Make<'_>) -> Dialog {
    let mut body = vec![Node::text(
        "diagnostics:privacy",
        make.t.t("sections.stats.diagnosticsPrivacyNote"),
        Prose::Body,
    )];
    let mut cards = View::Stats.cards(make.s);
    cards.retain(|card| {
        matches!(
            card.id.as_str(),
            "card:pipeline" | "card:figures" | "card:host"
        )
    });
    body.extend(cards.into_iter().map(|card| Node {
        width: Width::Full,
        ..card
    }));
    // A page's come from its server as well, and are read here before they are passed on.
    let coming = make.s.device.browser && make.s.diagnostics_text.is_empty();
    if coming {
        let says = make.t.t("sections.stats.diagnosticsLoading");
        body.push(Node::text("diagnostics:coming", says, Prose::Body));
    }
    if !make.s.diagnostics_text.is_empty() {
        let text = What::Listing(make.s.diagnostics_text.clone());
        body.push(Node::new("diagnostics:text", "", text).wide(Width::Full));
    }
    let button = |what: &str, name: &str, mark| {
        Node::button(
            format!("diagnostics:{what}"),
            make.words(name),
            Act::Run(UiCommand::Diagnostics(what.to_owned())),
        )
        .disabled_if(coming)
        .with_icon(mark)
        .sharing(150.0)
    };
    Dialog {
        title: make.words("sections.stats.diagnosticsTitle"),
        size: [640.0, 640.0],
        fill_height: false,
        head: Vec::new(),
        body,
        foot: vec![
            button("copy", "sections.stats.diagnosticsCopy", icon::CLIPBOARD),
            button(
                "download",
                "sections.stats.diagnosticsDownload",
                icon::DOWNLOAD,
            )
            .with_tone(Tone::Primary),
        ],
    }
}

/// A size in the unit that keeps it short.
fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1_000.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1_000.0;
    }
    format!("{value:.1} TB")
}

/// The files of the session that the listing, the search, and the switch for hidden ones leave.
fn listed(state: &UiState) -> Vec<&FileEntry> {
    let words = state.text("files:find").to_lowercase();
    let mut out: Vec<&FileEntry> = state
        .files
        .entries
        .iter()
        .filter(|f| state.files.show_hidden || !f.name.starts_with('.'))
        .filter(|f| words.is_empty() || f.name.to_lowercase().contains(&words))
        .collect();
    out.sort_by_cached_key(|f| (!f.is_dir, f.name.to_lowercase()));
    out
}

/// The session's files.
fn files(make: &Make<'_>) -> Dialog {
    let s = make.s;
    let r = s.renderable();
    let held = &s.files;
    let named = |id: &str, name: &str, mark: &'static str| {
        Node::button(id, make.words(name), Act::named(id)).with_icon(mark)
    };

    let classic = s.active_shell == crate::contract::UiShellId::Classic;
    let tools_row = if classic && !s.finger_sized {
        let mut bar = vec![
            Node::field("files:find", "", s.text("files:find"), Act::None)
                .saying_while_empty(make.t.t("client.search"))
                .wide(Width::Full),
        ];
        if r.file_upload {
            bar.push(
                named("files:upload", "files.upload", icon::UPLOAD)
                    .with_tone(Tone::Primary)
                    .with_hint(make.t.t("files.upload"))
                    .wide(Width::Words),
            );
            bar.push(
                named("files:mkdir_open", "files.newFolder", icon::FOLDER)
                    .with_hint(make.t.t("files.newFolder"))
                    .wide(Width::Words),
            );
        }
        bar.push(
            Node::chip(
                "files:toggle_hidden",
                make.words("files.showHidden"),
                held.show_hidden,
                Act::named("files:toggle_hidden"),
            )
            .with_icon(icon::EYE)
            .with_hint(make.t.t("files.showHidden"))
            .wide(Width::Words),
        );
        Node::bar("files:tools", bar)
    } else {
        let mut tools = vec![
            Node::field(
                "files:find",
                make.words("client.search"),
                s.text("files:find"),
                Act::None,
            )
            .saying_while_empty(make.t.t("client.search"))
            .sharing(120.0),
        ];
        if r.file_upload {
            tools.push(
                named("files:upload", "files.upload", icon::UPLOAD)
                    .with_tone(Tone::Primary)
                    .sharing(120.0),
            );
        }
        if r.file_upload {
            tools.push(named("files:mkdir_open", "files.newFolder", icon::FOLDER).sharing(120.0));
        }
        tools.push(
            Node::chip(
                "files:toggle_hidden",
                make.words("files.showHidden"),
                held.show_hidden,
                Act::named("files:toggle_hidden"),
            )
            .with_icon(icon::EYE)
            .sharing(120.0),
        );
        Node::group("files:tools", tools)
    };
    let mut head = vec![crumbs(make), tools_row];
    if s.files_refused {
        let again = Act::Run(UiCommand::AllowFilePrompts);
        let mut says = Node::notice("files:refused", make.words("fileDialog.refused"), None);
        says.children.push(
            Node::button(
                "files:ask_again",
                make.words("fileDialog.allowAgain"),
                again,
            )
            .sharing(120.0),
        );
        head.push(says);
    }
    if held.new_folder_open {
        head.push(Node::group(
            "files:new",
            vec![
                Node::field(
                    "files:name",
                    make.words("files.folderName"),
                    s.text("files:name"),
                    Act::named("files:mkdir_confirm"),
                )
                .saying_while_empty(make.t.t("files.folderNamePlaceholder"))
                .sharing(120.0),
                named("files:mkdir_cancel", "files.cancel", icon::CLOSE).sharing(120.0),
                named("files:mkdir_confirm", "files.create", icon::CHECK)
                    .with_tone(Tone::Primary)
                    .sharing(120.0),
            ],
        ));
    }

    let entries = listed(s);
    let get = r.file_download.then(|| make.words("files.download"));
    let mut body: Vec<Node> = entries
        .iter()
        .map(|file| file_row(file, get.as_deref(), s.finger_sized))
        .collect();
    if held.error.is_some() || body.is_empty() {
        body.insert(0, none_listed(make, "files.emptyFolder"));
    }
    Dialog {
        title: make.words("sections.files.title"),
        size: [820.0, 620.0],
        fill_height: true,
        head,
        body,
        foot: vec![
            Node::text(
                "files:count",
                make.t.counted("files.itemCount", entries.len()),
                Prose::Body,
            )
            .sharing(120.0),
            named("files:refresh", "client.refresh", icon::REPEAT).sharing(120.0),
        ],
    }
}

/// A time as the server writes it, `2026-12-27T15:09:38.441789`, to the minute and as one reads it.
/// Any other stays as it is.
fn to_the_minute(time: &str) -> String {
    let shape = |(at, c): (usize, char)| match at {
        4 | 7 => c == '-',
        10 => c == 'T',
        13 => c == ':',
        _ => c.is_ascii_digit(),
    };
    match (time.get(..10), time.get(11..16)) {
        (Some(day), Some(minute)) if time.chars().take(16).enumerate().all(shape) => {
            format!("{day} {minute}")
        }
        _ => time.to_owned(),
    }
}

/// The mark of the way back, which only points there where one reads from the left.
fn back(make: &Make<'_>) -> &'static str {
    if make.s.locale.is_rtl() {
        ""
    } else {
        icon::ARROW_LEFT
    }
}

/// A file's size and its time.
fn about(file: &FileEntry) -> String {
    let size = file.size.filter(|_| !file.is_dir).map(size);
    let time = Some(&file.mtime).filter(|time| !time.is_empty());
    let time = time.map(|time| to_the_minute(&clean(time)));
    let about: Vec<String> = size.into_iter().chain(time).collect();
    about.join(" \u{b7} ")
}

/// One file or folder, with a button called `download` where it may be fetched. For a `finger` it is
/// a mark: beside a button of words there is little left of a file's name.
fn file_row(file: &FileEntry, download: Option<&str>, finger: bool) -> Node {
    let what = What::Item {
        sub: about(file),
        badges: Vec::new(),
        picture: Picture::Mark(if file.is_dir {
            icon::FOLDER
        } else {
            icon::FILE
        }),
        tile: false,
    };
    let mut node = Node::new(format!("file:{}", file.path), clean(&file.name), what);
    let get = if file.is_dir {
        "files:download_zip"
    } else {
        "files:download"
    };
    if file.is_dir {
        node.act = Act::Named(format!("files:cd:{}", file.path));
    } else if download.is_some() {
        node.act = Act::Named(format!("{get}:{}", file.path));
    }
    if let Some(name) = download {
        let id = format!("{get}:{}", file.path);
        let button = Node::button(id.clone(), name, Act::Named(id));
        node.children.push(if finger {
            button.with_icon(icon::DOWNLOAD).wide(Width::Own(48.0))
        } else {
            button
        });
    }
    node
}

/// The apps the listing, the search, the category, and the switch for installed ones leave.
fn offered(state: &UiState) -> Vec<&AppEntry> {
    let words = state.text("apps:find").to_lowercase();
    let held = &state.apps;
    held.entries
        .iter()
        .filter(|app| !held.installed_only || app.installed)
        .filter(|app| held.category_filter.is_empty() || app.category == held.category_filter)
        .filter(|app| {
            [&app.name, &app.full_name, &app.description]
                .iter()
                .any(|text| text.to_lowercase().contains(&words))
        })
        .collect()
}

/// An app's picture.
fn app_picture(state: &UiState, app: &AppEntry) -> Picture {
    app.icon_tex_id
        .or_else(|| state.icon_textures.by_app.get(&app.name).copied())
        .and_then(|id| {
            state
                .icon_textures
                .textures
                .get(&id)
                .map(|icon| Picture::Texture(id, [icon.width, icon.height]))
        })
        .unwrap_or(Picture::Letter)
}

/// What an app is called.
fn app_name(app: &AppEntry) -> String {
    clean(if app.full_name.is_empty() {
        &app.name
    } else {
        &app.full_name
    })
}

/// A job's state in a word, with how far it is.
fn job_words(make: &Make<'_>, job: &AppJobInfo) -> String {
    let phase = job.phase.as_deref().unwrap_or(&job.state);
    match job.progress {
        Some(share) if job.is_active() => {
            format!("{} {:.0}%", clean(phase), share.clamp(0.0, 1.0) * 100.0)
        }
        _ if job.state.eq_ignore_ascii_case("failed") => make.words("client.failed"),
        _ => clean(phase),
    }
}

/// Formats a camel-cased catalog category name with spaces (e.g. `AudioVideo` -> `Audio Video`).
fn category_label(category: &str) -> String {
    let mut out = String::with_capacity(category.len() + 4);
    let mut prev_lower = false;
    for ch in category.chars() {
        if prev_lower && ch.is_uppercase() {
            out.push(' ');
        }
        out.push(ch);
        prev_lower = ch.is_lowercase();
    }
    clean(&out)
}

/// The icon glyph for a catalog category tab.
fn category_icon(category: &str) -> &'static str {
    match category {
        "WebBrowser" => icon::MONITOR,
        "Network" => icon::WIFI,
        "Game" => icon::GAMEPAD,
        "AudioVideo" => icon::PLAY,
        "Office" => icon::FILE,
        "Development" => icon::TERMINAL,
        "Utility" => icon::WRENCH,
        "AI" | "Creative" => icon::SPARKLE,
        "System" => icon::CPU,
        _ => icon::GRID,
    }
}

/// The apps that can be put into the session.
fn apps(make: &Make<'_>) -> Dialog {
    let s = make.s;
    let held = &s.apps;
    if let Some(app) = held
        .selected_app
        .as_ref()
        .and_then(|name| held.entries.iter().find(|app| app.name == *name))
    {
        return one_app(make, app);
    }
    let mut categories: Vec<&str> = held
        .entries
        .iter()
        .map(|app| app.category.as_str())
        .filter(|c| !c.is_empty())
        .collect();
    categories.sort_unstable();
    categories.dedup();
    let every = make.words("client.all");
    let head = if s.active_shell == crate::contract::UiShellId::Classic {
        let search = Node::field(
            "apps:find",
            if s.finger_sized {
                make.words("client.search")
            } else {
                String::new()
            },
            s.text("apps:find"),
            Act::None,
        )
        .saying_while_empty(make.t.t("client.search"));
        let installed = Node::chip(
            "apps:installed_only",
            make.words("client.installed"),
            held.installed_only,
            Act::named("apps:installed_only"),
        )
        .with_icon(icon::CHECK_CIRCLE);
        let top = if s.finger_sized {
            Node::group(
                "apps:tools",
                vec![search.sharing(150.0), installed.sharing(130.0)],
            )
        } else {
            Node::bar(
                "apps:tools",
                vec![search.wide(Width::Full), installed.wide(Width::Words)],
            )
        };
        let mut head = vec![top];
        let searching = !s.text("apps:find").trim().is_empty();
        if !searching && !held.installed_only && !categories.is_empty() {
            let mut tabs: Vec<Node> = categories
                .iter()
                .map(|c| {
                    Node::chip(
                        format!("apps:cat:{c}"),
                        category_label(c),
                        held.category_filter == *c,
                        Act::Named(format!("apps:cat:{c}")),
                    )
                    .with_icon(category_icon(c))
                    .sharing(84.0)
                })
                .collect();
            tabs.push(
                Node::chip(
                    "apps:cat:__all",
                    every,
                    held.category_filter.is_empty(),
                    Act::named("apps:cat:__all"),
                )
                .with_icon(icon::GRID)
                .sharing(84.0),
            );
            head.push(Node::group("apps:categories", tabs));
        }
        head
    } else {
        let mut picks = vec![make.pick(
            "apps:cat:__all".to_owned(),
            every.clone(),
            held.category_filter.is_empty(),
        )];
        picks.extend(categories.iter().map(|c| {
            make.pick(
                format!("apps:cat:{c}"),
                clean(c),
                held.category_filter == *c,
            )
        }));
        let now = if held.category_filter.is_empty() {
            every
        } else {
            clean(&held.category_filter)
        };
        vec![Node::group(
            "apps:tools",
            vec![
                Node::field(
                    "apps:find",
                    make.words("client.search"),
                    s.text("apps:find"),
                    Act::None,
                )
                .saying_while_empty(make.t.t("client.search"))
                .sharing(150.0),
                make.list("list:apps", make.words("client.category"), now, picks)
                    .sharing(150.0),
                Node::chip(
                    "apps:installed_only",
                    make.words("client.installed"),
                    held.installed_only,
                    Act::named("apps:installed_only"),
                )
                .with_icon(icon::CHECK_CIRCLE)
                .sharing(150.0),
            ],
        )]
    };

    let mut body = Vec::new();
    if !held.command_enabled {
        body.push(Node::text(
            "apps:off",
            make.t.t("client.appsOff"),
            Prose::Alarm,
        ));
    }
    if let Some(error) = &held.error {
        body.push(Node::text("apps:error", clean(error), Prose::Alarm));
    }
    if !held.catalog_host.is_empty() {
        let host = clean(&held.catalog_host);
        let says = make.t.t_fmt("client.catalogFrom", &[("host", &host)]);
        body.push(Node::text("apps:from", says, Prose::Body));
    }
    body.extend(held.jobs.iter().map(|job| {
        let what = What::Item {
            sub: job_words(make, job),
            badges: Vec::new(),
            picture: Picture::Mark(icon::DOTS),
            tile: false,
        };
        let mut node = Node::new(format!("job:{}", job.id), clean(&job.app), what)
            .acting(Act::Named(format!("apps:select:{}", job.app)));
        let (id, name) = if job.is_active() {
            ("job_cancel", "files.cancel")
        } else {
            ("job_clear", "common.close")
        };
        let id = format!("apps:{id}:{}", job.id);
        node.children
            .push(Node::button(id.clone(), make.words(name), Act::Named(id)));
        node
    }));
    let offered = offered(s);
    if offered.is_empty() {
        body.push(Node::text(
            "apps:none",
            make.t.t(if held.loading {
                "files.loading"
            } else {
                "client.nothingFound"
            }),
            Prose::Body,
        ));
    }
    body.extend(offered.into_iter().map(|app| {
        let badges = if app.installed {
            vec![(make.words("client.installed"), true)]
        } else {
            Vec::new()
        };
        let what = What::Item {
            sub: clean(&app.description),
            badges,
            picture: app_picture(s, app),
            tile: true,
        };
        Node::new(format!("app:{}", app.name), app_name(app), what)
            .acting(Act::Named(format!("apps:select:{}", app.name)))
            .sharing(180.0)
    }));
    Dialog {
        title: make.words("sections.apps.title"),
        size: [920.0, 720.0],
        fill_height: false,
        head,
        body,
        foot: Vec::new(),
    }
}

/// One app: what it is, what can be done with it, and what its job says.
fn one_app(make: &Make<'_>, app: &AppEntry) -> Dialog {
    let held = &make.s.apps;
    let job = held.jobs.iter().find(|job| job.app == app.name);
    let busy = job.is_some_and(AppJobInfo::is_active) || !held.command_enabled;
    let button = |op: &str, name: &str, mark| {
        let id = format!("apps:{op}:{}", app.name);
        Node::button(id.clone(), make.words(name), Act::Named(id))
            .with_icon(mark)
            .disabled_if(busy)
            .sharing(110.0)
    };
    let foot = if app.installed {
        vec![
            button("remove", "client.remove", icon::TRASH).with_tone(Tone::Danger),
            button("update", "client.update", icon::REPEAT),
            button("launch", "client.launch", icon::PLAY).with_tone(Tone::Primary),
        ]
    } else {
        vec![button("install", "client.install", icon::DOWNLOAD).with_tone(Tone::Primary)]
    };
    let what = What::Item {
        sub: clean(&app.category),
        badges: if app.installed {
            vec![(make.words("client.installed"), true)]
        } else {
            Vec::new()
        },
        picture: app_picture(make.s, app),
        tile: false,
    };
    let mut body = vec![Node::new("app:about", app_name(app), what)];
    if !app.description.is_empty() {
        body.push(Node::text(
            "app:description",
            clean(&app.description),
            Prose::Body,
        ));
    }
    if let Some(job) = job {
        let mut said: Vec<Node> = Vec::new();
        if let Some(share) = job.progress.filter(|_| job.is_active()) {
            said.push(Node::new(
                "job:progress",
                job_words(make, job),
                What::Meter {
                    at: share.clamp(0.0, 1.0),
                    value: format!("{:.0}%", share.clamp(0.0, 1.0) * 100.0),
                },
            ));
        }
        let from = job.lines.len().saturating_sub(200);
        said.extend(
            job.lines[from..].iter().enumerate().map(|(at, line)| {
                Node::text(format!("job:line:{at}"), clean(line), Prose::Console)
            }),
        );
        if !job.current.is_empty() {
            said.push(Node::text(
                "job:current",
                clean(&job.current),
                Prose::Console,
            ));
        }
        let (op, name, mark) = if job.is_active() {
            ("job_cancel", "files.cancel", icon::STOP)
        } else {
            ("job_clear", "common.close", icon::CLOSE)
        };
        let act = Act::Named(format!("apps:{op}:{}", job.id));
        said.push(Node::button(format!("job:{op}"), make.words(name), act).with_icon(mark));
        body.push(Node {
            width: Width::Full,
            ..Node::card("card:job", job_words(make, job), said)
        });
    }
    Dialog {
        title: make.words("sections.apps.title"),
        size: if make.s.active_shell == crate::contract::UiShellId::Classic {
            [580.0, 580.0]
        } else {
            [640.0, 640.0]
        },
        fill_height: false,
        head: vec![Node::group(
            "apps:head",
            vec![
                Node::button(
                    "apps:back",
                    make.words("files.goBack"),
                    Act::named("apps:back"),
                )
                .with_icon(back(make))
                .sharing(120.0),
            ],
        )],
        body,
        foot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_files_time_is_read_to_the_minute() {
        for (told, shown) in [
            ("2026-12-27T15:09:38.441789", "2026-12-27 15:09"),
            ("2026-01-01T00:00:00", "2026-01-01 00:00"),
            ("yesterday", "yesterday"),
            ("2026-12-27", "2026-12-27"),
            ("27. 12. 2026, 15:09:38", "27. 12. 2026, 15:09:38"),
            (
                "\u{660}\u{661}\u{662}\u{663}-12-27T15:09",
                "\u{660}\u{661}\u{662}\u{663}-12-27T15:09",
            ),
        ] {
            assert_eq!(to_the_minute(told), shown);
        }
    }
}
