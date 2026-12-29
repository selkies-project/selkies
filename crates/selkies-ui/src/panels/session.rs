/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What the session has besides its picture: input, media, clipboard, sharing, printing, the
//! machine, recording, how the interface looks, and the stream's figures.

use serde_json::json;

use super::{Make, known_as, stream};
use crate::contract::{SessionRole, UiCommand, UiShellId};
use crate::field::CLIPBOARD_BOX;
use crate::icons::ui as icon;
use crate::state::{GRAB_SHORTCUT_PRESETS, MediaPlayerInfo, StatsOverlayMode, Told};
use crate::theme::Translucency;
use crate::tree::{Act, Node, Prose, Tone, Trace, What, Width, clean};

/// The chord that opens and closes the interface.
pub const OPENS: &str = "Ctrl + Shift + M";

/// The chords the client keeps to itself, with the key of what each does.
const CHORDS: [(&str, &str); 6] = [
    ("sections.shortcuts.fullscreen", "Ctrl + Shift + F"),
    ("sections.shortcuts.gamingMode", "Ctrl + Shift + X"),
    ("sections.shortcuts.openMenu", OPENS),
    (
        "sections.shortcuts.focusDashboard",
        "Ctrl + Alt + Shift + M",
    ),
    ("sections.shortcuts.toggleGamepad", "Ctrl + Shift + G"),
    ("sections.shortcuts.pointerLock", "Ctrl + Shift"),
];

/// How high and how wide the picture sent to the clipboard is shown at most.
const PICTURE_HIGH: f32 = 96.0;
const PICTURE_WIDE: f32 = 200.0;

/// How much of a long text the clipboard's box draws, in characters.
const BOX_SHOWS: usize = 600;

/// The chords of a page alone: the program draws no gamepad, and its interface has the keyboard while
/// it is open.
const PAGES: [&str; 2] = [
    "sections.shortcuts.toggleGamepad",
    "sections.shortcuts.focusDashboard",
];

/// Gamepads, touch, keyboard, pointer, and the chords.
pub(super) fn input(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let r = s.renderable();
    let mut out = Vec::new();

    out.extend(make.card("gamepads", "sections.gamepads.title", gamepads_rows(make)));

    out.extend(make.tools("midi", "topMenu.midi"));
    out.extend(make.tools("keys", "keyPalette.title"));
    let mut touch = Vec::new();
    if r.trackpad {
        touch.extend(make.switch("trackpad_mode", "trackpadModeTitle", ""));
        if s.on("trackpad_mode") {
            touch.extend(make.slider("trackpad_speed", "trackpadSpeedLabel"));
        } else {
            touch.extend(make.switch("touch_scroll", "touchScrollTitle", ""));
        }
    }
    if r.keyboard_button {
        touch.push(
            Node::button(
                "keyboard:show",
                make.words("topMenu.virtualKeyboard"),
                Act::Set("show_virtual_keyboard", json!(true)),
            )
            .with_icon(icon::KEYBOARD),
        );
    }
    if s.device.touch {
        out.extend(make.card("touch", "client.touch", touch));
    }

    let mut keys: Vec<Node> = [
        make.switch(
            "raw_pointer_motion",
            "sections.screen.rawPointerMotionLabel",
            "sections.screen.rawPointerMotionEnableTitle",
        ),
        make.switch(
            "keyboard_keys_only",
            "sections.screen.keyboardKeysOnlyLabel",
            "sections.screen.keyboardKeysOnlyEnableTitle",
        ),
        make.switch(
            "ime_preedit",
            "sections.screen.preeditOnPageLabel",
            "sections.screen.preeditOnPageEnableTitle",
        ),
        make.switch(
            "mac_cmd_as_ctrl",
            "sections.screen.macCmdAsCtrlLabel",
            "sections.screen.macCmdAsCtrlEnableTitle",
        ),
        make.switch(
            "mac_ctrl_click_as_right_click",
            "sections.screen.macCtrlClickAsRightClickLabel",
            "sections.screen.macCtrlClickAsRightClickEnableTitle",
        ),
        make.switch(
            "mac_option_as_alt",
            "sections.screen.macOptionAsAltLabel",
            "sections.screen.macOptionAsAltEnableTitle",
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if s.show_grab_shortcut_selector() {
        let mut picks: Vec<Node> = GRAB_SHORTCUT_PRESETS
            .iter()
            .map(|&chord| {
                make.pick(
                    format!("set:grab_shortcut:{chord}"),
                    chord,
                    s.is_grab_shortcut_preset_active(chord),
                )
            })
            .collect();
        if s.is_custom_grab_shortcut() {
            picks.insert(
                0,
                make.pick(
                    format!("set:grab_shortcut:{}", s.grab_shortcut),
                    clean(&s.grab_shortcut),
                    true,
                ),
            );
        }
        keys.push(make.list(
            "list:grab_shortcut",
            make.words("client.grabShortcut"),
            clean(&s.grab_shortcut),
            picks,
        ));
    }
    out.extend(make.card("keys", "client.keyboardAndPointer", keys));

    out.extend(make.card(
        "shortcuts",
        "sections.shortcuts.title",
        shortcuts_rows(make),
    ));
    out
}

/// A figure on the line of its name.
fn line(make: &Make<'_>, name: &str, value: String, good: Option<bool>) -> Node {
    Node::new(
        format!("line:{name}"),
        make.words(name),
        What::Line { value, good },
    )
}

/// Everything else of the session.
pub(super) fn session(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let r = s.renderable();
    let viewer = s.snapshot.role == SessionRole::Viewer;
    let primary = !viewer && !s.is_secondary_display;
    let mut out = Vec::new();
    if viewer {
        // What the page of a viewer may switch between; the others have it with the display's settings.
        out.extend(make.tools("displays", "sections.screen.displaySwitcherTitle"));
    }
    if primary && r.media {
        out.extend(make.card("media", "sections.media.title", media(make)));
    }
    if primary && r.clipboard {
        out.extend(make.card("clipboard", "sections.clipboard.title", clipboard(make)));
    }
    if primary {
        out.extend(make.card("printing", "sections.printing.title", printing(make)));
    }
    if primary && r.sharing {
        out.extend(make.card("sharing", "sections.sharing.title", sharing(make)));
    }
    if primary && r.machine {
        out.extend(make.card("machine", "sections.machine.title", machine(make)));
    }
    if primary && r.recording {
        out.extend(make.card("recording", "recording.title", recording(make)));
    }
    out.extend(make.tools("printing", "sections.printing.title"));
    out.extend(make.tools("pelorus", "pelorus.title"));
    out.extend(make.card("appearance", "client.appearance", appearance(make)));
    out.extend(make.card("leave", "client.session", super::leaving(s)));
    out.extend(make.tools("about", ""));
    out
}

/// A time in minutes and seconds.
pub fn clock(seconds: f32) -> String {
    let seconds = seconds.max(0.0) as u32;
    if seconds >= 3_600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

/// The session's media player.
pub(super) fn media(make: &Make<'_>) -> Vec<Node> {
    let mut out = match &make.s.media_player {
        Some(player) => playing(make, player),
        None => vec![Node::text(
            "media:nothing",
            make.t.t("sections.media.nothing"),
            Prose::Body,
        )],
    };
    let picked = make
        .s
        .media_player
        .as_ref()
        .filter(|p| p.picked)
        .map_or("", |p| p.id.as_str());
    let pick = |id: &str, name: String| {
        make.pick(format!("media:pick:{id}"), name, id == picked)
            .acting(Act::Run(UiCommand::MediaControl {
                action: "pick".to_owned(),
                value: Some(json!(id)),
            }))
    };
    let automatic = make.words("sections.media.automatic");
    let mut picks = vec![pick("", automatic.clone())];
    picks.extend(
        make.s
            .media_players
            .iter()
            .map(|p| pick(&p.id, clean(&p.label))),
    );
    let value = make
        .s
        .media_players
        .iter()
        .find(|p| p.id == picked)
        .map_or(automatic, |p| clean(&p.label));
    out.push(make.list(
        "list:media",
        make.words("sections.media.playerLabel"),
        value,
        picks,
    ));
    out.extend(make.switch(
        "media_keys",
        "sections.media.keysLabel",
        "sections.media.keysTitle",
    ));
    out.extend(make.switch(
        "media_artwork",
        "sections.media.artworkLabel",
        "sections.media.artworkTitle",
    ));
    out
}

/// What plays, and its controls.
fn playing(make: &Make<'_>, player: &MediaPlayerInfo) -> Vec<Node> {
    let run = |action: &str, value| {
        Act::Run(UiCommand::MediaControl {
            action: action.to_owned(),
            value,
        })
    };
    let title = if player.title.is_empty() {
        make.words("sections.media.untitled")
    } else {
        clean(&player.title)
    };
    let by: Vec<String> = [&player.artist, &player.album]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| clean(s))
        .collect();
    let by = by.join(" \u{b7} ");
    let cover = make.s.cover;
    let mut out: Vec<Node> = cover
        .map(|(texture, size)| Node::new("media:cover", "", What::Cover(texture, size)))
        .into_iter()
        .collect();
    out.push(Node::text("media:title", title, Prose::Heading));
    out.extend((!by.is_empty()).then(|| Node::text("media:by", by, Prose::Body)));
    if player.length_secs > 0.0 {
        let at = player.position_secs / player.length_secs;
        let words = format!(
            "{} / {}",
            clock(player.position_secs),
            clock(player.length_secs)
        );
        out.push(
            stream::track(
                "slider:media_seek",
                make.words("sections.media.positionLabel"),
                at,
                5.0 / player.length_secs,
                words,
            )
            .disabled_if(!player.can_seek),
        );
    }
    let playing = player.state.eq_ignore_ascii_case("playing");
    let button = |name: &str, mark, act, off: bool| {
        Node::button(
            format!("media:{name}"),
            make.words(&format!("sections.media.{name}")),
            act,
        )
        .with_icon(mark)
        .disabled_if(off)
        .sharing(64.0)
    };
    let mut row = vec![button(
        "previous",
        icon::SKIP_BACK,
        run("previous", None),
        !player.can_previous,
    )];
    row.push(if playing {
        button("pause", icon::PAUSE, run("pause", None), false).with_tone(Tone::Primary)
    } else {
        button("play", icon::PLAY, run("play", None), false).with_tone(Tone::Primary)
    });
    row.push(button(
        "stop",
        icon::STOP,
        run("stop", None),
        player.state.eq_ignore_ascii_case("stopped"),
    ));
    row.push(button(
        "next",
        icon::SKIP_FWD,
        run("next", None),
        !player.can_next,
    ));
    if let Some(on) = player.shuffle {
        row.push(
            Node::chip(
                "media:shuffle",
                make.words("sections.media.shuffle"),
                on,
                run("shuffle", Some(json!(!on))),
            )
            .with_icon(icon::SHUFFLE)
            .sharing(64.0),
        );
    }
    if let Some(repeat) = player.repeat.as_deref() {
        let (name, next) = match repeat {
            "playlist" => ("sections.media.repeatPlaylist", "track"),
            "track" => ("sections.media.repeatTrack", "none"),
            _ => ("sections.media.repeatNone", "playlist"),
        };
        row.push(
            Node::chip(
                "media:repeat",
                make.words(name),
                repeat != "none",
                run("repeat", Some(json!(next))),
            )
            .with_icon(icon::REPEAT)
            .sharing(64.0),
        );
    }
    out.push(Node::group("media:controls", row));
    if let Some(volume) = player.volume {
        let words = format!("{:.0}%", volume * 100.0);
        out.push(stream::track(
            "slider:media_volume",
            make.words("sections.media.volumeLabel"),
            volume,
            0.05,
            words,
        ));
    }
    out
}

/// The gamepad rows without a surrounding card, shared by the standard and classic views.
pub(super) fn gamepads_rows(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let r = s.renderable();
    let mut pads = Vec::new();
    if r.gamepads && !s.is_secondary_display && !r.host_gamepads {
        pads.push(Node::text(
            "gamepad:unavailable",
            make.t.t("sections.gamepads.unavailable"),
            Prose::Body,
        ));
    } else if r.gamepads && !s.is_secondary_display {
        if s.device.browser {
            pads.push(
                Node::new(
                    "gamepad:touch_toggle",
                    make.words("topMenu.touchGamepad"),
                    What::Switch {
                        on: s.touch_gamepad_open,
                    },
                )
                .acting(Act::named("gamepad:touch_toggle"))
                .sharing(200.0),
            );
        }
        pads.push(
            Node::new(
                "gamepad:rumble_toggle",
                make.words("topMenu.rumble"),
                What::Switch {
                    on: s.gamepad_rumble,
                },
            )
            .acting(Act::named("gamepad:rumble_toggle"))
            .with_hint(make.t.t("sections.gamepads.rumbleTitle"))
            .sharing(200.0),
        );
        // The one that is drawn on a phone's screen is seen there.
        let drawn = s.device.mobile && s.touch_gamepad_open;
        for pad in s.live_gamepads.iter().filter(|_| !drawn) {
            let number = (pad.index + 1).to_string();
            let name = if pad.name.is_empty() {
                make.t
                    .t_fmt("sections.gamepads.gamepadTitle", &[("index", &number)])
            } else {
                clean(&pad.name)
            };
            pads.push(Node::new(
                format!("pad:{}", pad.index),
                name,
                What::Pad(Box::new(pad.clone())),
            ));
        }
        if drawn || s.live_gamepads.is_empty() {
            let why = match (drawn, s.device.mobile) {
                (true, _) => "sections.gamepads.physicalHiddenForTouch",
                (_, true) => "sections.gamepads.noActivityMobileOrEnableTouch",
                _ => "sections.gamepads.noActivity",
            };
            pads.push(Node::text("pads:none", make.t.t(why), Prose::Body));
        }
    }
    pads
}

/// The keyboard shortcut switch and chord rows without a surrounding card.
pub(super) fn shortcuts_rows(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let r = s.renderable();
    if !r.shortcuts {
        return Vec::new();
    }
    let mut rows: Vec<Node> = make
        .switch(
            "keyboard_shortcuts",
            "sections.shortcuts.enabledLabel",
            "sections.shortcuts.enabledDetails",
        )
        .into_iter()
        .collect();
    rows.extend(
        CHORDS
            .iter()
            .filter(|(name, _)| match (s.device.browser, s.is_phone()) {
                (true, _) => true,
                (_, true) => *name == "sections.shortcuts.openMenu",
                _ => !PAGES.contains(name),
            })
            .map(|&(name, chord)| {
                let chord = match name {
                    "sections.shortcuts.pointerLock" => {
                        format!("{chord} + {}", make.t.t("sections.shortcuts.leftClick"))
                    }
                    // The one VoiceOver leaves alone.
                    "sections.shortcuts.focusDashboard" if s.device.apple => {
                        chord.replace("Alt", "Cmd")
                    }
                    _ => chord.to_owned(),
                };
                line(make, name, chord, None)
            }),
    );
    rows
}

/// The clipboard the session and the device share.
pub(super) fn clipboard(make: &Make<'_>) -> Vec<Node> {
    let held = &make.s.clipboard;
    let mut out: Vec<Node> = [
        make.switch(
            "clipboard_send",
            "sections.clipboard.upLabel",
            "sections.clipboard.upDetails",
        ),
        make.switch(
            "clipboard_receive",
            "sections.clipboard.downLabel",
            "sections.clipboard.downDetails",
        ),
        make.switch(
            "clipboard_seamless",
            "sections.clipboard.seamlessLabel",
            "sections.clipboard.seamlessDetails",
        ),
        make.switch(
            "enable_binary_clipboard",
            "sections.clipboard.binaryModeLabel",
            "sections.clipboard.binaryModeDetails",
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    if held.secret {
        out.push(Node::text(
            "clipboard:hidden",
            make.t.t("sections.clipboard.hiddenNotice"),
            Prose::Body,
        ));
        out.push(
            Node::button(
                "clipboard:copy_local",
                make.words("sections.clipboard.copyHidden"),
                Act::named("clipboard:copy_local"),
            )
            .with_icon(icon::CLIPBOARD),
        );
    } else if !held.text.is_empty() && !make.s.device.browser {
        out.push(Node::text("clipboard:text", clean(&held.text), Prose::Body));
    }
    // A program shares its device's own clipboard; a page may not be let at it.
    if make.s.device.browser {
        let written = make.s.text(CLIPBOARD_BOX);
        let seen: String = written.chars().take(BOX_SHOWS).collect();
        let mut field = Node::field(
            CLIPBOARD_BOX,
            make.words("sections.clipboard.title"),
            seen,
            Act::None,
        )
        .saying_while_empty(make.t.t("clipboard.inputPlaceholder"));
        if let What::Field { lines, .. } = &mut field.what {
            *lines = 3;
        }
        out.push(field);
        let send = Node::button(
            "clipboard:send",
            make.words("sections.clipboard.upLabel"),
            Act::named("clipboard:send"),
        );
        out.push(
            send.with_icon(icon::CLIPBOARD)
                .disabled_if(!make.s.copy_written)
                .sharing(150.0),
        );
    }
    let own = make.s.page_tools.iter();
    for tool in own.filter(|tool| tool.card == "clipboard") {
        let act = Act::Run(UiCommand::PageTool(tool.id.clone()));
        let button = Node::button(format!("tool:{}", tool.id), clean(&tool.name), act);
        out.push(button.sharing(150.0));
        // The picture that was sent stands under what takes it out of sight.
        if tool.id == "clipboard:clear"
            && let Some((texture, [w, h])) = make.s.sent_picture()
        {
            let wide = (PICTURE_HIGH * w as f32 / h.max(1) as f32).clamp(1.0, PICTURE_WIDE);
            let name = make.t.t("clipboard.previewAlt");
            let picture = Node::new("clipboard:sent", name, What::Cover(texture, [w, h]));
            let row = vec![picture.wide(Width::Own(wide))];
            out.push(Node::bar("clipboard:sent_row", row));
        }
    }
    out
}

/// Whether documents printed in the session come by themselves, and whether this server's do unasked.
pub(super) fn printing(make: &Make<'_>) -> Vec<Node> {
    let auto = make.switch("print_auto", "sections.printing.automaticLabel", "");
    let always = make.s.prints_always.map(|on| {
        let command = UiCommand::SetSetting {
            key: "print_always".to_owned(),
            value: json!(!on),
        };
        Node::new(
            "print:always",
            make.words("client.printsAlways"),
            What::Switch { on },
        )
        .acting(Act::Run(command))
        .sharing(230.0)
    });
    auto.into_iter().chain(always).collect()
}

/// The links that let others in, and what each who came may do.
pub(super) fn sharing(make: &Make<'_>) -> Vec<Node> {
    let r = make.s.renderable();
    let slots = [
        ("shared", r.enable_shared),
        ("player2", r.enable_player2),
        ("player3", r.enable_player3),
        ("player4", r.enable_player4),
    ];
    // The sidebar has the room to write each address out.
    let address = Some(&make.s.device.address)
        .filter(|address| make.s.active_shell == UiShellId::Classic && !address.is_empty());
    let mut out: Vec<Node> = slots
        .into_iter()
        .filter(|(_, open)| *open)
        .flat_map(|(slot, _)| {
            let name = match slot.strip_prefix("player") {
                Some(number) => make.t.t_fmt("sharing.controllerLabel", &[("n", number)]),
                None => make.words("sharing.viewerLabel"),
            };
            let hint = make.t.t_fmt("sharing.copyAria", &[("label", &name)]);
            let copy = Node::button(
                format!("share:copy:{slot}"),
                name,
                Act::named(format!("share:copy:{slot}")),
            )
            .with_icon(icon::COPY)
            .with_hint(hint)
            .sharing(120.0);
            let link = address.map(|address| {
                let link = format!("{}#{slot}", clean(address));
                Node::text(format!("share:link:{slot}"), link, Prose::Body)
            });
            std::iter::once(copy).chain(link)
        })
        .collect();
    for viewer in &make.s.viewer_grants {
        let id = &viewer.client_id;
        out.push(Node::text(
            format!("viewer:{id}"),
            clean(&viewer.label),
            Prose::Heading,
        ));
        for (kind, name, on) in [
            ("grant_input", "grants.input", viewer.has_input),
            ("grant_pad", "grants.gamepad", viewer.has_pad),
        ] {
            out.push(
                Node::new(
                    format!("{kind}:{id}"),
                    make.words(name),
                    What::Switch { on },
                )
                .acting(Act::named(format!("{kind}:{id}")))
                .sharing(160.0),
            );
        }
    }
    out
}

/// The virtual machine's keys and buttons. A button that takes the machine down asks first.
pub(super) fn machine(make: &Make<'_>) -> Vec<Node> {
    if let Some(name) = make.s.asked.strip_prefix("machine:") {
        let (label, question) = match name {
            "power" => ("sections.machine.power", "sections.machine.powerQuestion"),
            _ => ("sections.machine.reset", "sections.machine.resetQuestion"),
        };
        return vec![
            Node::text("machine:question", make.t.t(question), Prose::Body),
            Node::button(
                "ask:none",
                make.words("fileDialog.cancel"),
                Act::Ask(String::new()),
            )
            .sharing(100.0),
            Node::button(
                "machine:confirm",
                make.words(label),
                Act::Run(UiCommand::Machine(name.to_owned())),
            )
            .with_tone(Tone::Danger)
            .sharing(100.0),
        ];
    }
    let ask = |name: &str, label: &str, mark| {
        Node::button(
            format!("machine:{name}"),
            make.words(label),
            Act::Ask(format!("machine:{name}")),
        )
        .with_icon(mark)
        .sharing(120.0)
    };
    vec![
        Node::button(
            "machine:keys",
            "Ctrl+Alt+Del",
            Act::Run(UiCommand::Machine("keys".to_owned())),
        )
        .with_icon(icon::KEYBOARD)
        .with_hint(make.t.t("sections.machine.keysTitle")),
        ask("reset", "sections.machine.reset", icon::REPEAT),
        ask("power", "sections.machine.power", icon::POWER),
    ]
}

/// The switch of the recording.
pub(super) fn recording(make: &Make<'_>) -> Vec<Node> {
    let state = &make.s.recording;
    let name = if state.active {
        "recording.stop"
    } else {
        "recording.start"
    };
    let time = if state.active {
        clock(state.elapsed_secs as f32)
    } else {
        String::new()
    };
    vec![
        Node::chip(
            "recording:toggle",
            make.words(name),
            state.active,
            Act::named("recording:toggle"),
        )
        .with_icon(icon::RECORD)
        .with_sub(time),
    ]
}

/// How the interface looks and where its figures are.
pub(super) fn appearance(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let mut out = Vec::new();
    if s.shell_policy.can_switch() {
        let picks = s
            .shell_policy
            .normalized()
            .allowed
            .into_iter()
            .map(|shell| {
                make.pick(
                    format!("shell:{shell}"),
                    look_name(make, shell),
                    shell == s.active_shell,
                )
            })
            .collect();
        out.extend(make.choose("shell", make.words("layout.title"), picks));
    }
    let clear = crate::look::grade_of(s.translucency);
    let picks = Translucency::ALL
        .into_iter()
        .zip([
            "client.solid",
            "client.light",
            "client.medium",
            "client.strong",
        ])
        .map(|(level, name)| {
            make.pick(
                format!("set:translucency:{}", level.level()),
                make.words(name),
                level == clear,
            )
        })
        .collect();
    out.extend(make.choose(
        "translucency",
        make.words("topMenu.translucentPanels"),
        picks,
    ));
    out.extend(overlay(make));
    out.push(
        Node::new(
            "theme:toggle",
            make.words("client.darkTheme"),
            What::Switch { on: s.theme_dark },
        )
        .acting(Act::named("theme:toggle"))
        .sharing(200.0),
    );
    out.push(
        Node::new(
            "activator:auto_hide",
            make.words("client.hideHandle"),
            What::Switch {
                on: s.activator.auto_hide,
            },
        )
        .acting(Act::named("activator:auto_hide"))
        .sharing(200.0),
    );
    out
}

/// The figures over the stream: none, a strip, or a panel.
pub(super) fn overlay(make: &Make<'_>) -> Option<Node> {
    let r = make.s.renderable();
    if !r.stats {
        return None;
    }
    let mode = make.s.stats_overlay.mode;
    let picks = [
        (StatsOverlayMode::Off, "client.off"),
        (StatsOverlayMode::CompactStrip, "stats.compactView"),
        (StatsOverlayMode::FullPanel, "stats.detailedView"),
    ]
    .into_iter()
    .map(|(m, name)| {
        make.pick(
            format!("set:stats_overlay:{}", m.as_u8()),
            make.words(name),
            m == mode,
        )
    })
    .collect();
    make.choose(
        "stats_overlay",
        make.words("sections.stats.stripLabel"),
        picks,
    )
}

/// What a look is called.
pub(super) fn look_name(make: &Make<'_>, shell: UiShellId) -> String {
    make.words(match shell {
        UiShellId::Tactile => "shell.tactile",
        UiShellId::Aura => "shell.aura",
        UiShellId::Vector01 => "shell.vector01",
        UiShellId::Pulse => "shell.pulse",
        UiShellId::Classic => "shell.classic",
    })
}

/// The most points of a graph; a longer history is gathered into as many by its peaks.
const GRAPH_POINTS: usize = 120;

/// One of the stream's figures over time, with the server's beside the client's where it has one,
/// on an axis of at least `floor`.
fn graph(
    make: &Make<'_>,
    (id, name): (&str, &str),
    lines: [Vec<f32>; 2],
    (unit, floor): (&str, f32),
    word: fn(f32) -> String,
) -> Node {
    let peaks = |all: &[f32]| -> Vec<f32> {
        let of = |i: usize| i * all.len() / GRAPH_POINTS;
        if all.len() <= GRAPH_POINTS {
            return all.to_vec();
        }
        (0..GRAPH_POINTS)
            .map(|i| all[of(i)..of(i + 1)].iter().copied().fold(0.0, f32::max))
            .collect()
    };
    let lines = lines.map(|line| peaks(&line));
    let most = lines.iter().flatten().copied().fold(0.0, f32::max);
    let top = floor.max((most * 1.1).ceil());
    let count = lines[0].len();
    let on = make.s.read_graph.as_ref().filter(|(on, _)| on == id);
    let at = on
        .filter(|_| count > 0)
        .map(|(_, share)| ((share * count as f32) as usize).min(count - 1));
    let sides = ["sections.stats.client", "sections.stats.server"];
    let several = !lines[1].is_empty();
    let lines = lines
        .into_iter()
        .zip(sides)
        .filter(|(samples, side)| *side == sides[0] || !samples.is_empty())
        .map(|(samples, side)| {
            let read = at.map_or(samples.last(), |at| samples.get(at));
            let of = if several { make.t.t(side) } else { unit };
            let value = format!("{} {of}", word(read.copied().unwrap_or(0.0)));
            Trace { samples, value }
        })
        .collect();
    let top = (top, format!("{top:.0} {unit}"));
    Node::new(id, make.words(name), What::Graph { lines, top, at })
}

/// The stream's figures over time: its rate, what it carries, and its round trip.
pub(super) fn graphs(make: &Make<'_>) -> [Node; 3] {
    let history = &make.s.telemetry;
    let rate = make.s.number("framerate") as f32;
    let rate = if rate > 0.0 { rate } else { 60.0 };
    let whole = |x: f32| format!("{x:.0}");
    let carried = history.samples().iter();
    let carried = carried.map(|x| x.video_bitrate_kbps as f32 / 1_000.0);
    [
        graph(
            make,
            ("graph:fps", "sections.stats.fpsLabel"),
            [history.fps_series(), history.encoded_series()],
            ("fps", rate),
            whole,
        ),
        graph(
            make,
            ("graph:bandwidth", "sections.stats.bandwidthLabel"),
            [carried.collect(), Vec::new()],
            ("Mbps", 1.0),
            |x| format!("{x:.1}"),
        ),
        graph(
            make,
            ("graph:latency", "sections.stats.latencyLabel"),
            [history.latency_series(), Vec::new()],
            ("ms", 20.0),
            // A connection in the same house is under a millisecond.
            |x| format!("{x:.0$}", usize::from(x > 0.0 && x < 9.95)),
        ),
    ]
}

/// The stream's figures: over time, along the pipeline, and one by one.
pub(super) fn stats(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let history = &s.telemetry;
    let latest = history.latest().copied().unwrap_or_default();
    let graphs = graphs(make).map(|graph| graph.sharing(180.0)).to_vec();

    let stages = history.pipeline_waterfall();
    let total: f32 = stages.iter().map(|stage| stage.duration_ms).sum();
    let info = &s.stream_info;
    let names = [
        "sections.stats.captureLabel",
        "sections.stats.encoderLabel",
        "client.network",
        "sections.stats.decoderLabel",
        "settingsSections.display",
    ];
    let parts = stages
        .iter()
        .zip(names)
        .map(|(stage, name)| (make.words(name), stage.duration_ms))
        .collect();
    let mut pipeline = vec![Node::new(
        "pipeline:parts",
        format!("{total:.1} ms"),
        What::Parts(parts),
    )];
    for row in s
        .told
        .iter()
        .flat_map(|told| &told.rows)
        .filter(|row| !row.value.is_empty())
    {
        let name = match row.key.as_str() {
            "capture" => "sections.stats.captureLabel",
            "encoder" => "sections.stats.encoderLabel",
            "decoder" => "sections.stats.decoderLabel",
            _ => "sections.stats.connectionLabel",
        };
        pipeline.push(line(make, name, clean(&row.value), row.good).with_hint(clean(&row.detail)));
    }
    let mut add = |name: &str, value: String, good: Option<bool>| {
        if s.told.is_some() {
            return;
        }
        if !value.trim().is_empty() {
            pipeline.push(line(make, name, clean(&value), good));
        }
    };
    add(
        "sections.stats.captureLabel",
        [info.backend.as_str(), info.capture.as_str()]
            .join(" ")
            .trim()
            .to_owned(),
        Some(info.zero_copy),
    );
    let encoder = if info.encoder_name.is_empty() {
        known_as(&s.encoder())
    } else {
        info.encoder_name.clone()
    };
    add(
        "sections.stats.encoderLabel",
        encoder,
        Some(info.hardware_encode),
    );
    add(
        "sections.stats.decoderLabel",
        info.decoder_name.clone(),
        Some(info.hardware_decode),
    );
    add("client.graphics", info.gpu_name.clone(), None);

    let told = |tile: &Told| {
        // The page's figures have this one word among their numbers.
        let value = if tile.value == "idle" {
            make.words("client.idle")
        } else {
            clean(&tile.value)
        };
        let value = What::Figure {
            value,
            bad: tile.good == Some(false),
        };
        Node::new(format!("stat:{}", tile.key), clean(&tile.name), value)
            .with_hint(clean(&tile.detail))
            .sharing(104.0)
    };
    let mut tiles: Vec<Node> = s
        .told
        .iter()
        .flat_map(|page| &page.tiles)
        .map(told)
        .collect();
    let own = history
        .tiles_for_transport(s.snapshot.transport)
        .into_iter()
        .map(|tile| {
            Node::new(
                format!("stat:{}", tile.key),
                make.words(tile.label_key),
                What::Figure {
                    value: format!("{} {}", tile.value, tile.unit).trim().to_owned(),
                    bad: tile.warn,
                },
            )
            .sharing(104.0)
        })
        .filter(|_| s.told.is_none());
    tiles.extend(own);

    let meter = |held: &Told| {
        let name = match held.key.as_str() {
            "cpu" => "CPU",
            "gpu" => "GPU",
            "gpumem" => "VRAM",
            _ => "RAM",
        };
        let what = What::Meter {
            at: held.share.unwrap_or(0.0).clamp(0.0, 1.0),
            value: clean(&held.value),
        };
        Node::new(format!("meter:{}", held.key), name, what).sharing(90.0)
    };
    let mut host: Vec<Node> = s
        .told
        .iter()
        .flat_map(|page| &page.meters)
        .map(meter)
        .collect();
    let own = [
        ("cpu", "CPU", latest.cpu_pct),
        ("gpu", "GPU", latest.gpu_pct),
        ("memory", "RAM", latest.mem_pct),
    ]
    .into_iter()
    .filter(|(_, _, share)| *share > 0.0)
    .map(|(id, name, share)| {
        Node::new(
            format!("meter:{id}"),
            name,
            What::Meter {
                at: share / 100.0,
                value: format!("{share:.0}%"),
            },
        )
        .sharing(90.0)
    })
    .filter(|_| s.told.is_none());
    host.extend(own);

    let mut head: Vec<Node> = overlay(make).into_iter().collect();
    head.push(
        Node::button(
            "modal:diagnostics",
            make.words("sections.stats.diagnosticsLabel"),
            Act::named("modal:diagnostics"),
        )
        .with_icon(icon::TERMINAL),
    );
    [
        make.card("graphs", "stats.graphs", graphs),
        make.card("pipeline", "stats.pipeline", pipeline),
        make.card("host", "sections.stats.server", host),
        make.card("figures", "stats.figures", tiles),
        make.card("overlay", "client.moreFigures", head),
    ]
    .into_iter()
    .flatten()
    .collect()
}
