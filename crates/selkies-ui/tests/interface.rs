/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The interface as a user meets it, in every look, at the sizes of the devices it runs on.

use std::collections::BTreeSet;

use selkies_ui::batch::UiCmd;
use selkies_ui::contract::{
    ClientCapabilities, ConnectionStatus, InputOwnership, RoomAsk, SessionRole, StreamKind,
    UiCommand, UiShellId,
};
use selkies_ui::font::{Face, measure_text};
use selkies_ui::i18n::{Locale, Translator};
use selkies_ui::input::{
    DisplayMetrics, KeyCode, Modifiers, MouseButton, PadButton, UiInput, ViewportPreset,
};
use selkies_ui::inspect::LayoutLintKind;
use selkies_ui::layout::{Flow, Ground, Placed, lines};
use selkies_ui::look::Look;
use selkies_ui::paint::whole_parts;
use selkies_ui::panels::View;
use selkies_ui::room::{LINE, NAME, Room, RoomAppEntry, RoomCan, RoomLine, RoomPerson, RoomRole};
use selkies_ui::runtime::{HitResult, SelkiesUi};
use selkies_ui::settings::ServerSettingState;
use selkies_ui::state::{
    ActivatorEdge, AppEntry, AppJobInfo, CertificateAsk, ClipboardState, FileEntry, FilePrompt,
    HomeAsk, HubTab, LinkAsk, MediaPlayerInfo, ModalKind, Opening, PageFigures, PageNotice,
    PageTool, StatsOverlayMode, TelemetryHistory, TelemetrySample, ToastLevel, Told, TransportUse,
    Unfinished,
};
use selkies_ui::tree::{Prose, What, Width};
use serde_json::{Value, json};

const LOOKS: [UiShellId; 5] = UiShellId::ALL;
const LEFT: MouseButton = MouseButton::Left;

/// An open interface in a look on a window.
fn open(look: UiShellId, metrics: DisplayMetrics) -> SelkiesUi {
    let mut ui = SelkiesUi::demo_web();
    ui.state.active_shell = look;
    let _ = ui.handle_input(&UiInput::Resize(metrics));
    ui
}

/// The same with one of its views in front.
fn open_at(look: UiShellId, metrics: DisplayMetrics, view: usize) -> SelkiesUi {
    let mut ui = open(look, metrics);
    if View::ALL.get(view) == Some(&View::Room) {
        enter_room(&mut ui, RoomRole::Host);
    }
    ui.state.active_tab = view;
    ui.state.drawer_open = true;
    if look == UiShellId::Classic {
        ui.state.open_sections.clear();
        let sections: &[&str] = match View::ALL.get(view) {
            Some(View::Video) => &["video"],
            Some(View::Display) => &["screen"],
            Some(View::Audio) => &["audio"],
            Some(View::Input) => {
                ui.state.classic_palette_open = true;
                &["gamepads", "shortcuts"]
            }
            Some(View::Session) => &["media", "clipboard", "files", "printing", "sharing"],
            Some(View::Stats) => &["stats"],
            Some(View::Room) => &["room"],
            None => &[],
        };
        for &sec in sections {
            ui.state.open_sections.insert(sec.to_owned());
        }
    }
    ui.rebuild();
    ui
}

/// Puts a room around the session, in which its user is `role`, with strangers of all kinds.
fn enter_room(ui: &mut SelkiesUi, role: RoomRole) {
    let person = |token: &str, name: &str, role| RoomPerson {
        token: token.to_owned(),
        name: name.to_owned(),
        role,
        online: true,
        camera: role != RoomRole::Viewer,
        mic: true,
        ..RoomPerson::default()
    };
    let mut people = vec![
        person("host", "Controller", RoomRole::Host),
        person("ann", "Ann", RoomRole::Participant),
        person("bob", "W".repeat(25).as_str(), RoomRole::Participant),
        person("eve", "<b>Eve</b>\n\u{202e}", RoomRole::Viewer),
    ];
    people[1].has_input = true;
    people[1].speaks = true;
    people[1].pads = vec![1, 2, 3, 4];
    let can = RoomCan {
        chat: true,
        cameras: true,
        microphones: true,
        show: role != RoomRole::Viewer,
        speak: role != RoomRole::Viewer,
        apps: true,
        pads: true,
        input: true,
        follow_size: true,
    };
    let me = match role {
        RoomRole::Host => "host",
        RoomRole::Participant => "bob",
        RoomRole::Viewer => "eve",
    };
    let mut room = Room {
        me: me.to_owned(),
        role,
        can,
        people,
        speaker: Some("ann".to_owned()),
        invites: (true, true),
        connected: true,
        ..Room::default()
    };
    let app = |id: &str, running, active| RoomAppEntry {
        id: id.to_owned(),
        name: format!("Application {id}"),
        running,
        active,
        waits: false,
    };
    room.apps = vec![
        app("a", false, false),
        app("b", true, true),
        app("c", true, false),
    ];
    let line = |id: &str, from: &str, text: &str| RoomLine {
        id: id.to_owned(),
        from: from.to_owned(),
        text: text.to_owned(),
        ..RoomLine::default()
    };
    room.add(line("1", "Ann", "hello"));
    room.add(line("", "", "Ann has joined the room."));
    room.add(RoomLine {
        answers: Some(("Ann".to_owned(), "hello".to_owned())),
        ..line("2", "Eve", &"a long word and ".repeat(30))
    });
    room.answers = Some("1".to_owned());
    ui.state.room = Some(Box::new(room));
    for who in ["host", "ann"] {
        ui.state.set_room_face(who, 4, 3, vec![120; 4 * 3 * 4]);
    }
}

fn key(ui: &mut SelkiesUi, key: KeyCode) -> Vec<UiCommand> {
    ui.handle_input(&UiInput::KeyPress {
        key,
        mods: Modifiers::NONE,
    })
}

fn center(item: &Placed) -> (f32, f32) {
    (
        item.rect[0] + item.rect[2] * 0.5,
        item.rect[1] + item.rect[3] * 0.5,
    )
}

/// Presses the control with this id where it is on the screen.
fn press(ui: &mut SelkiesUi, id: &str) -> Vec<UiCommand> {
    let (x, y) = center(ui.scene().find(id).unwrap_or_else(|| panic!("no {id}")));
    let hit = ui.scene().control_at(x, y).map(|item| item.node.id.clone());
    assert_eq!(hit.as_deref(), Some(id), "a press in the middle reaches it");
    let mut out = ui.handle_input(&UiInput::PointerDown { x, y, button: LEFT });
    out.extend(ui.handle_input(&UiInput::PointerUp { x, y, button: LEFT }));
    out
}

/// The value a setting is given among `commands`.
fn set(commands: &[UiCommand], wanted: &str) -> Option<Value> {
    commands.iter().find_map(|command| match command {
        UiCommand::SetSetting { key, value } if key == wanted => Some(value.clone()),
        _ => None,
    })
}

#[test]
fn every_view_of_every_look_fits_every_device_and_reads_well() {
    let mut wrong = Vec::new();
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            for dark in [true, false] {
                for view in 0..=View::ALL.len() {
                    // One past the last is the overview some looks open on.
                    let mut ui = open_at(look, preset.metrics(), view % View::ALL.len());
                    ui.state.drawer_open = view < View::ALL.len();
                    ui.state.theme_dark = dark;
                    let place = format!("{look} {} dark={dark} view={view}", preset.as_str());
                    // What scrolls is cut at the edge of its region on purpose.
                    let cut = [LayoutLintKind::FocusOccluded, LayoutLintKind::TextClipped];
                    let found = ui.inspect().lints();
                    let found = found.into_iter().filter(|lint| !cut.contains(&lint.kind));
                    wrong.extend(
                        found.map(|lint| format!("{place}: {:?} {}", lint.kind, lint.detail)),
                    );
                    let [_, _, w, h] = ui.metrics.viewport_rect();
                    for part in &ui.scene().parts {
                        let [x, y, pw, ph] = part.rect;
                        let inside =
                            x >= -0.5 && y >= -0.5 && x + pw <= w + 0.5 && y + ph <= h + 0.5;
                        assert!(inside, "{place}: {} is off the window", part.id);
                    }
                }
            }
        }
    }
    let some: Vec<&String> = wrong.iter().take(20).collect();
    assert!(wrong.is_empty(), "{} findings: {some:#?}", wrong.len());
}

#[test]
fn no_control_lies_over_its_neighbor_and_no_id_is_used_twice() {
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            for view in 0..View::ALL.len() {
                let ui = open_at(look, preset.metrics(), view);
                let place = format!("{look} {} view={view}", preset.as_str());
                let mut ids = BTreeSet::new();
                for item in ui.scene().items() {
                    let id = item.node.id.as_str();
                    assert!(ids.insert(id), "{place}: {id} is there twice");
                }
                for part in &ui.scene().parts {
                    let controls: Vec<&Placed> = part
                        .items
                        .iter()
                        .filter(|item| item.node.is_control())
                        .collect();
                    for (at, a) in controls.iter().enumerate() {
                        for b in &controls[at + 1..] {
                            let along = |i: usize| {
                                a.rect[i] + a.rect[i + 2] <= b.rect[i] + 0.5
                                    || b.rect[i] + b.rect[i + 2] <= a.rect[i] + 0.5
                            };
                            let apart =
                                a.clip != b.clip || a.depth != b.depth || along(0) || along(1);
                            assert!(apart, "{place}: {} lies over {}", a.node.id, b.node.id);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn the_keyboard_alone_reaches_every_control_and_brings_it_into_sight() {
    for look in LOOKS {
        for view in 0..View::ALL.len() {
            let mut ui = open_at(look, ViewportPreset::Desktop720p.metrics(), view);
            let all = ui.reachable().len();
            let mut met = BTreeSet::new();
            for _ in 0..all {
                let _ = key(&mut ui, KeyCode::Tab);
                let id = ui.focused_id.clone().expect("something has the focus");
                let item = ui.scene().find(&id).expect("it is on the screen");
                if let Some([_, top, _, high]) = item.clip {
                    let (_, y) = center(item);
                    let seen = y >= top && y <= top + high;
                    assert!(seen, "{look} view {view}: {id} has the focus out of sight");
                }
                met.insert(id);
            }
            assert_eq!(met.len(), all, "{look} view {view}");
        }
    }
}

#[test]
fn a_dialog_and_a_list_take_the_focus_and_give_it_back() {
    let mut ui = open_at(
        UiShellId::Tactile,
        ViewportPreset::Desktop1080p.metrics(),
        1,
    );
    let _ = press(&mut ui, "modal:palette");
    assert_eq!(ui.focused_id.as_deref(), Some("find"));
    let _ = key(&mut ui, KeyCode::Escape);
    assert_eq!(ui.focused_id.as_deref(), Some("modal:palette"));

    let _ = press(&mut ui, "list:scaling_dpi");
    assert_eq!(ui.focused_id.as_deref(), Some("set:scaling_dpi:96"));
    let _ = key(&mut ui, KeyCode::ArrowDown);
    let out = key(&mut ui, KeyCode::Enter);
    assert_eq!(set(&out, "scaling_dpi"), Some(json!(120)));
    assert_eq!(ui.focused_id.as_deref(), Some("list:scaling_dpi"));
}

#[test]
fn a_control_that_is_found_by_its_name_is_the_control_itself() {
    let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    let _ = press(&mut ui, "modal:palette");
    for letter in "turbo".chars() {
        let _ = key(&mut ui, KeyCode::Char(letter));
    }
    let out = press(&mut ui, "set:video_streaming_mode");
    assert_eq!(set(&out, "video_streaming_mode"), Some(json!(true)));
}

#[test]
fn the_rate_control_in_use_decides_which_slider_shows() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    assert!(ui.scene().find("set:video_bitrate").is_some());
    assert!(ui.scene().find("set:video_crf").is_none());
    let out = press(&mut ui, "set:rate_control_mode:crf");
    assert_eq!(set(&out, "rate_control_mode"), Some(json!("crf")));
    assert!(ui.scene().find("set:video_bitrate").is_none());
    assert!(ui.scene().find("set:video_crf").is_some());
}

#[test]
fn what_the_server_locks_is_not_offered_and_cannot_be_set() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    let held = ServerSettingState {
        value: json!(30),
        locked: true,
        ..Default::default()
    };
    ui.state.settings.set_server_setting("framerate", held);
    ui.rebuild();
    assert!(ui.scene().find("set:framerate").is_none());
    assert!(ui.state.set("framerate", json!(60)).is_empty());
    assert!((ui.state.number("framerate") - 30.0).abs() < 0.1);
}

#[test]
fn a_slider_follows_the_pointer_and_the_arrow_keys_by_its_stops() {
    let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    let (x, y) = center(ui.scene().find("set:audio_volume").expect("the volume"));
    let out = ui.handle_input(&UiInput::PointerDown { x, y, button: LEFT });
    let half = set(&out, "audio_volume").and_then(|v| v.as_u64());
    assert!(half.is_some_and(|v| (45..=55).contains(&v)), "{half:?}");
    let out = ui.handle_input(&UiInput::PointerMove { x: 0.0, y });
    assert_eq!(set(&out, "audio_volume"), Some(json!(0)));
    let _ = ui.handle_input(&UiInput::PointerUp {
        x: 0.0,
        y,
        button: LEFT,
    });
    let out = key(&mut ui, KeyCode::ArrowRight);
    assert_eq!(set(&out, "audio_volume"), Some(json!(1)));
    let out = key(&mut ui, KeyCode::PageUp);
    assert_eq!(set(&out, "audio_volume"), Some(json!(11)));
    let out = key(&mut ui, KeyCode::PageDown);
    assert_eq!(set(&out, "audio_volume"), Some(json!(1)));
}

#[test]
fn a_phone_can_give_the_session_files() {
    let metrics = ViewportPreset::MobilePortrait.metrics();
    for look in LOOKS {
        let mut ui = open(look, metrics);
        ui.state.snapshot.capabilities = ClientCapabilities::mobile_native();
        assert!(ui.state.is_phone());
        ui.state.modal = ModalKind::Files;
        ui.rebuild();
        assert!(ui.scene().find("files:upload").is_some(), "{look}");
        assert!(ui.inspect().lints().is_empty(), "{look}");
    }
}

/// An interface in which an application asks for a file, with the session's own listed.
fn asked_for_a_file(look: UiShellId, metrics: DisplayMetrics, asked: &FilePrompt) -> SelkiesUi {
    let mut ui = open(look, metrics);
    ui.state.file_prompts = vec![asked.clone()];
    ui.rebuild();
    let listing = press(&mut ui, "prompt:session");
    let path = String::new();
    assert_eq!(listing, [UiCommand::BrowseFiles { path }]);
    let entry = |name: &str, is_dir: bool| FileEntry {
        name: name.to_owned(),
        path: name.to_owned(),
        is_dir,
        size: Some(2_000),
        mtime: "2026-12-27T15:09:38".to_owned(),
    };
    ui.state.files.loading = false;
    ui.state.files.entries = vec![
        entry("a.txt", false),
        entry("b.txt", false),
        entry("c", true),
    ];
    ui.rebuild();
    ui
}

#[test]
fn an_application_can_be_given_the_sessions_own_files() {
    let id = "0123456789abcdef0123456789abcdef".to_owned();
    let answer = |at: &[&str], name: Option<&str>| {
        let at = at.iter().map(|at| (*at).to_owned()).collect();
        let (id, name) = (id.clone(), name.map(str::to_owned));
        vec![UiCommand::AnswerFromSession { id, at, name }]
    };
    let mut asked = FilePrompt {
        id: id.clone(),
        name: "new.txt".to_owned(),
        ..FilePrompt::default()
    };
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let mut ui = asked_for_a_file(look, preset.metrics(), &asked);
            // What is behind the dialog is dimmed on purpose.
            let own = ["'prompt:", "'file", "'modal"];
            let mut lints = ui.inspect().lints();
            lints.retain(|lint| own.iter().any(|own| lint.detail.contains(own)));
            assert!(lints.is_empty(), "{look} {}: {lints:?}", preset.as_str());
        }
    }
    let begin = |asked: &FilePrompt| {
        let metrics = ViewportPreset::Desktop1080p.metrics();
        asked_for_a_file(UiShellId::Aura, metrics, asked)
    };

    // One file, the last picked.
    let mut ui = begin(&asked);
    assert!(
        press(&mut ui, "prompt:take").is_empty(),
        "nothing is picked"
    );
    press(&mut ui, "file:a.txt");
    press(&mut ui, "file:b.txt");
    assert_eq!(press(&mut ui, "prompt:take"), answer(&["b.txt"], None));

    // Several, and one of them taken back.
    asked.multiple = true;
    let mut ui = begin(&asked);
    for id in ["file:a.txt", "file:b.txt"] {
        press(&mut ui, id);
    }
    assert_eq!(
        press(&mut ui, "prompt:take"),
        answer(&["a.txt", "b.txt"], None)
    );
    press(&mut ui, "file:a.txt");
    assert_eq!(press(&mut ui, "prompt:take"), answer(&["b.txt"], None));

    // A folder, in which nothing is picked and which is itself the answer.
    asked.directory = true;
    let mut ui = begin(&asked);
    assert_eq!(press(&mut ui, "prompt:take"), answer(&["."], None));
    let path = "c".to_owned();
    assert_eq!(press(&mut ui, "file:c"), [UiCommand::BrowseFiles { path }]);
    ui.state.files.loading = false;
    ui.rebuild();
    assert_eq!(press(&mut ui, "prompt:take"), answer(&["c"], None));

    // A place to save, where a file that is there is warned of.
    (asked.save, asked.directory) = (true, false);
    let mut ui = begin(&asked);
    assert!(ui.scene().find("prompt:replaces").is_none());
    let new = answer(&[""], Some("new.txt"));
    assert_eq!(press(&mut ui, "prompt:take"), new);
    press(&mut ui, "file:a.txt");
    assert!(ui.scene().find("prompt:replaces").is_some());
    let over = answer(&[""], Some("a.txt"));
    assert_eq!(press(&mut ui, "prompt:take"), over);

    // And back to this device's.
    press(&mut ui, "prompt:device");
    assert!(ui.scene().find("prompt:choose").is_some());
}

#[test]
fn words_are_whole_on_a_phone_in_every_language() {
    let metrics = ViewportPreset::MobilePortrait.metrics();
    let body = 14.0;
    for locale in Locale::ALL {
        for view in 0..View::ALL.len() {
            let mut ui = open_at(UiShellId::Pulse, metrics, view);
            ui.state.locale = locale;
            ui.rebuild();
            for item in ui.scene().items() {
                let (node, wide) = (&item.node, item.rect[2]);
                let measured = |face, size, words: &str| measure_text(face, size, words).0;
                let least = match &node.what {
                    What::Tab { .. } => measured(Face::Bold, 11.0, &node.name),
                    What::Meter { value, .. } => {
                        measured(Face::Regular, 11.0, &node.name)
                            + measured(Face::MonoBold, 11.0, value)
                    }
                    What::Line { value, .. } => measured(Face::Mono, body, value),
                    _ => continue,
                };
                assert!(least <= wide, "{locale:?} {}: {least} in {wide}", node.id);
            }
        }
    }
}

#[test]
fn a_field_is_written_from_the_side_its_language_is_read_from() {
    let inked = |locale, text: &str| {
        let mut ui = hub_of(UiShellId::Pulse, ViewportPreset::Desktop720p.metrics());
        ui.state.locale = locale;
        ui.rebuild();
        click(&mut ui, "hub:tab:3");
        let _ = ui.handle_input(&UiInput::TextInput(text.to_owned()));
        ui.rebuild();
        let [x, y, w, h] = ui.scene().find("host:url").expect("the address").rect;
        let accent = Look::new(&ui.state, &ViewportPreset::Desktop720p.metrics())
            .palette
            .accent;
        let picture = ui.draw_cpu();
        // The caret is the only thing in the field in the color of the accent.
        let row = ((y + h - 18.0) as u32 * picture.width) as usize;
        let at = (x as usize + 4..(x + w) as usize - 4).find(|at| {
            let pixel = &picture.pixels[(row + at) * 4..][..3];
            let near = |a: u8, b: u8| a.abs_diff(b) < 40;
            near(pixel[0], accent.r) && near(pixel[1], accent.g) && near(pixel[2], accent.b)
        });
        (at.expect("a caret") as f32 - x) / w
    };
    assert!(inked(Locale::En, "") < 0.1);
    assert!(inked(Locale::Ar, "") > 0.9);
    // An address is read from the left, so its end is where one goes on.
    assert!(inked(Locale::Ar, "desk.example") > 0.9);
}

#[test]
fn a_phones_keyboard_leaves_the_field_in_sight() {
    let whole = ViewportPreset::MobilePortrait.metrics();
    let half = DisplayMetrics {
        height: whole.height / 2,
        ..whole
    };
    for look in LOOKS {
        let input = View::ALL.iter().position(|view| *view == View::Input);
        let mut ui = open_at(look, whole, input.expect("the view of the input"));
        ui.state.page_tools = vec![PageTool {
            card: "keys".to_owned(),
            id: "chord:Alt+Tab".to_owned(),
            name: "Alt+Tab".to_owned(),
            ..PageTool::default()
        }];
        ui.rebuild();
        ui.write_in("chord:new");
        let _ = ui.handle_input(&UiInput::Resize(half));
        ui.rebuild();
        let field = ui.scene().find("chord:new").expect("the field");
        let view = ui.scene().area_of("chord:new").expect("it scrolls").view;
        assert!(
            field.rect[1] >= view[1],
            "{look}: {:?} in {view:?}",
            field.rect
        );
        assert!(
            field.rect[1] + field.rect[3] <= view[1] + view[3],
            "{look}: {:?} in {view:?}",
            field.rect
        );
    }
}

#[test]
fn the_line_of_the_stream_ends_with_a_whole_part() {
    let line = "WebSocket \u{b7} H.264 \u{b7} 60 fps \u{b7} 12.5 Mbps";
    let wide = |words: &str| measure_text(Face::Mono, 12.0, words).0;
    assert_eq!(whole_parts(line, 12.0, wide(line)), line);
    let less = "WebSocket \u{b7} H.264 \u{b7} 60 fps";
    assert_eq!(whole_parts(line, 12.0, wide(line) - 1.0), less);
    // The first part stays, and is cut where even it has no room.
    assert_eq!(whole_parts(line, 12.0, 1.0), "WebSocket");
}

/// A page over WebSockets whose server lets the sound's form be picked, with the sound in front.
fn with_sound(look: UiShellId, metrics: DisplayMetrics) -> SelkiesUi {
    let sound = View::ALL.iter().position(|view| *view == View::Audio);
    let mut ui = open_at(look, metrics, sound.expect("the view of the sound"));
    ui.state.device.browser = true;
    for (key, value, allowed) in [
        ("audio_codec", "opus", json!(["opus", "pcm"])),
        (
            "audio_target_buffer_ms",
            "10",
            json!(["2.5", "5", "10", "20", "160"]),
        ),
        ("audio_frame_duration_ms", "10", json!(["5", "10", "20"])),
    ] {
        let held = ServerSettingState {
            value: json!(value),
            allowed: allowed.as_array().cloned(),
            ..ServerSettingState::default()
        };
        ui.state.settings.set_server_setting(key, held);
    }
    let hint = ServerSettingState {
        value: json!(false),
        ..ServerSettingState::default()
    };
    ui.state
        .settings
        .set_server_setting("audio_low_latency_hint", hint);
    ui.rebuild();
    ui
}

/// What the slider of this id says of its value.
fn figure(ui: &SelkiesUi, id: &str) -> String {
    let item = ui.scene().find(id).unwrap_or_else(|| panic!("{id}"));
    match &item.node.what {
        What::Slider { value, .. } => value.clone(),
        other => panic!("{id} is {other:?}"),
    }
}

#[test]
fn the_sound_is_sent_as_it_is_picked() {
    let bitrate = "set:audio_bitrate";
    for look in LOOKS {
        for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
            let mut ui = with_sound(look, preset.metrics());
            assert!(ui.inspect().lints().is_empty(), "{look}");
            let before = figure(&ui, bitrate);
            if look == UiShellId::Classic {
                let _ = press(&mut ui, "list:audio_codec");
            }
            let out = press(&mut ui, "set:audio_codec:pcm");
            assert_eq!(set(&out, "audio_codec"), Some(json!("pcm")));
            ui.rebuild();
            // Raw sound takes what it takes.
            assert_eq!(figure(&ui, bitrate), "3072 kbps");
            assert!(
                ui.scene()
                    .find(bitrate)
                    .is_some_and(|item| item.node.disabled)
            );
            // Opus comes in its place while one of the session's pages plays no other.
            ui.state.device.opus_for_pcm = true;
            ui.rebuild();
            assert_eq!(figure(&ui, bitrate), before);
            let slider = ui.scene().find(bitrate).map(|item| item.node.disabled);
            assert_eq!(slider, Some(false));
            ui.state.device.opus_for_pcm = false;
            ui.rebuild();
            assert!(ui.inspect().lints().is_empty(), "{look}");
            if look == UiShellId::Classic {
                let _ = press(&mut ui, "list:audio_codec");
            }
            let out = press(&mut ui, "set:audio_codec:opus");
            assert_eq!(set(&out, "audio_codec"), Some(json!("opus")));
            ui.rebuild();
            assert_eq!(figure(&ui, bitrate), before);
        }
    }
}

#[test]
fn the_buffer_of_the_sound_has_the_sizes_there_are_packets_for() {
    let (buffer, name) = ("set:audio_target_buffer_ms", "audio_target_buffer_ms");
    let mut ui = with_sound(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    assert_eq!(figure(&ui, buffer), "10 ms");
    assert!(ui.scene().find("audio_buffer:says").is_none());
    let _ = ui.handle_input(&UiInput::FocusOn {
        id: buffer.to_owned(),
    });
    let mut go = |code| set(&key(&mut ui, code), name);
    assert_eq!(go(KeyCode::ArrowLeft), Some(json!("5")));
    // There are no packets of 2.5 ms here, though the size is allowed.
    assert_eq!(go(KeyCode::ArrowLeft), None);
    assert_eq!(go(KeyCode::ArrowRight), Some(json!("10")));
    assert_eq!(go(KeyCode::ArrowRight), Some(json!("20")));
    assert_eq!(go(KeyCode::ArrowRight), Some(json!("160")));
    assert_eq!(go(KeyCode::ArrowRight), None);
    // A reserve is this client's own, and a packet everybody's.
    ui.state
        .settings
        .hold("audio_frame_duration_ms", json!("5"));
    ui.rebuild();
    assert_eq!(figure(&ui, buffer), "160 ms");
    let _ = ui.state.set(name, json!("10"));
    ui.rebuild();
    assert_eq!(figure(&ui, buffer), "5 ms");
    // What so small a buffer may do is said beside it.
    assert!(ui.scene().find("audio_buffer:says").is_some());
}

/// A server's lists may have any length, and the window waits while they are looked through.
#[test]
fn a_server_with_very_many_sizes_of_the_buffer_does_not_hold_the_window_up() {
    let mut ui = with_sound(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    let all: Vec<_> = (0..200_000).map(|n| json!(f64::from(n) / 1e6)).collect();
    for key in ["audio_target_buffer_ms", "audio_frame_duration_ms"] {
        let said = ui.state.settings.server_setting(key).expect("one").clone();
        let said = ServerSettingState {
            allowed: Some(all.clone()),
            ..said
        };
        ui.state.settings.set_server_setting(key, said);
    }
    let begun = std::time::Instant::now();
    ui.rebuild();
    assert!(begun.elapsed().as_secs() < 5, "{:?}", begun.elapsed());
}

#[test]
fn a_page_alone_asks_its_browser_for_low_latency() {
    let (hint, name) = ("set:audio_low_latency_hint", "audio_low_latency_hint");
    let mut ui = with_sound(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    assert_eq!(set(&press(&mut ui, hint), name), Some(json!(true)));
    ui.rebuild();
    assert_eq!(set(&press(&mut ui, hint), name), Some(json!(false)));
    ui.state.device.browser = false;
    ui.rebuild();
    assert!(ui.scene().find(hint).is_none(), "a native client has none");
}

#[test]
fn the_codec_of_the_sound_is_picked_over_websockets_alone_and_its_buffer_over_webtransport_too() {
    let rows = |ui: &mut SelkiesUi| {
        ui.rebuild();
        [
            "set:audio_codec:pcm",
            "set:audio_target_buffer_ms",
            "set:audio_low_latency_hint",
        ]
        .map(|id| ui.scene().find(id).is_some())
    };
    let carried = |by: &str| {
        Some(TransportUse {
            picked: by.to_owned(),
            carries: by.to_owned(),
            fell_back: false,
            mode: by.to_owned(),
        })
    };
    let mut ui = with_sound(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    assert_eq!(rows(&mut ui), [true; 3]);
    ui.state.snapshot.role = SessionRole::Viewer;
    assert_eq!(rows(&mut ui), [false; 3], "it is not a viewer's");
    ui.state.snapshot.role = SessionRole::Controller;
    for (by, there) in [
        ("webtransport", [false, true, true]),
        ("webrtc", [false; 3]),
        ("websockets", [true; 3]),
    ] {
        ui.state.transport_in_use = carried(by);
        assert_eq!(rows(&mut ui), there, "{by}");
    }
    let mut fallen = carried("websockets");
    if let Some(now) = &mut fallen {
        now.mode = "webtransport".to_owned();
        now.fell_back = true;
    }
    ui.state.transport_in_use = fallen;
    assert_eq!(
        rows(&mut ui),
        [false, true, true],
        "a server in the WebTransport mode sends Opus over the WebSocket too"
    );
    // A page is told of its transport by the setting.
    ui.state.transport_in_use = None;
    let _ = ui.state.set("transport", json!("webtransport"));
    assert_eq!(rows(&mut ui), [false, true, true]);
    let _ = ui.state.set("transport", json!("websockets"));
    ui.state.is_secondary_display = true;
    assert_eq!(rows(&mut ui), [false; 3]);
    ui.state.is_secondary_display = false;
    let one = |value: &str| ServerSettingState {
        value: json!(value),
        allowed: Some(vec![json!(value)]),
        ..ServerSettingState::default()
    };
    let settings = &mut ui.state.settings;
    settings.set_server_setting("audio_codec", one("opus"));
    settings.set_server_setting("audio_target_buffer_ms", one("10"));
    let fixed = ServerSettingState {
        value: json!(true),
        locked: true,
        ..ServerSettingState::default()
    };
    settings.set_server_setting("audio_low_latency_hint", fixed);
    assert_eq!(rows(&mut ui), [false; 3], "there is nothing to pick");
}

/// The session with nothing open over it, once what moves has come to rest.
fn closed(look: UiShellId, metrics: DisplayMetrics) -> SelkiesUi {
    let mut ui = open(look, metrics);
    ui.state.dashboard_open = false;
    for _ in 0..40 {
        ui.rebuild();
        let _ = ui.tick(100, false);
    }
    ui
}

#[test]
fn nothing_said_or_pressed_lies_under_the_handle() {
    let portrait = ViewportPreset::MobilePortrait.metrics();
    let turned = DisplayMetrics {
        width: portrait.height,
        height: portrait.width,
        ..portrait
    };
    let places = [
        None,
        Some((0.0, 0.05, ActivatorEdge::Left)),
        Some((1.0, 0.05, ActivatorEdge::Right)),
        Some((0.5, 0.0, ActivatorEdge::Top)),
    ];
    for look in LOOKS {
        for metrics in [portrait, turned, ViewportPreset::Desktop720p.metrics()] {
            for (place, locale) in places.iter().zip([Locale::En, Locale::Ar].iter().cycle()) {
                let mut ui = closed(look, metrics);
                ui.state.locale = *locale;
                if let Some((x, y, edge)) = place {
                    let held = &mut ui.state.activator;
                    (held.x_frac, held.y_frac, held.edge) = (*x, *y, *edge);
                    held.user_positioned = true;
                }
                for at in 0..8 {
                    let said = format!("notice {at}, which has more to say than one line holds");
                    ui.state.push_toast(ToastLevel::Info, said, 5_000);
                }
                ui.rebuild();
                let handle = ui.scene().find("activator").expect("the handle").rect;
                for part in ui.scene().parts.iter().filter(|part| part.id == "toast") {
                    let [x, y, w, h] = part.rect;
                    let apart = x >= handle[0] + handle[2]
                        || handle[0] >= x + w
                        || y >= handle[1] + handle[3]
                        || handle[1] >= y + h;
                    assert!(apart, "{look} {place:?}: {:?} under {handle:?}", part.rect);
                    assert!(x >= 0.0 && x + w <= metrics.width as f32, "{look}: {x} {w}");
                }
            }
        }
    }
}

#[test]
fn the_handle_leaves_the_corners_and_the_bars_of_a_desktop_free() {
    for look in LOOKS {
        let mut ui = closed(look, ViewportPreset::Desktop1080p.metrics());
        let _ = ui.handle_input(&UiInput::PointerMove { x: 900.0, y: 500.0 });
        let reached = |x: f32, y: f32| ui.scene().control_at(x, y).is_some();
        // A task bar with its icons, a title bar with its buttons, and a scroll bar.
        assert!((0..1920).all(|x| !reached(x as f32, 1050.0) && !reached(x as f32, 20.0)));
        assert!((0..1080).all(|y| !reached(1910.0, y as f32) && !reached(12.0, y as f32)));
        assert!((0..1080).any(|y| reached(1.0, y as f32)), "{look}");
    }
}

/// The columns of Classic's handle that have its bar in them.
fn bar_of(ui: &mut SelkiesUi) -> [f32; 2] {
    let [x, y, w, h] = ui.scene().find("activator").expect("the handle").rect;
    let picture = ui.draw_cpu();
    let row = ((y + h * 0.5) as u32 * picture.width) as usize;
    let seen = |at: &usize| picture.pixels[(row + at) * 4 + 3] > 90;
    let columns: Vec<usize> = (x as usize..(x + w) as usize).filter(seen).collect();
    [columns[0] as f32, columns[columns.len() - 1] as f32 + 1.0]
}

#[test]
fn classics_bar_is_where_the_sidebars_is_whichever_the_sizes() {
    let desktop = ViewportPreset::Desktop1080p.metrics();
    let by_finger = DisplayMetrics {
        touch: true,
        ..desktop
    };
    for metrics in [desktop, by_finger] {
        for (edge_swipe, middle) in [(false, 7.5), (true, 17.5)] {
            for locale in [Locale::En, Locale::Ar] {
                let mut ui = closed(UiShellId::Classic, metrics);
                ui.state.locale = locale;
                ui.state.edge_swipe = edge_swipe;
                ui.rebuild();
                let [from, to] = bar_of(&mut ui);
                let rtl = locale == Locale::Ar;
                let at = (from + to) * 0.5;
                let at = if rtl { 1920.0 - at } else { at };
                assert!((at - middle).abs() <= 1.0, "{locale:?}: {from} to {to}");
                // All of it is pressed.
                assert!(ui.scene().control_at(from, 540.0).is_some());
                assert!(ui.scene().control_at(to - 0.5, 540.0).is_some());
            }
        }
    }
}

#[test]
fn a_finger_changes_no_size_and_reaches_a_slim_handle() {
    for look in LOOKS {
        let mut ui = closed(look, ViewportPreset::Desktop1080p.metrics());
        let slim = ui.scene().find("activator").expect("the handle").rect;
        let y = slim[1] + slim[3] * 0.5;
        // Beyond a finger's reach the press is the session's.
        let far = ui.finger_down(60.0, y);
        assert_eq!(far, (60.0, y), "{look}");
        ui.finger_up();
        let (x, y) = ui.finger_down(40.0, y);
        assert!(ui.scene().control_at(x, y).is_some(), "{look}: {x} {y}");
        let _ = ui.handle_input(&UiInput::PointerMove { x, y });
        assert_eq!(ui.cursor_kind(), selkies_ui::runtime::CursorKind::Grab);
        assert_eq!(ui.scene().find("activator").expect("it").rect, slim);
        let _ = ui.handle_input(&UiInput::TouchDown { x, y });
        let _ = ui.handle_input(&UiInput::TouchTap { x, y });
        ui.finger_up();
        assert!(ui.state.dashboard_open, "{look}");
        assert!(ui.state.hovered_id.is_none() && !ui.state.finger_sized);
        // Shut again it is as slim as it was.
        let shuts = if look == UiShellId::Classic {
            "activator"
        } else {
            "close_dashboard"
        };
        let _ = press(&mut ui, shuts);
        let _ = ui.handle_input(&UiInput::PointerMove { x: 900.0, y: 500.0 });
        (0..80).for_each(|_| {
            let _ = ui.tick(16, false);
        });
        ui.rebuild();
        assert_eq!(ui.scene().find("activator").expect("it").rect, slim);
    }
}

#[test]
fn a_new_user_is_told_once_where_the_controls_are() {
    for preset in [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait] {
        for locale in Locale::ALL {
            let mut ui = closed(UiShellId::Pulse, preset.metrics());
            ui.state.locale = locale;
            ui.rebuild();
            let small = ui.scene().find("activator").expect("the handle").rect;
            ui.state.activator.untold = true;
            let _ = ui.tick(16, false);
            ui.rebuild();
            assert!(ui.take_handle_told() && !ui.take_handle_told());
            let words = ui.state.translator().t("client.controlsHere").to_owned();
            let told = ui.scene().find("activator").expect("the handle");
            assert_eq!(told.node.name, words);
            assert!(told.rect[2] > small[2] && told.rect[2] <= preset.metrics().width as f32);
            assert!(ui.inspect().lints().is_empty(), "{locale:?}");
            // The first press ends it, wherever it is.
            let _ = ui.handle_input(&UiInput::PointerDown {
                x: 300.0,
                y: 600.0,
                button: MouseButton::Left,
            });
            ui.rebuild();
            assert_eq!(ui.scene().find("activator").expect("it").rect, small);
            let _ = ui.tick(16, false);
            assert!(!ui.take_handle_told() && ui.state.activator.telling_ms == 0);
        }
    }
    let mut ui = closed(UiShellId::Pulse, ViewportPreset::Desktop720p.metrics());
    ui.state.activator.untold = true;
    let _ = ui.tick(16, false);
    assert_eq!(ui.next_wake_ms(), Some(12_000));
    let _ = ui.tick(12_000, false);
    assert_eq!(ui.state.activator.telling_ms, 0);
}

#[test]
fn a_running_session_is_not_said_to_run_and_another_state_is() {
    let mut ui = hub_of(UiShellId::Pulse, ViewportPreset::MobilePortrait.metrics());
    ui.state.hub.active_tab = HubTab::RunningSessions;
    let held = ui.state.hub.sealskin.as_mut().expect("a workspace");
    held.running[1].status = "paused".to_owned();
    let ids = [0, 1].map(|at| format!("hub:session:{}", held.running[at].session_id));
    ui.rebuild();
    let says = ids.map(|id| match &ui.scene().find(&id).expect("it").node.what {
        What::Item { sub, .. } => sub.clone(),
        other => panic!("{other:?}"),
    });
    assert_eq!(says, ["", "paused"]);
}

#[test]
fn the_hub_says_that_the_session_behind_it_hears_the_microphone() {
    for preset in [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait] {
        for locale in Locale::ALL {
            let mut ui = hub_of(UiShellId::Pulse, preset.metrics());
            ui.state.locale = locale;
            ui.state.snapshot.status = ConnectionStatus::Connected;
            ui.rebuild();
            assert!(ui.scene().find("hub:microphone").is_none());
            let settings = &mut ui.state.settings;
            settings.set_client_override("microphone_enabled", json!(true), true);
            for tab in 0..4 {
                click(&mut ui, &format!("hub:tab:{tab}"));
                assert!(ui.scene().find("hub:microphone").is_some(), "{tab}");
            }
            // A server that says nothing may hear all the same.
            for status in [
                ConnectionStatus::Reconnecting,
                ConnectionStatus::Disconnected,
            ] {
                ui.state.snapshot.status = status;
                ui.rebuild();
                assert!(ui.scene().find("hub:microphone").is_some(), "{status:?}");
            }
            ui.state.snapshot.status = ConnectionStatus::Connected;
            ui.rebuild();
            // The page's own two buttons that wait for an address are pale, as what cannot be pressed is.
            let mut lints = ui.inspect().lints().into_iter();
            let own = lints.find(|lint| lint.detail.contains("hub:microphone"));
            assert!(own.is_none(), "{locale:?}: {own:?}");
            let done = press(&mut ui, "hub:microphone_off");
            let off = UiCommand::ToggleStream {
                kind: StreamKind::Microphone,
                enabled: false,
            };
            assert_eq!(done, std::slice::from_ref(&off));
            ui.rebuild();
            assert!(ui.scene().find("hub:microphone").is_none());
            // The room behind the hub has it by a switch of its own.
            enter_room(&mut ui, RoomRole::Participant);
            ui.state.room.as_mut().expect("a room").mic = true;
            ui.rebuild();
            let room = UiCommand::Room(RoomAsk::Microphone(false));
            let done = press(&mut ui, "hub:microphone_off");
            assert_eq!(done, std::slice::from_ref(&room));
            let settings = &mut ui.state.settings;
            settings.set_client_override("microphone_enabled", json!(true), true);
            ui.rebuild();
            assert_eq!(press(&mut ui, "hub:microphone_off"), [off, room]);
        }
    }
}

#[test]
fn the_agents_can_be_held_back_at_any_time() {
    for look in LOOKS {
        for preset in [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait] {
            let mut ui = open(look, preset.metrics());
            ui.state.dashboard_open = false;
            ui.state.page_notices = vec![PageNotice {
                id: "agents".to_owned(),
                message: "An agent is at work: Helper".to_owned(),
                action: "Pause".to_owned(),
                other: "Stop".to_owned(),
                ..PageNotice::default()
            }];
            for at in 0..8 {
                ui.state
                    .push_toast(ToastLevel::Info, format!("notice {at}"), 5_000);
            }
            ui.rebuild();
            let _ = ui.tick(2_000, false);
            let lints = ui.inspect().lints();
            assert!(lints.is_empty(), "{look}: {lints:?}");
            let id = || "agents".to_owned();
            // What else is said makes no room for itself there.
            let paused = press(&mut ui, "notice:agents:use");
            assert_eq!(paused, [UiCommand::UsePageNotice(id())], "{look}");
            let stopped = press(&mut ui, "notice:agents:other");
            assert_eq!(stopped, [UiCommand::OtherPageNotice(id())], "{look}");
        }
    }
}

#[test]
fn an_agents_question_shows_whole_and_takes_no_key() {
    for look in LOOKS {
        for preset in [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait] {
            // As long as the server lets one be, in letters that are as wide as they come.
            for text in [
                "질문".repeat(120),
                "W".repeat(240),
                "Delete <b>it</b>?".to_owned(),
            ] {
                let mut ui = open(look, preset.metrics());
                ui.state.dashboard_open = false;
                let notice = |id: &str, quote: &str| PageNotice {
                    id: id.to_owned(),
                    message: "An agent asks: Helper".to_owned(),
                    quote: quote.to_owned(),
                    note: "The agent wrote this, not Selkies.".to_owned(),
                    action: "Yes".to_owned(),
                    other: "No".to_owned(),
                    ..PageNotice::default()
                };
                ui.state.page_notices = vec![notice("agent-question", &text), notice("agents", "")];
                for at in 0..8 {
                    ui.state
                        .push_toast(ToastLevel::Info, format!("notice {at}"), 5_000);
                }
                ui.rebuild();
                let _ = ui.tick(2_000, false);
                let lints = ui.inspect().lints();
                assert!(lints.is_empty(), "{look}: {lints:?}");
                let top = |id: &str| ui.scene().find(id).expect(id).rect[1];
                assert!(top("notice:agents:use") < top("notice:agent-question"));
                let quote = ui.scene().find("notice:agent-question:quote").unwrap();
                assert_eq!(quote.node.name, text, "as it was written");
                assert!(top("notice:agent-question:note") >= quote.rect[1] + quote.rect[3]);
                for key in [KeyCode::Enter, KeyCode::Space] {
                    let mods = Modifiers::default();
                    let done = ui.handle_input(&UiInput::KeyPress { key, mods });
                    assert!(done.is_empty(), "{look}: {done:?}");
                }
                let answer = press(&mut ui, "notice:agent-question:other");
                let no = UiCommand::OtherPageNotice("agent-question".to_owned());
                assert_eq!(answer, [no], "{look}");
            }
        }
    }
}

#[test]
fn the_chords_that_are_listed_are_those_the_device_has() {
    let listed = |browser: bool, capabilities: ClientCapabilities| {
        let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
        ui.state.device.browser = browser;
        ui.state.snapshot.capabilities = capabilities;
        let mut found = Vec::new();
        for view in 0..View::ALL.len() {
            ui.state.active_tab = view;
            ui.rebuild();
            let items = ui.scene().parts.iter().flat_map(|part| &part.items);
            found.extend(items.filter_map(|item| {
                let id = item.node.id.as_str();
                let chord = id.strip_prefix("line:sections.shortcuts.");
                chord
                    .or((id == "set:keyboard_shortcuts").then_some("switch"))
                    .map(str::to_owned)
            }));
        }
        found.sort();
        found.dedup();
        found
    };
    let desktop = [
        "fullscreen",
        "gamingMode",
        "openMenu",
        "pointerLock",
        "switch",
    ];
    assert_eq!(listed(false, ClientCapabilities::desktop_native()), desktop);
    let phone = ClientCapabilities {
        is_mobile: true,
        ..ClientCapabilities::desktop_native()
    };
    assert_eq!(listed(false, phone), ["openMenu"]);
    let page = listed(true, SelkiesUi::demo_web().state.snapshot.capabilities);
    let own = ["focusDashboard", "toggleGamepad"].map(str::to_owned);
    assert!(own.iter().all(|chord| page.contains(chord)) && page.len() == 7);
}

#[test]
fn a_chord_of_ones_own_is_written_added_and_taken_away() {
    let chord = |name: &str, own| PageTool {
        card: "keys".to_owned(),
        id: format!("chord:{name}"),
        name: name.to_owned(),
        on: None,
        own,
    };
    let input = View::ALL.iter().position(|view| *view == View::Input);
    let input = input.expect("the view of the input");
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), input);
        assert!(ui.scene().find("chord:add").is_none());
        ui.state.page_tools = vec![chord("Alt+Tab", false), chord("Win+D", true)];
        ui.rebuild();
        let tool = |id: &str| vec![UiCommand::PageTool(id.to_owned())];
        assert_eq!(press(&mut ui, "tool:chord:Alt+Tab"), tool("chord:Alt+Tab"));
        assert!(ui.scene().find("tool:chord:Alt+Tab:remove").is_none());
        let away = press(&mut ui, "tool:chord:Win+D:remove");
        assert_eq!(away, tool("chord:remove:Win+D"));

        ui.state.set_text("chord:new", "ctrl+what");
        ui.rebuild();
        assert_eq!(press(&mut ui, "chord:add"), []);
        ui.rebuild();
        assert!(ui.scene().find("chord:refused").is_some());
        ui.state.set_text("chord:new", "ctrl+shift+t");
        ui.rebuild();
        assert!(ui.scene().find("chord:refused").is_none());
        assert_eq!(press(&mut ui, "chord:add"), tool("chord:add:Ctrl+Shift+T"));
        assert_eq!(ui.state.text("chord:new"), "");
    }
}

/// A button that shares a row takes a row more before its words are cut.
#[test]
fn no_button_beside_another_has_its_words_cut_in_any_language() {
    let presets = [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait];
    for locale in Locale::ALL {
        for (look, preset) in LOOKS
            .into_iter()
            .flat_map(|look| presets.map(|p| (look, p)))
        {
            // The first view has the most of them beside it, and German long words on every one.
            let views = if locale == Locale::De {
                View::ALL.len()
            } else {
                1
            };
            for view in 0..views {
                let mut ui = open_at(look, preset.metrics(), view);
                ui.state.locale = locale;
                let midi = ui.state.translator().t("topMenu.midi").to_owned();
                ui.state.page_tools = vec![PageTool {
                    card: "streams".to_owned(),
                    id: "midi".to_owned(),
                    name: midi,
                    on: Some(false),
                    own: false,
                }];
                ui.rebuild();
                let place = format!("{locale:?}, {look}, {}, view {view}", preset.as_str());
                let look = Look::new(&ui.state, &ui.metrics);
                let shared: Vec<&Placed> = ui
                    .scene()
                    .items()
                    .filter(|item| matches!(item.node.width, Width::Share(_)))
                    .collect();
                for item in &shared {
                    let (What::Button { sub } | What::Chip { sub, .. } | What::Pick { sub, .. }) =
                        &item.node.what
                    else {
                        continue;
                    };
                    let is_beside = shared.iter().any(|other| {
                        other.node.id != item.node.id
                            && other.rect[1] == item.rect[1]
                            && (other.rect[0] - item.rect[0]).abs() < item.rect[2] * 1.5
                    });
                    if !sub.is_empty() || !is_beside {
                        continue;
                    }
                    let is_tall = !item.node.icon.is_empty() && item.rect[3] >= look.px(44.0);
                    let size = if is_tall { look.px(11.0) } else { look.body() };
                    let words = look.case(&item.node.name);
                    let wide = measure_text(Face::Bold, size, &words).0;
                    assert!(wide <= item.rect[2], "{place}: {words} is cut");
                }
            }
        }
    }
}

#[test]
fn a_lasting_permission_is_read_whole_in_every_language() {
    for locale in Locale::ALL {
        for look in LOOKS {
            for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
                let mut ui = open(look, preset.metrics());
                ui.state.locale = locale;
                ui.state.dashboard_open = false;
                let always = ui.state.translator().t("client.printsAlways").to_owned();
                ui.state.page_notices = vec![PageNotice {
                    id: "print:1".to_owned(),
                    message:
                        "Printing: a long name of a letter.pdf, another long name.pdf (2, 3 KB)"
                            .to_owned(),
                    action: "Open".to_owned(),
                    always: always.clone(),
                    closable: true,
                    ..PageNotice::default()
                }];
                ui.rebuild();
                let place = |id: &str| ui.scene().find(id).expect("it is there").rect;
                let [_, top, _, high] = place("notice:print:1");
                let [_, below, _, own] = place("notice:print:1:always");
                assert!(below + own <= top + high, "{locale:?}, {look:?}");
                let [_, button, _, tall] = place("notice:print:1:use");
                assert!(button + tall <= below, "one under the other");
                let out = press(&mut ui, "notice:print:1:always");
                assert_eq!(out, [UiCommand::AlwaysUsePageNotice("print:1".to_owned())]);
                let lints = ui.inspect().lints();
                let cut = lints
                    .iter()
                    .filter(|lint| lint.kind == LayoutLintKind::TextClipped);
                assert_eq!(cut.count(), 0, "{locale:?}, {look:?}: {always}");
            }
        }
    }
}

#[test]
fn a_viewer_is_offered_nothing_it_may_not_do() {
    let own = [
        "tab:",
        "stats_overlay",
        "set:stats_overlay",
        "set:translucency",
        "shell:",
        "theme:",
        "activator",
        "close_dashboard",
        "mode:",
        "modal:diagnostics",
        "drawer:toggle",
        "classic:menu",
    ];
    for look in LOOKS {
        for view in 0..View::ALL.len() {
            let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), view);
            // What one of a room's viewers is offered there is the room's to say.
            ui.state.leave_room();
            ui.state.snapshot.role = SessionRole::Viewer;
            ui.state.snapshot.capabilities.is_native = false;
            ui.rebuild();
            for item in ui.scene().items().filter(|item| item.node.is_control()) {
                let id = item.node.id.as_str();
                let its = own.iter().any(|name| id.starts_with(name));
                assert!(its, "{look}: a viewer is offered {id}");
            }
        }
    }
}

#[test]
fn a_viewer_leaves_a_program_of_its_own_and_turns_its_sound() {
    for look in LOOKS {
        let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
        ui.state.snapshot.role = SessionRole::Viewer;
        ui.state.snapshot.capabilities.is_native = true;
        ui.state.snapshot.capabilities.supports_sealskin_hub = true;
        let mut found = BTreeSet::new();
        for (view, tuned) in (0..View::ALL.len()).flat_map(|view| [(view, false), (view, true)]) {
            // Aura has the pages behind a button of its overview, Classic behind collapsible sections.
            ui.state.active_tab = view;
            ui.state.drawer_open = tuned;
            if look == UiShellId::Classic {
                ui.state.open_sections.insert("audio".to_owned());
            }
            ui.rebuild();
            found.extend(ui.scene().items().map(|item| item.node.id.clone()));
        }
        for id in ["disconnect", "session:return_hub", "set:audio_volume"] {
            assert!(found.contains(id), "{look}: {id}");
        }
        for id in [
            "files:open",
            "set:video_bitrate",
            "set:framerate",
            "set:audio_bitrate",
            "list:audio_input",
        ] {
            assert!(!found.contains(id), "{look}: {id}");
        }
    }
}

#[test]
fn a_language_written_from_the_right_has_the_whole_interface_turned_over() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let mut ui = open(UiShellId::Pulse, metrics);
    let left = ui.scene().find("tab:0").expect("a tab").rect;
    ui.state.locale = Locale::Ar;
    let _ = ui.state.set("audio_volume", json!(50));
    ui.rebuild();
    let turned = ui.scene().find("tab:0").expect("a tab").rect;
    assert!((metrics.width as f32 - left[0] - left[2] - turned[0]).abs() < 1.0);
    // The far end of a slider is at the left.
    let volume = ui
        .scene()
        .find("set:audio_volume")
        .expect("the volume")
        .rect;
    let (x, y) = (volume[0] + 2.0, volume[1] + volume[3] - 8.0);
    let out = ui.handle_input(&UiInput::PointerDown { x, y, button: LEFT });
    assert_eq!(set(&out, "audio_volume"), Some(json!(100)));
}

#[test]
fn the_stream_between_the_parts_of_a_look_with_wings_stays_the_sessions() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    for (look, between) in [
        (UiShellId::Tactile, HitResult::BackdropDismiss),
        (UiShellId::Aura, HitResult::BackdropDismiss),
        (UiShellId::Vector01, HitResult::PassThrough),
        (UiShellId::Pulse, HitResult::PassThrough),
        (UiShellId::Classic, HitResult::PassThrough),
    ] {
        let ui = open(look, metrics);
        assert_eq!(ui.hit_test(450.0, 85.0), between, "{look}");
    }
}

#[test]
fn the_keyboard_goes_to_the_session_with_the_pointer() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let beside = UiInput::PointerMove { x: 450.0, y: 85.0 };
    for look in [UiShellId::Vector01, UiShellId::Pulse] {
        let mut ui = open(look, metrics);
        let _ = press(&mut ui, "tab:2");
        assert!(ui.wants_keyboard_capture(), "{look}: pressed");
        let _ = ui.handle_input(&beside);
        assert!(!ui.wants_keyboard_capture(), "{look}: left");
        assert!(ui.state.dashboard_open, "{look}: it stays open");

        // A press that is held is the interface's wherever the pointer is.
        let (x, y) = center(ui.scene().find("tab:2").expect("a tab"));
        let _ = ui.handle_input(&UiInput::PointerDown { x, y, button: LEFT });
        let _ = ui.handle_input(&beside);
        assert!(ui.wants_keyboard_capture(), "{look}: held");
        let _ = ui.handle_input(&UiInput::PointerUp {
            x: 450.0,
            y: 85.0,
            button: LEFT,
        });
        let _ = ui.handle_input(&beside);
        assert!(!ui.wants_keyboard_capture(), "{look}: let go");
    }
    // These two have the whole window while they are open.
    for look in [UiShellId::Tactile, UiShellId::Aura] {
        let mut ui = open(look, metrics);
        let _ = ui.handle_input(&beside);
        assert!(ui.wants_keyboard_capture(), "{look}");
    }
}

#[test]
fn the_drawer_of_classic_opens_beside_a_user_who_types_on() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let shut = || {
        let mut ui = open(UiShellId::Classic, metrics);
        let _ = ui.fold();
        assert!(!ui.state.dashboard_open && !ui.is_open());
        ui
    };
    // By the pointer or a finger on the handle, which stays over it.
    for finger in [false, true] {
        let mut ui = shut();
        if finger {
            let (x, y) = center(ui.scene().find("activator").expect("the handle"));
            let _ = ui.handle_input(&UiInput::TouchTap { x, y });
        } else {
            let _ = press(&mut ui, "activator");
        }
        assert!(ui.is_open(), "finger {finger}");
        assert!(!ui.wants_keyboard_capture(), "finger {finger}");
        // A control in it takes the keyboard, and shutting it gives it back.
        let _ = press(&mut ui, "section:video:head");
        assert!(ui.wants_keyboard_capture(), "finger {finger}");
        let _ = press(&mut ui, "activator");
        assert!(!ui.is_open() && !ui.wants_keyboard_capture());
    }
    // By the chord, and led in and back by the other one.
    let mut ui = shut();
    let _ = ui.toggle_beside();
    assert!(ui.is_open() && !ui.wants_keyboard_capture());
    let _ = ui.lead_keyboard();
    assert!(ui.is_open() && ui.wants_keyboard_capture());
    let _ = ui.lead_keyboard();
    assert!(ui.is_open() && !ui.wants_keyboard_capture());
    let mut ui = shut();
    let _ = ui.lead_keyboard();
    assert!(ui.is_open() && ui.wants_keyboard_capture());

    // The other looks are walked by key from the first.
    for look in [UiShellId::Vector01, UiShellId::Pulse, UiShellId::Tactile] {
        let mut ui = open(look, metrics);
        let _ = ui.fold();
        let _ = ui.toggle_beside();
        assert!(ui.wants_keyboard_capture(), "{look}");
    }
}

#[test]
fn a_press_of_the_handle_that_is_taken_back_opens_nothing() {
    for look in LOOKS {
        let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
        let _ = ui.fold();
        // The handle is there again once the interface has gone.
        for _ in 0..20 {
            let _ = ui.tick(100, true);
        }
        ui.rebuild();
        let (x, y) = center(
            ui.scene()
                .find("activator")
                .unwrap_or_else(|| panic!("no handle in {look}")),
        );
        let _ = ui.handle_input(&UiInput::PointerDown { x, y, button: LEFT });
        let _ = ui.handle_input(&UiInput::PointerUp {
            x: -1.0,
            y: -1.0,
            button: LEFT,
        });
        assert!(!ui.is_open(), "{look}");
        let _ = press(&mut ui, "activator");
        assert!(ui.is_open(), "{look}: the next one does");
    }
}

#[test]
fn a_key_of_the_sessions_leaves_the_keyboard_to_the_session() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    ui.state.device.touch = true;
    ui.state.page_tools = vec![PageTool {
        card: "keys".to_owned(),
        id: "hold:ControlLeft".to_owned(),
        name: "CTRL".to_owned(),
        on: Some(false),
        ..PageTool::default()
    }];
    ui.rebuild();
    let _ = ui.lead_keyboard();
    let _ = ui.lead_keyboard();
    for captured in [false, true] {
        if ui.wants_keyboard_capture() != captured {
            let _ = ui.lead_keyboard();
        }
        let out = press(&mut ui, "tool:hold:ControlLeft");
        assert_eq!(
            out,
            [UiCommand::PageTool("hold:ControlLeft".to_owned())],
            "captured {captured}"
        );
        assert!(!ui.wants_keyboard_capture(), "captured {captured}");
    }
}

#[test]
fn a_field_keeps_the_keyboard_as_the_pointer_leaves_it() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let input = View::ALL.iter().position(|view| *view == View::Input);
    let mut ui = open_at(
        UiShellId::Pulse,
        metrics,
        input.expect("the view of the input"),
    );
    ui.state.page_tools = vec![PageTool {
        card: "keys".to_owned(),
        id: "chord:Alt+Tab".to_owned(),
        name: "Alt+Tab".to_owned(),
        ..PageTool::default()
    }];
    ui.rebuild();
    let _ = press(&mut ui, "chord:new");
    let _ = ui.handle_input(&UiInput::PointerMove { x: 450.0, y: 85.0 });
    assert!(ui.wants_text_input() && ui.wants_keyboard_capture());
}

#[test]
fn nothing_is_drawn_and_nobody_is_woken_while_nothing_changes() {
    for look in LOOKS {
        for is_open in [true, false] {
            let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
            ui.state.dashboard_open = is_open;
            let _ = ui.tick(16, false);
            let _ = ui.draw_gpu();
            for _ in 0..600 {
                assert!(!ui.tick(16, true), "{look} open={is_open} asks to be drawn");
                assert_eq!(ui.next_wake_ms(), None);
            }
        }
    }
}

#[test]
fn a_servers_text_is_shown_and_never_obeyed() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    let _ = press(&mut ui, "files:open");
    let hostile = "set:encoder:jpeg\u{202e}gpj.exe\n";
    ui.state.files.loading = false;
    ui.state.files.entries = vec![FileEntry {
        name: hostile.to_owned(),
        path: hostile.to_owned(),
        is_dir: false,
        size: Some(1),
        mtime: String::new(),
    }];
    ui.rebuild();
    let id = format!("file:{hostile}");
    let shown = &ui.scene().find(&id).expect("the file").node.name;
    assert!(!shown.contains(['\u{202e}', '\n']), "{shown:?}");
    let path = hostile.to_owned();
    assert_eq!(press(&mut ui, &id), vec![UiCommand::DownloadFile { path }]);
}

#[test]
fn the_search_chord_is_the_sessions_while_the_interface_is_shut() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    let chord = UiInput::KeyPress {
        key: KeyCode::Char('P'),
        mods: Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::NONE
        },
    };
    ui.state.dashboard_open = false;
    assert_eq!(ui.handle_input(&chord), Vec::new());
    assert!(!ui.state.dashboard_open && ui.state.modal == ModalKind::None);
    ui.state.dashboard_open = true;
    let _ = ui.handle_input(&chord);
    assert_eq!(ui.state.modal, ModalKind::CommandPalette);
}

/// Writes in the clipboard's box as the page's own element has it.
fn write_in_box(ui: &mut SelkiesUi, text: &str) {
    let id = "clipboard:box".to_owned();
    let _ = ui.handle_input(&UiInput::FocusOn { id: id.clone() });
    let (caret, anchor) = (text.len(), text.len());
    let sent = ui.handle_input(&UiInput::EditField {
        id,
        text: text.to_owned(),
        caret,
        anchor,
    });
    assert_eq!(sent, Vec::new(), "nothing is sent while it is written in");
}

#[test]
fn the_clipboards_box_holds_what_the_session_has_and_sends_what_was_written_as_it_is_left() {
    let copy = |text: &str| ClipboardState {
        text: text.to_owned(),
        ..ClipboardState::default()
    };
    let focus = |ui: &mut SelkiesUi, id: &str| ui.handle_input(&UiInput::FocusOn { id: id.into() });
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 4);
        ui.state.device.browser = true;
        ui.state.take_copy(copy("one\ntwo"));
        ui.rebuild();
        let _ = focus(&mut ui, "clipboard:box");
        let field = ui.field().expect("written in");
        assert_eq!((field.text.as_str(), field.fixed), ("one\ntwo", false));
        let left = focus(&mut ui, "set:clipboard_send");
        assert_eq!(left, Vec::new(), "{look}: left as it was");

        write_in_box(&mut ui, "one\ntwo and more");
        let left = focus(&mut ui, "set:clipboard_send");
        let sent = |text: &str| vec![UiCommand::SetClipboardText(text.to_owned())];
        assert_eq!(left, sent("one\ntwo and more"), "{look}");
        assert_eq!(focus(&mut ui, "clipboard:box"), Vec::new(), "{look}: once");

        // The page shuts the interface without an input of its own.
        write_in_box(&mut ui, "shut over");
        ui.toggle_beside();
        let left: Vec<_> = ui.take_written_copy().into_iter().collect();
        assert_eq!(left, sent("shut over"), "{look}");

        // A copy made in the session takes the place of what was being written.
        ui.toggle_beside();
        write_in_box(&mut ui, "stale");
        ui.state.take_copy(copy("newer"));
        ui.rebuild();
        assert_eq!(ui.field().map(|f| f.text).as_deref(), Some("newer"));
        assert_eq!(focus(&mut ui, "set:clipboard_send"), Vec::new(), "{look}");

        // A part of a longer text is there to be read, and would take the whole one's place.
        ui.state.take_copy(ClipboardState {
            truncated: true,
            ..copy("the start of")
        });
        write_in_box(&mut ui, "the start of it");
        assert!(ui.field().is_some_and(|f| f.fixed), "{look}");
        assert_eq!(focus(&mut ui, "set:clipboard_send"), Vec::new(), "{look}");
    }
}

#[test]
fn a_picture_sent_to_the_clipboard_is_shown_under_what_takes_it_away() {
    let tool = |id: &str| PageTool {
        card: "clipboard".to_owned(),
        id: id.to_owned(),
        name: id.to_owned(),
        ..PageTool::default()
    };
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let place = format!("{look} {}", preset.as_str());
            let mut ui = open_at(look, preset.metrics(), 4);
            ui.state.device.browser = true;
            ui.state.page_tools = vec![tool("clipboard:picture"), tool("clipboard:clear")];
            ui.state
                .register_app_icon("\0picture", 40, 20, vec![255; 40 * 20 * 4]);
            ui.rebuild();
            let picture = ui.scene().find("clipboard:sent").expect("shown").rect;
            let ratio = picture[2] / picture[3];
            assert!((ratio - 2.0).abs() < 0.01, "{place}: {picture:?}");
            let away = ui.scene().find("tool:clipboard:clear").expect("offered");
            assert!(picture[1] >= away.rect[1] + away.rect[3], "{place}");
            assert!(ui.words().said.iter().any(|w| w.id == "clipboard:sent"));
            ui.state.page_tools.pop();
            ui.rebuild();
            assert!(ui.scene().find("clipboard:sent").is_none(), "{place}");
        }
    }
}

#[test]
fn a_text_written_in_the_clipboards_box_is_sent_whole() {
    let off = |ui: &SelkiesUi| ui.scene().find("clipboard:send").map(|b| b.node.disabled);
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let place = format!("{look} {}", preset.as_str());
            let mut ui = open_at(look, preset.metrics(), 4);
            assert_eq!(off(&ui), None, "{place}: a program shares the device's own");
            ui.state.device.browser = true;
            ui.rebuild();
            assert_eq!(off(&ui), Some(true), "{place}");
            let text = "one\n\ttwo\nand a third that is longer than any phone is wide, by far\n";
            write_in_box(&mut ui, text);
            assert_eq!(off(&ui), Some(false), "{place}");
            // What scrolls is cut at the edge of its region on purpose.
            let cut = [LayoutLintKind::FocusOccluded, LayoutLintKind::TextClipped];
            let mut lints = ui.inspect().lints();
            lints.retain(|lint| !cut.contains(&lint.kind));
            assert!(lints.is_empty(), "{place}: {lints:?}");
            let sent = ui.handle_input(&UiInput::Use {
                id: "clipboard:send".to_owned(),
            });
            assert_eq!(sent, vec![UiCommand::SetClipboardText(text.to_owned())]);
        }
    }
}

#[test]
fn a_new_picture_can_be_asked_for_while_there_is_one() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 0);
        let refresh = UiInput::Use {
            id: "video:refresh".to_owned(),
        };
        for (runs, wanted) in [(true, vec![UiCommand::RefreshVideo]), (false, Vec::new())] {
            let kept = &mut ui.state.settings;
            kept.set_client_override("video_enabled", json!(runs), true);
            ui.rebuild();
            assert_eq!(ui.handle_input(&refresh), wanted, "{look}: {runs}");
        }
    }
}

#[test]
fn a_size_typed_by_hand_is_set_and_one_no_desktop_has_is_not() {
    let mut ui = open_at(
        UiShellId::Tactile,
        ViewportPreset::Desktop1080p.metrics(),
        1,
    );
    let apply = UiInput::Use {
        id: "size:apply".to_owned(),
    };
    for (width, height, there) in [
        ("1235", "801", true),
        ("0", "801", false),
        ("1235", "", false),
        ("99999", "801", false),
        ("12x5", "801", false),
    ] {
        ui.state.set_text("size:width", width);
        ui.state.set_text("size:height", height);
        ui.rebuild();
        let sent = ui.handle_input(&apply);
        let size = [set(&sent, "manual_width"), set(&sent, "manual_height")];
        let wanted = if there {
            [Some(json!(1234)), Some(json!(800))]
        } else {
            [None, None]
        };
        assert_eq!(size, wanted, "{width}x{height}");
    }
    // The size in force stands in the fields, whoever set it, until there is none.
    for (size, there) in [(Some((1920, 1080)), ["1920", "1080"]), (None, ["", ""])] {
        let _ = ui.state.set_resolution(size);
        ui.rebuild();
        assert_eq!(
            ["size:width", "size:height"].map(|id| ui.state.text(id)),
            there
        );
    }
}

#[test]
fn a_host_without_a_driver_says_so_where_its_switch_would_be() {
    let mut ui = open_at(
        UiShellId::Tactile,
        ViewportPreset::Desktop1080p.metrics(),
        3,
    );
    assert!(ui.scene().find("gamepad:unavailable").is_none());
    for key in ["gamepads_available", "webcam_available"] {
        let none = ServerSettingState {
            value: json!(false),
            ..Default::default()
        };
        ui.state.settings.set_server_setting(key, none);
    }
    ui.rebuild();
    assert!(ui.scene().find("gamepad:unavailable").is_some());
    assert!(ui.scene().find("gamepad:touch_toggle").is_none());
    ui.state.active_tab = 0;
    ui.rebuild();
    assert!(ui.scene().find("stream:gamepad").is_none());
    let webcam = &ui.scene().find("stream:webcam").expect("the webcam").node;
    assert!(webcam.disabled && !webcam.hint.is_empty());
}

#[test]
fn a_stream_of_the_pages_own_stands_among_the_streams() {
    for look in LOOKS {
        let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
        let id = "stream:midi";
        ui.state.page_tools = vec![PageTool {
            card: "streams".to_owned(),
            id: id.to_owned(),
            name: "MIDI".to_owned(),
            on: Some(true),
            own: false,
        }];
        ui.rebuild();
        let chip = &ui.scene().find("tool:stream:midi").expect("the chip").node;
        assert!(matches!(chip.what, What::Chip { on: true, .. }), "{look}");
        let used = press(&mut ui, "tool:stream:midi");
        assert_eq!(used, vec![UiCommand::PageTool(id.to_owned())], "{look}");
        ui.state.snapshot.role = SessionRole::Viewer;
        ui.rebuild();
        assert!(ui.scene().find("tool:stream:midi").is_none(), "{look}");
    }
}

#[test]
fn a_catalog_from_elsewhere_says_from_where() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    let _ = press(&mut ui, "apps:open");
    assert!(ui.scene().find("apps:from").is_none());
    ui.state.apps.catalog_host = "apps.example".to_owned();
    ui.rebuild();
    let from = &ui.scene().find("apps:from").expect("the host").node;
    assert!(from.name.contains("apps.example"), "{}", from.name);
}

#[test]
fn a_job_half_done_says_so() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    let _ = press(&mut ui, "apps:open");
    ui.state.apps.entries = vec![AppEntry {
        name: "editor".to_owned(),
        ..Default::default()
    }];
    ui.state.apps.jobs = vec![AppJobInfo {
        app: "editor".to_owned(),
        state: "running".to_owned(),
        phase: Some("downloading".to_owned()),
        progress: Some(0.5),
        ..Default::default()
    }];
    ui.state.apps.selected_app = Some("editor".to_owned());
    ui.rebuild();
    let node = &ui.scene().find("job:progress").expect("the meter").node;
    let What::Meter { at, value } = &node.what else {
        panic!("{:?}", node.what);
    };
    assert_eq!((*at, value.as_str()), (0.5, "50%"));
    assert_eq!(node.name, "downloading 50%");
}

#[test]
fn every_word_on_the_screen_is_in_the_dictionary() {
    for look in LOOKS {
        for view in 0..View::ALL.len() {
            let ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), view);
            for item in ui.scene().items() {
                for words in [&item.node.name, &item.node.hint] {
                    // A key that has no string shows as itself.
                    let is_key = words.contains('.')
                        && !words.contains([' ', '/'])
                        && words.starts_with(char::is_lowercase);
                    assert!(!is_key, "{look}: no string for {words}");
                }
            }
        }
    }
}

#[test]
fn a_screen_reader_is_told_the_name_of_all_that_can_be_used() {
    for look in LOOKS {
        for view in 0..View::ALL.len() {
            let ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), view);
            let said = ui.words().said;
            for node in &said {
                let told = !node.usable || !node.name.trim().is_empty();
                assert!(told, "{look} view {view}: {} has no name", node.id);
            }
            for item in ui.scene().open().filter(|item| item.node.is_control()) {
                let id = &item.node.id;
                assert!(
                    said.iter().any(|node| node.id == *id),
                    "{look}: {id} is not told of"
                );
            }
        }
    }
}

#[test]
fn more_contrast_leaves_no_text_soft_and_nothing_to_see_through() {
    for look in LOOKS {
        for dark in [true, false] {
            let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
            ui.state.theme_dark = dark;
            ui.state.more_contrast = true;
            ui.rebuild();
            let place = format!("{look} dark={dark}");
            let wrong = ui.inspect().lints();
            let soft = wrong
                .iter()
                .find(|lint| lint.kind == LayoutLintKind::LowContrast);
            assert!(soft.is_none(), "{place}: {soft:?}");
            let picture = ui.draw_cpu();
            for part in &ui.scene().parts {
                if part.ground == Ground::Panel {
                    let [x, y, w, h] = part.rect;
                    let (x, y) = (x + w * 0.5, y + h - 6.0);
                    let ink = picture.pixel(x as u32, y as u32).expect("on the window");
                    assert_eq!(ink.a, 255, "{place}: {}", part.id);
                }
            }
        }
    }
}

/// An interface that asks about a certificate.
fn asked(look: UiShellId, metrics: DisplayMetrics, changed: bool) -> SelkiesUi {
    let mut ui = open(look, metrics);
    ui.state.certificate = Some(CertificateAsk {
        address: "desk.example:8443".to_owned(),
        fingerprint: format!("sha256:{}", "0a1b2c3d".repeat(8)),
        changed,
        sure: false,
    });
    ui.rebuild();
    ui
}

#[test]
fn an_address_longer_than_a_line_is_asked_about_to_its_end() {
    // Whose host it is stands at the end of its name, which a line that is cut hides.
    let label = "desk-0a1b2c3d".repeat(4);
    let host = format!("desk.example.{label}.{label}.{label}.{label}.evil.test");
    let address = format!("https://{host}:8443/");
    for preset in ViewportPreset::ALL {
        for scale in [1.0, 2.0] {
            let mut ui = open(UiShellId::Aura, preset.metrics());
            ui.state.text_scale = scale;
            ui.state.link = Some(LinkAsk {
                address: address.clone(),
                signs_in: false,
                starts: None,
                opens: None,
                ..LinkAsk::default()
            });
            ui.rebuild();
            let place = format!("{} at {scale}", preset.as_str());
            let [_, _, width, height] = ui.scene().find("link:address").expect("it").rect;
            let look = Look::new(&ui.state, &ui.metrics);
            let (face, size) = Flow::new(&look).prose(Prose::Heading);
            let shown = lines(face, size, &address, width, Prose::Heading.lines());
            assert_eq!(shown.concat(), address, "{place}");
            assert!(height + 1.0 >= shown.len() as f32 * size, "{place}");
        }
    }
}

#[test]
fn a_servers_words_for_a_setting_have_an_end() {
    let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop720p.metrics());
    let words = (0..50_000).map(|n| json!(format!("coder{n}"))).collect();
    let held = ServerSettingState {
        value: json!("coder0"),
        allowed: Some(words),
        ..Default::default()
    };
    ui.state.settings.set_server_setting("encoder", held);
    assert_eq!(ui.state.choices("encoder").len(), 64);
}

#[test]
fn a_question_takes_the_place_of_an_open_list() {
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop720p.metrics());
    ui.state.modal = ModalKind::Apps;
    ui.rebuild();
    let _ = press(&mut ui, "list:apps");
    assert_eq!(ui.state.open_list, "list:apps");
    ui.state.certificate = asked(UiShellId::Tactile, ui.metrics, true)
        .state
        .certificate;
    ui.rebuild();
    assert_eq!(ui.focused_id.as_deref(), Some("certificate:cancel"));
    assert_eq!(answers(&key(&mut ui, KeyCode::Escape)), [json!("cancel")]);
}

/// The answers to the question among the commands.
fn answers(commands: &[UiCommand]) -> Vec<Value> {
    set(commands, "certificate").into_iter().collect()
}

#[test]
fn a_certificate_is_asked_about_whole_on_every_device_and_refused_by_default() {
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            for changed in [false, true] {
                let place = format!("{look} {} changed={changed}", preset.as_str());
                let mut ui = asked(look, preset.metrics(), changed);
                let shown: String = (0..4)
                    .filter_map(|line| ui.scene().find(&format!("certificate:line:{line}")))
                    .map(|item| item.node.name.replace(':', ""))
                    .collect();
                assert_eq!(shown, "0A1B2C3D".repeat(8), "{place}");
                let cut = [LayoutLintKind::FocusOccluded];
                let found = ui.inspect().lints();
                let found = found.iter().find(|lint| !cut.contains(&lint.kind));
                assert!(found.is_none(), "{place}: {found:?}");

                assert_eq!(
                    ui.focused_id.as_deref(),
                    Some("certificate:cancel"),
                    "{place}"
                );
                for refuse in [KeyCode::Enter, KeyCode::Space, KeyCode::Escape] {
                    assert_eq!(answers(&key(&mut ui, refuse)), [json!("cancel")], "{place}");
                }
                assert_eq!(answers(&press(&mut ui, "modal:close")), [json!("cancel")]);
                // What is under it can neither be pressed nor reached.
                let under = ui
                    .scene()
                    .open()
                    .find(|item| item.node.id.starts_with("tab:"));
                assert!(under.is_none(), "{place}");
            }
        }
    }
}

#[test]
fn a_link_is_asked_about_whole_on_every_device_and_left_by_default() {
    let answers =
        |commands: &[UiCommand]| -> Vec<Value> { set(commands, "link").into_iter().collect() };
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let place = format!("{look} {}", preset.as_str());
            let mut ui = open(look, preset.metrics());
            ui.state.link = Some(LinkAsk {
                address: "https://desk.example:8443/seat".to_owned(),
                signs_in: true,
                starts: Some("firefox".to_owned()),
                opens: Some("https://page.example/".to_owned()),
                ..LinkAsk::default()
            });
            ui.rebuild();
            for (id, says) in [
                ("link:address", "https://desk.example:8443/seat"),
                ("link:app", "firefox"),
                ("link:opens", "https://page.example/"),
            ] {
                let shown = ui.scene().find(id).map(|item| item.node.name.clone());
                assert_eq!(shown.as_deref(), Some(says), "{place}");
            }
            let cut = [LayoutLintKind::FocusOccluded];
            let found = ui.inspect().lints();
            let found = found.iter().find(|lint| !cut.contains(&lint.kind));
            assert!(found.is_none(), "{place}: {found:?}");

            assert_eq!(ui.focused_id.as_deref(), Some("link:cancel"), "{place}");
            for refuse in [KeyCode::Enter, KeyCode::Space, KeyCode::Escape] {
                assert_eq!(answers(&key(&mut ui, refuse)), [json!("cancel")], "{place}");
            }
            assert_eq!(answers(&press(&mut ui, "modal:close")), [json!("cancel")]);
            assert_eq!(answers(&press(&mut ui, "link:open")), [json!("open")]);
        }
    }
}

#[test]
fn a_home_folder_is_neither_deleted_nor_shared_by_default() {
    let answers =
        |commands: &[UiCommand]| -> Vec<Value> { set(commands, "home_ask").into_iter().collect() };
    let home = "a-home-folder-with-quite-a-long-name_2".to_owned();
    let delete = HomeAsk::Delete { home: home.clone() };
    let shared = HomeAsk::InUse {
        home: home.clone(),
        app: "LibreOffice Calc".to_owned(),
    };
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            for (asked, words) in [(&delete, &["delete"][..]), (&shared, &["launch", "open"])] {
                let place = format!("{look} {} {asked:?}", preset.as_str());
                let mut ui = open(look, preset.metrics());
                ui.state.home_ask = Some(asked.clone());
                ui.rebuild();
                let shown = ui.scene().find("home_ask:name");
                let shown = shown.map(|item| item.node.name.clone());
                assert_eq!(shown.as_ref(), Some(&home), "{place}");
                let cut = [LayoutLintKind::FocusOccluded];
                let found = ui.inspect().lints();
                let found = found.iter().find(|lint| !cut.contains(&lint.kind));
                assert!(found.is_none(), "{place}: {found:?}");

                assert_eq!(ui.focused_id.as_deref(), Some("home_ask:cancel"), "{place}");
                for leave in [KeyCode::Enter, KeyCode::Space, KeyCode::Escape] {
                    assert_eq!(answers(&key(&mut ui, leave)), [json!("cancel")], "{place}");
                }
                assert_eq!(answers(&press(&mut ui, "modal:close")), [json!("cancel")]);
                for word in words {
                    let id = format!("home_ask:{word}");
                    assert_eq!(answers(&press(&mut ui, &id)), [json!(word)], "{place}");
                }
            }
        }
    }
}

#[test]
fn what_is_in_hand_opens_only_where_the_user_picks() {
    let opening = |name: &str, is_link| {
        Some(Opening {
            name: name.to_owned(),
            is_link,
        })
    };
    let into = |session: &str| UiCommand::HubOpenIn {
        session_id: session.to_owned(),
    };
    // Down the page on a small screen, so by name.
    let used = |ui: &mut SelkiesUi, id: &str| ui.handle_input(&UiInput::Use { id: id.to_owned() });
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let place = format!("{look} {}", preset.as_str());
            let mut ui = SelkiesUi::demo_desktop();
            ui.state.active_shell = look;
            let _ = ui.handle_input(&UiInput::Resize(preset.metrics()));
            ui.state.hub.active_tab = HubTab::RunningSessions;
            ui.state.snapshot.status = ConnectionStatus::Disconnected;
            for (held, web, code) in [
                (None, None, None),
                (opening("https://selkies.io/a?b=c", true), Some(()), None),
                (opening("보고서 #1.odt", false), Some(()), Some(())),
            ] {
                let place = format!("{place} {held:?}");
                let workspace = ui.state.hub.sealskin.as_mut().expect("a workspace");
                workspace.opening.clone_from(&held);
                ui.rebuild();
                for (session, opens) in [("sess-ff-01", web), ("sess-code-02", code)] {
                    let id = format!("hub:open_in:{session}");
                    assert_eq!(ui.scene().find(&id).is_some(), opens.is_some(), "{place}");
                    if opens.is_some() {
                        assert_eq!(used(&mut ui, &id), [into(session)], "{place}");
                    }
                }
                let cut = [LayoutLintKind::FocusOccluded];
                let found = ui.inspect().lints();
                let found = found.iter().find(|lint| !cut.contains(&lint.kind));
                assert!(found.is_none(), "{place}: {found:?}");
                let says = ui.scene().find("opening:say").is_some();
                assert_eq!(says, held.is_some(), "{place}");
                if says {
                    let left = used(&mut ui, "hub:open_nothing");
                    assert_eq!(left, [UiCommand::HubOpenNothing], "{place}");
                }
            }
        }
    }
}

#[test]
fn a_changed_certificate_is_trusted_only_after_a_second_step() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let mut ui = asked(UiShellId::Aura, metrics, false);
    assert_eq!(
        answers(&press(&mut ui, "certificate:trust")),
        [json!("trust")]
    );

    let mut ui = asked(UiShellId::Aura, metrics, true);
    let trust = |ui: &mut SelkiesUi| {
        let id = "certificate:trust".to_owned();
        answers(&ui.handle_input(&UiInput::Use { id }))
    };
    assert!(trust(&mut ui).is_empty(), "not at once");
    let _ = press(&mut ui, "certificate:sure");
    assert_eq!(trust(&mut ui), [json!("trust")]);
}

#[test]
fn a_window_without_a_title_bar_is_moved_and_closed_from_the_hub_under_a_dialog_too() {
    for look in LOOKS {
        for (width, height) in [(1280, 720), (640, 480), (320, 240)] {
            let metrics = DisplayMetrics {
                width,
                height,
                ..ViewportPreset::Desktop720p.metrics()
            };
            let mut ui = asked(look, metrics, false);
            ui.state.snapshot.capabilities = ClientCapabilities::desktop_native();
            ui.state.snapshot.status = ConnectionStatus::Disconnected;
            ui.rebuild();
            let header = ui.scene().parts.iter().flat_map(|part| &part.items);
            let mut header = header.filter(|item| item.node.id == "hub_header");
            let [x, y, _, height] = header.next().expect("a header").rect;
            let at = (x + 2.0, y + height / 2.0);
            let down = |ui: &mut SelkiesUi| {
                ui.handle_input(&UiInput::PointerDown {
                    x: at.0,
                    y: at.1,
                    button: MouseButton::Left,
                })
            };
            // In the smallest window the dialog has all the room.
            if width >= 640 {
                assert_eq!(down(&mut ui), [UiCommand::WindowStartDrag], "{look}");
            }
            assert!(ui.state.certificate.is_some(), "it is still asked about");

            ui.state.certificate = None;
            ui.rebuild();
            for (id, does) in [
                ("hub:win_min", UiCommand::WindowMinimize),
                ("hub:win_max", UiCommand::WindowToggleMaximize),
                ("hub:win_close", UiCommand::WindowClose),
            ] {
                let button = ui.scene().find(id).expect("a button").rect;
                assert!(button[0] >= 0.0 && button[0] + button[2] <= metrics.width as f32);
                assert_eq!(press(&mut ui, id), [does], "{look}");
            }
        }
    }
}

#[test]
fn a_control_that_is_off_says_why_as_it_is_pointed_at_or_pressed() {
    let mut seen = 0;
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let mut ui = open(look, preset.metrics());
            ui.state.snapshot.capabilities.supports_seamless = true;
            ui.state.seamless_refusal = Some("too_many_clients".to_owned());
            ui.rebuild();
            let place = format!("{look} {}", preset.as_str());
            let Some(chip) = ui.scene().find("mode:seamless") else {
                continue;
            };
            assert!(chip.node.disabled, "{place}");
            let (reason, [x, y, w, h]) = (chip.node.hint.clone(), chip.rect);
            let (x, y) = (x + w / 2.0, y + h / 2.0);
            let under = ui.scene().control_at(x, y);
            if under.is_none_or(|item| item.node.id != "mode:seamless") {
                continue; // It is scrolled out of sight.
            }
            seen += 1;
            let said = |ui: &SelkiesUi| ui.scene().find("why").map(|item| item.node.name.clone());
            assert_eq!(said(&ui), None, "{place}");
            let _ = ui.handle_input(&UiInput::PointerMove { x, y });
            ui.rebuild();
            assert_eq!(said(&ui).as_ref(), Some(&reason), "{place}");
            let lints = ui.inspect().lints();
            assert!(lints.is_empty(), "{place}: {lints:?}");
            let _ = ui.handle_input(&UiInput::PointerMove { x: 1.0, y: 1.0 });
            ui.rebuild();
            assert_eq!(said(&ui), None, "{place}");
            let button = MouseButton::Left;
            let _ = ui.handle_input(&UiInput::PointerDown { x, y, button });
            ui.rebuild();
            assert_eq!(said(&ui).as_ref(), Some(&reason), "{place}");
        }
    }
    assert!(seen >= LOOKS.len() * 2, "{seen}");
}

#[test]
fn unfinished_text_stands_at_the_sessions_caret_whole_on_every_device() {
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let metrics = preset.metrics();
            let mut ui = open(look, metrics);
            ui.state.dashboard_open = false;
            let (w, h) = (metrics.width as f32, metrics.height as f32);
            for at in [[w * 0.4, h * 0.4], [w - 2.0, h - 2.0], [-50.0, 0.0]] {
                ui.state.unfinished = Some(Unfinished {
                    text: "きょうはいいてんき".to_owned(),
                    at,
                    line: 24.0,
                    told: true,
                });
                ui.rebuild();
                let parts = &ui.scene().parts;
                let part = parts.iter().find(|part| part.id == "unfinished");
                let [x, y, pw, ph] = part.expect("a box").rect;
                let place = format!("{look} {} {at:?}: {x} {y} {pw} {ph}", preset.as_str());
                assert!(
                    x >= 0.0 && y >= 0.0 && x + pw <= w && y + ph <= h,
                    "{place}"
                );
                let lints = ui.inspect().lints();
                assert!(lints.is_empty(), "{place}: {lints:?}");
            }
        }
    }
}

#[test]
fn unfinished_text_stays_at_the_caret_where_the_interface_runs_from_the_right() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let mut ui = open(LOOKS[0], metrics);
    ui.state.dashboard_open = false;
    ui.state.unfinished = Some(written());
    let mut left = |locale| {
        ui.state.locale = locale;
        ui.rebuild();
        let part = ui.scene().parts.iter().find(|part| part.id == "unfinished");
        part.expect("a box").rect[0]
    };
    assert_eq!(left(Locale::En), left(Locale::Ar));
}

fn written() -> Unfinished {
    Unfinished {
        text: "ㅎㅏㄴ".to_owned(),
        at: [300.0, 200.0],
        line: 20.0,
        told: true,
    }
}

#[test]
fn unfinished_text_is_a_picture_for_a_window_without_an_interface() {
    let ui = open(LOOKS[0], ViewportPreset::Desktop720p.metrics());
    let (small, at) = ui.draw_unfinished(&written(), (1280, 720), 1.0);
    let (large, twice) = ui.draw_unfinished(&written(), (2560, 1440), 2.0);
    // It starts beside the caret, and is as sharp as the window.
    assert!((300.0..320.0).contains(&at[0]), "{at:?}");
    assert!((at[1]..at[1] + at[3]).contains(&200.0), "{at:?}");
    for side in 0..4 {
        assert!(
            (twice[side] - at[side] * 2.0).abs() <= 3.0,
            "{at:?} {twice:?}"
        );
    }
    for (picture, place) in [(&small, at), (&large, twice)] {
        assert_eq!(
            [picture.width as f32, picture.height as f32],
            [place[2], place[3]]
        );
        let middle = picture.pixel(picture.width / 2, 2).expect("a ground");
        let differs = picture
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0].abs_diff(middle.r) > 90);
        assert!(middle.a == 255 && differs.count() > 20, "text on a ground");
    }
    // At the window's end it is whole all the same.
    let corner = Unfinished {
        at: [1279.0, 719.0],
        ..written()
    };
    let (_, [x, y, w, h]) = ui.draw_unfinished(&corner, (1280, 720), 1.0);
    assert!(x >= 0.0 && y >= 0.0 && x + w <= 1280.0 && y + h <= 720.0);
}

#[test]
fn a_notice_stands_for_its_time_however_long_the_host_sleeps() {
    let mut ui = open(LOOKS[0], ViewportPreset::Desktop720p.metrics());
    let standing = |ui: &SelkiesUi| ui.state.toasts.len();
    // It came at the end of a long sleep, which is not of its time.
    let _ = ui.tick(16, true);
    let first = ui.state.push_toast(ToastLevel::Info, "Connected", 3_000);
    let _ = ui.tick(60_000, true);
    assert_eq!((standing(&ui), ui.state.toasts[0].ttl_ms), (1, 3_000));
    for left in [2_500, 2_000, 1_500, 1_000, 500] {
        let _ = ui.tick(500, true);
        assert_eq!(ui.state.toasts[0].ttl_ms, left);
    }
    let _ = ui.tick(500, true);
    assert_eq!(standing(&ui), 0);
    // The next one is a new one.
    let second = ui.state.push_toast(ToastLevel::Info, "Connected", 3_000);
    assert_ne!(first, second, "a press on the one is none on the other");
    let _ = ui.tick(3_000, true);
    assert_eq!(standing(&ui), 1);
    let _ = ui.tick(3_000, true);
    assert_eq!(standing(&ui), 0);
}

#[test]
fn the_tracks_picture_stands_at_the_end_of_its_words_and_makes_no_card_taller() {
    let long = "A song whose name takes more than the one line there is for it in a card ";
    for look in LOOKS {
        for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
            for (title, artist, locale) in [
                ("A song", "Somebody", Locale::En),
                (long, "Somebody", Locale::En),
                ("A song", "", Locale::En),
                ("A song", "Somebody", Locale::Ar),
            ] {
                let view = View::ALL.iter().position(|view| *view == View::Session);
                let mut ui = open_at(look, preset.metrics(), view.expect("the session's view"));
                ui.state.locale = locale;
                ui.state.media_player = Some(MediaPlayerInfo {
                    state: "playing".to_owned(),
                    title: title.to_owned(),
                    artist: artist.to_owned(),
                    ..MediaPlayerInfo::default()
                });
                ui.rebuild();
                let card = |ui: &SelkiesUi| {
                    let id = if look == UiShellId::Classic {
                        "section:media"
                    } else {
                        "card:media"
                    };
                    ui.scene().find(id).expect("card").rect
                };
                let without = card(&ui);
                let known = ui.inspect().lints().len();
                for size in [[2, 2], [4, 2], [1, 3]] {
                    let [w, h] = size;
                    ui.state.set_cover(w, h, vec![200; (w * h * 4) as usize]);
                    ui.rebuild();
                    let at = format!("{look} {preset:?} {title:?} {artist:?} {locale:?} {size:?}");
                    assert_eq!(card(&ui), without, "{at}");
                    let find = |id: &str| ui.scene().find(id).map(|item| item.rect);
                    let cover = find("media:cover").expect("the picture");
                    let title = find("media:title").expect("the title");
                    let last = find("media:by").unwrap_or(title);
                    let near = |a: f32, b: f32| (a - b).abs() < 0.1;
                    if look == UiShellId::Classic {
                        assert!(
                            near(cover[1], title[1]),
                            "{at}: it begins with the track's title"
                        );
                    } else {
                        assert!(cover[1] < title[1], "{at}: it begins with the card's name");
                    }
                    assert!(
                        near(cover[1] + cover[3], last[1] + last[3]),
                        "{at}: it ends with the last of the words"
                    );
                    let sides = [
                        cover[0] - without[0],
                        without[0] + without[2] - cover[0] - cover[2],
                    ];
                    let (far, near_side, apart) = if locale.is_rtl() {
                        (sides[1], sides[0], cover[0] + cover[2] < title[0])
                    } else {
                        (sides[0], sides[1], title[0] + title[2] < cover[0])
                    };
                    assert!(apart, "{at}: nothing is written on it");
                    assert!(far > near_side && near_side > -0.1, "{at}: {sides:?}");
                    let lints = ui.inspect().lints();
                    assert_eq!(lints.len(), known, "{at}: {lints:?}");
                }
            }
        }
    }
}

/// The hub on a computer, as it is before there is any session.
fn hub_of(look: UiShellId, metrics: DisplayMetrics) -> SelkiesUi {
    let mut ui = SelkiesUi::demo_desktop();
    ui.state.active_shell = look;
    ui.state.dashboard_open = false;
    ui.state.snapshot.input_ownership = InputOwnership::Hub;
    ui.state.snapshot.capabilities = ClientCapabilities::desktop_native();
    ui.state.snapshot.status = ConnectionStatus::Disconnected;
    let _ = ui.handle_input(&UiInput::Resize(metrics));
    ui.state.hub.active_tab = HubTab::DirectHosts;
    ui.rebuild();
    ui
}

/// Presses the middle of the control with this id by the pointer.
fn click(ui: &mut SelkiesUi, id: &str) {
    let item = ui.scene().find(id).unwrap_or_else(|| panic!("{id}"));
    let [x, y, w, h] = item.rect;
    let (x, y) = (x + w * 0.5, y + h * 0.5);
    let button = LEFT;
    let _ = ui.handle_input(&UiInput::PointerDown { x, y, button });
    let _ = ui.handle_input(&UiInput::PointerUp { x, y, button });
}

#[test]
fn whoever_adds_a_host_writes_its_address_at_once() {
    let metrics = ViewportPreset::Desktop720p.metrics();
    for look in LOOKS {
        let mut ui = hub_of(look, metrics);
        click(&mut ui, "hub:tab:3");
        assert_eq!(ui.state.hub.active_tab, HubTab::PairConnect);
        let _ = ui.handle_input(&UiInput::TextInput("desk.example".to_owned()));
        assert_eq!(ui.state.text("host:url"), "desk.example", "{look}");
        // Another press on the same tab leaves another field alone.
        click(&mut ui, "host:name");
        click(&mut ui, "hub:tab:3");
        assert_ne!(
            ui.field().map(|field| field.id),
            Some("host:url".to_owned())
        );

        let touch = DisplayMetrics {
            touch: true,
            ..metrics
        };
        let mut ui = hub_of(look, touch);
        click(&mut ui, "hub:tab:3");
        assert_eq!(ui.state.hub.active_tab, HubTab::PairConnect);
        assert!(ui.field().is_none(), "no keyboard jumps up");
    }
}

#[test]
fn the_buttons_of_a_gamepad_are_named_while_one_moves_the_interface() {
    let metrics = ViewportPreset::Desktop1080p.metrics();
    let named = |ui: &SelkiesUi| {
        let mut items = ui.scene().items();
        items.any(|item| matches!(item.node.what, What::Prompt(_)))
    };
    for look in LOOKS {
        for mut ui in [hub_of(look, metrics), open(look, metrics)] {
            assert!(!named(&ui), "{look}: no gamepad was touched");
            let _ = ui.handle_input(&UiInput::PadPress(PadButton::Down));
            let hub = ui.state.is_in_hub();
            assert_eq!(
                named(&ui),
                hub || look == UiShellId::Pulse,
                "{look} hub={hub}"
            );
            assert!(ui.inspect().lints().is_empty());
            let _ = ui.handle_input(&UiInput::KeyPress {
                key: KeyCode::Tab,
                mods: Modifiers::default(),
            });
            assert!(!named(&ui), "{look}: a key moves it now");
            assert!(ui.inspect().lints().is_empty());
        }
    }
}

#[test]
fn a_phone_has_the_keys_it_lacks_where_the_interface_opens() {
    let hold = PageTool {
        card: "keys".to_owned(),
        id: "hold:ControlLeft".to_owned(),
        name: "Ctrl".to_owned(),
        on: Some(false),
        own: false,
    };
    let phone = ViewportPreset::MobilePortrait.metrics();
    let there = |ui: &SelkiesUi| {
        let keys = ui.scene().items();
        keys.filter(|item| item.node.id == "tool:hold:ControlLeft")
            .count()
    };
    for look in LOOKS {
        let mut ui = open(look, phone);
        ui.state.drawer_open = false;
        ui.state.page_tools = vec![hold.clone()];
        ui.rebuild();
        assert_eq!(there(&ui), 1, "{look}");
        ui.state.snapshot.role = SessionRole::Viewer;
        ui.rebuild();
        assert_eq!(there(&ui), 0, "{look}: a viewer types nothing");
        ui.state.snapshot.viewer_grants.input = true;
        ui.rebuild();
        assert_eq!(there(&ui), 1, "{look}: one who was given the keyboard does");
        for view in 0..View::ALL.len() {
            let mut ui = open_at(look, phone, view);
            ui.state.page_tools = vec![hold.clone()];
            ui.rebuild();
            assert!(there(&ui) < 2, "{look}: once on the screen");
            assert!(ui.inspect().lints().is_empty(), "{look} {view}");
        }
    }
}

#[test]
fn the_programs_own_switches_are_on_the_page_of_the_hosts() {
    let sizes = [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait];
    for (look, size) in LOOKS
        .into_iter()
        .flat_map(|look| sizes.map(|size| (look, size)))
    {
        let mut ui = hub_of(look, size.metrics());
        ui.state.locale = Locale::De;
        ui.rebuild();
        let there = |ui: &SelkiesUi| ui.scene().find("tool:newer_version").is_some();
        assert!(!there(&ui), "{look}: a build without a version has none");
        let switches = [
            ("newer_version", "client.newerLabel"),
            ("menu_entry", "client.menuLabel"),
        ];
        ui.state.page_tools = Vec::from(switches.map(|(id, name)| PageTool {
            card: "newer".to_owned(),
            id: id.to_owned(),
            name: ui.state.translator().t(name).to_owned(),
            on: Some(false),
            own: false,
        }));
        for hosts in [ui.state.hub.saved_hosts.clone(), Vec::new()] {
            ui.state.hub.saved_hosts = hosts;
            ui.rebuild();
            assert!(there(&ui), "{look}");
            for (id, _) in switches {
                let what = format!("{id}:what");
                assert!(ui.scene().find(&what).is_some(), "{look}: {what}");
            }
            let lints = ui.inspect().lints();
            assert!(lints.is_empty(), "{look} {size:?}: {lints:?}");
        }
        let used = press(&mut ui, "tool:newer_version");
        let wanted = vec![UiCommand::PageTool("newer_version".to_owned())];
        assert_eq!(used, wanted, "{look}");
        for tab in [
            HubTab::PairConnect,
            HubTab::SealSkinApps,
            HubTab::RunningSessions,
        ] {
            ui.state.hub.active_tab = tab;
            ui.rebuild();
            assert!(!there(&ui), "{look}: {tab:?}");
        }
        let mut session = open(look, size.metrics());
        session.state.page_tools = ui.state.page_tools.clone();
        session.rebuild();
        assert!(!there(&session), "{look}: a session");
    }
}

#[test]
fn classic_sidebar_folds_sections_and_switches_back_to_standard_themes() {
    assert_eq!(UiShellId::ALL.last(), Some(&UiShellId::Classic));
    let mut ui = open(UiShellId::Tactile, ViewportPreset::Desktop1080p.metrics());
    assert!(ui.state.switch_shell(UiShellId::Classic));
    ui.rebuild();

    // Drawer is 280 px wide on desktop and leaves the stream to its right interactive.
    let drawer = ui
        .scene()
        .parts
        .iter()
        .find(|p| p.id == "left")
        .expect("drawer");
    assert!((drawer.rect[2] - 280.0).abs() < 1.0);
    assert_eq!(ui.hit_test(400.0, 200.0), HitResult::PassThrough);

    // Sections start collapsed, expand on header click, and collapse again.
    assert!(ui.scene().find("set:framerate").is_none());
    let _ = press(&mut ui, "section:video:head");
    assert!(ui.scene().find("set:framerate").is_some());
    assert!(ui.scene().find("list:encoder").is_some());
    assert!(ui.scene().find("list:rate_control_mode").is_some());
    // Resting sliders and handle use Pointer cursor in Classic (never Grab or EwResize).
    let slider = ui.scene().find("set:framerate").expect("slider").rect;
    let _ = ui.handle_input(&UiInput::PointerMove {
        x: slider[0] + slider[2] * 0.5,
        y: slider[1] + slider[3] * 0.5,
    });
    assert_eq!(ui.cursor_kind(), selkies_ui::runtime::CursorKind::Pointer);
    let _ = press(&mut ui, "section:video:head");
    assert!(ui.scene().find("set:framerate").is_none());

    // Hovering an enabled Classic icon tile waits for the browser-like dwell delay before showing
    // its tooltip, then clears immediately when the pointer moves away.
    let video_tile = ui.scene().find("stream:video").expect("video tile").rect;
    let _ = ui.handle_input(&UiInput::PointerMove {
        x: video_tile[0] + video_tile[2] * 0.5,
        y: video_tile[1] + video_tile[3] * 0.5,
    });
    ui.rebuild();
    assert!(
        ui.scene().find("why").is_none(),
        "enabled tooltip must not pop up instantly on hover"
    );
    let _ = ui.tick(300, false);
    ui.rebuild();
    assert!(ui.scene().find("why").is_none());
    assert!(ui.next_wake_ms().is_some());
    let _ = ui.tick(400, false);
    ui.rebuild();
    let tip = ui.scene().find("why").expect("hover tooltip after dwell");
    assert!(!tip.node.name.is_empty());
    assert_eq!(ui.next_wake_ms(), None);
    let _ = ui.handle_input(&UiInput::PointerMove { x: 400.0, y: 200.0 });
    ui.rebuild();
    assert!(ui.scene().find("why").is_none());

    // Screen settings puts Add Screen first and Audio omits the inline codec paragraph.
    ui.state.settings.set_server_setting(
        "second_screen",
        ServerSettingState {
            value: json!(true),
            ..Default::default()
        },
    );
    ui.rebuild();
    let _ = press(&mut ui, "section:screen:head");
    let add_rect = ui
        .scene()
        .find("display2:open_picker")
        .expect("add screen")
        .rect;
    let res_rect = ui
        .scene()
        .find("list:resolution")
        .expect("resolution preset")
        .rect;
    assert!(add_rect[1] < res_rect[1], "Add Screen belongs at the top");
    let _ = press(&mut ui, "section:screen:head");

    let _ = press(&mut ui, "section:audio:head");
    assert!(ui.scene().find("audio_codec:says").is_none());
    let _ = press(&mut ui, "section:audio:head");

    // Stats section includes the top-right Copy button and toggles the pass-through strip.
    let _ = press(&mut ui, "section:stats:head");
    assert!(ui.scene().find("stats:copy").is_some());
    let _ = press(&mut ui, "classic:stats_strip");
    ui.rebuild();
    let strip = ui
        .scene()
        .parts
        .iter()
        .find(|p| p.id == "stats_overlay")
        .expect("stream strip");
    assert_eq!(
        ui.hit_test(strip.rect[0] + strip.rect[2] * 0.5, strip.rect[1] + 10.0),
        HitResult::PassThrough
    );
    let _ = press(&mut ui, "classic:stats_strip");
    let _ = press(&mut ui, "section:stats:head");

    // Apps row opens the Apps dialog with horizontal category tabs (not a dropdown).
    ui.state.apps.entries = vec![
        selkies_ui::state::AppEntry {
            name: "firefox".to_owned(),
            full_name: "Firefox".to_owned(),
            category: "WebBrowser".to_owned(),
            description: "Web browser".to_owned(),
            installed: true,
            ..Default::default()
        },
        selkies_ui::state::AppEntry {
            name: "vlc".to_owned(),
            full_name: "VLC".to_owned(),
            category: "AudioVideo".to_owned(),
            description: "Media player".to_owned(),
            ..Default::default()
        },
    ];
    let _ = press(&mut ui, "apps:open");
    assert_eq!(ui.state.modal, ModalKind::Apps);
    assert!(ui.scene().find("list:apps").is_none());
    assert!(ui.scene().find("apps:cat:WebBrowser").is_some());
    assert!(ui.scene().find("apps:cat:AudioVideo").is_some());
    assert!(ui.scene().find("apps:cat:__all").is_some());
    let _ = press(&mut ui, "modal:close");
    assert_eq!(ui.state.modal, ModalKind::None);

    // Header menu opens with translucency, theme toggle, and the standard-theme switcher.
    let _ = press(&mut ui, "classic:menu");
    assert!(ui.scene().find("classic:exit").is_some());
    assert!(ui.scene().find("classic:translucency").is_some());
    assert!(ui.scene().find("theme:toggle").is_some());

    // Clicking the layout switch button returns to the previous standard theme (Tactile).
    let out = press(&mut ui, "classic:exit");
    assert_eq!(ui.state.active_shell, UiShellId::Tactile);
    assert_eq!(out, vec![UiCommand::SwitchShell(UiShellId::Tactile)]);
}

#[test]
fn classic_ipad_touch_handle_escapes_edge_zone_and_files_dialog_keeps_height() {
    // iPadOS WebKit touch viewport: pill must have a 48x60 slop area shifted inward past the
    // left-edge gesture zone and report Grab on touch probe so drag gestures work.
    let ipad = DisplayMetrics {
        width: 1024,
        height: 768,
        scale: 2.0,
        insets: [0.0; 4],
        touch: true,
        dark_mode: true,
    };
    let mut ui = open(UiShellId::Classic, ipad);
    let _ = press(&mut ui, "close_dashboard");
    let _ = ui.tick(16, false);
    ui.rebuild();
    let handle = ui.scene().find("activator").expect("touch handle").rect;
    assert!(handle[2] >= 48.0, "touch handle slop width: {handle:?}");
    assert!(handle[3] >= 60.0, "touch handle slop height: {handle:?}");
    let center_x = handle[0] + handle[2] * 0.5;
    assert!(
        center_x >= 20.0,
        "pill center must shift inward: {center_x}"
    );
    let mid_y = handle[1] + handle[3] * 0.5;
    let _ = ui.handle_input(&UiInput::PointerMove { x: 32.0, y: mid_y });
    assert_eq!(ui.cursor_kind(), selkies_ui::runtime::CursorKind::Grab);
    // Hovering an enabled control on touch never spawns a hover tooltip.
    ui.rebuild();
    assert!(ui.scene().find("why").is_none());
    let _ = ui.handle_input(&UiInput::TouchTap { x: 32.0, y: mid_y });
    assert!(
        ui.state.dashboard_open,
        "inward tap must open Classic drawer"
    );
    assert!(ui.inspect().lints().is_empty());

    // Empty Files dialog must preserve a full spacious file-list window height rather than
    // collapsing down around the empty-folder notice, and stay usable on narrow desktop widths.
    let mut desktop = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    desktop.state.modal = ModalKind::Files;
    desktop.state.files.loading = false;
    desktop.state.files.entries.clear();
    desktop.rebuild();
    let dialog = desktop
        .scene()
        .parts
        .iter()
        .find(|p| p.id == "dialog")
        .expect("files dialog");
    assert!(
        dialog.rect[3] >= 500.0,
        "empty files dialog should keep spacious window height, got {}",
        dialog.rect[3]
    );
    assert!(desktop.inspect().lints().is_empty());

    let narrow_desktop = DisplayMetrics {
        width: 480,
        height: 700,
        scale: 1.0,
        insets: [0.0; 4],
        touch: false,
        dark_mode: true,
    };
    let _ = desktop.handle_input(&UiInput::Resize(narrow_desktop));
    desktop.rebuild();
    let search_w = desktop
        .scene()
        .find("files:find")
        .expect("files search")
        .rect[2];
    assert!(
        search_w >= 80.0,
        "files search must not collapse on narrow desktop: {search_w}"
    );
}

#[test]
fn classic_gpu_springs_settle_to_zero_poll_idle_and_respect_roles_and_rtl() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    // GPU mode animates accordion expansion and settles back to zero-poll idle.
    let _ = ui.tick(16, true);
    let _ = press(&mut ui, "section:video:head");
    assert!(ui.tick(16, true), "GPU section expand should animate");
    for _ in 0..80 {
        let _ = ui.tick(16, true);
    }
    assert_eq!(ui.next_wake_ms(), None, "settled GPU UI must not poll");

    // Reduced motion snaps immediately with zero wake timer and zero follow-up frames.
    ui.set_reduced_motion(true);
    let _ = press(&mut ui, "section:video:head");
    let _ = ui.tick(16, true);
    let _ = ui.draw_gpu();
    assert!(!ui.tick(16, true));
    assert_eq!(ui.next_wake_ms(), None);

    // Closing a dialog snaps dialog_open cleanly without wasting idle GPU frames.
    ui.set_reduced_motion(false);
    let _ = press(&mut ui, "apps:open");
    let _ = ui.tick(16, true);
    let _ = press(&mut ui, "modal:close");
    let _ = ui.tick(16, true);
    assert_eq!(ui.next_wake_ms(), None);

    // A viewer has none of the controller's sections.
    ui.state.snapshot.role = SessionRole::Viewer;
    ui.rebuild();
    assert!(ui.scene().find("section:stats:head").is_none());

    // RTL Arabic Classic sidebar passes layout lints cleanly.
    ui.state.snapshot.role = SessionRole::Controller;
    ui.state.locale = Locale::Ar;
    ui.rebuild();
    assert!(ui.inspect().lints().is_empty());
}

#[test]
fn a_dialog_that_changes_its_size_comes_to_rest() {
    let rest = |ui: &mut SelkiesUi, step: u32| {
        (0..3_000 / step).any(|_| {
            let _ = ui.tick(step, true);
            ui.next_wake_ms().is_none()
        })
    };
    for look in LOOKS {
        // The frames of screens from 60 to 500 Hz.
        for step in [2, 4, 7, 16] {
            let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
            ui.state.toasts.clear();
            ui.state.apps.entries = vec![AppEntry {
                name: "vlc".to_owned(),
                ..Default::default()
            }];
            ui.state.modal = ModalKind::Apps;
            assert!(rest(&mut ui, step), "{look} {step} ms: the apps");
            ui.state.apps.selected_app = Some("vlc".to_owned());
            assert!(rest(&mut ui, step), "{look} {step} ms: one of them");
            ui.state.apps.selected_app = None;
            assert!(rest(&mut ui, step), "{look} {step} ms: the apps again");
            let _ = ui.handle_input(&UiInput::Resize(ViewportPreset::Tablet1024.metrics()));
            assert!(rest(&mut ui, step), "{look} {step} ms: a smaller window");
        }
    }
}

#[test]
fn a_page_reads_its_diagnostics_whole_before_it_passes_them_on() {
    for look in LOOKS {
        for preset in ViewportPreset::ALL {
            let place = format!("{look} {}", preset.as_str());
            let mut ui = open(look, preset.metrics());
            ui.state.device.browser = true;
            ui.state.diagnostics_text = "of an earlier look".to_owned();
            let asked = selkies_ui::act::named("modal:diagnostics", [0.0; 4], &mut ui.state);
            assert_eq!(asked, [UiCommand::Diagnostics("collect".to_owned())]);
            ui.rebuild();
            let copy = |ui: &SelkiesUi| ui.scene().find("diagnostics:copy").expect("it").clone();
            assert!(copy(&ui).node.disabled, "{place}: nothing is there to copy");
            assert!(ui.scene().find("diagnostics:coming").is_some(), "{place}");
            let agent = "Mozilla/5.0 (X11; Linux x86_64) ".repeat(12);
            ui.state.diagnostics_text = format!("{{\n  \"user_agent\": \"{agent}\"\n}}");
            ui.rebuild();
            assert!(!copy(&ui).node.disabled, "{place}");
            assert!(ui.scene().find("diagnostics:coming").is_none(), "{place}");
            let high = |ui: &SelkiesUi| ui.scene().find("diagnostics:text").expect("it").rect[3];
            let long = high(&ui);
            ui.state.diagnostics_text = "{\n}\n{".to_owned();
            ui.rebuild();
            assert!(long > 1.5 * high(&ui), "{place}: a long line is whole");
        }
    }
}

#[test]
fn the_handle_says_whether_the_interface_is_open() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    for shown in [true, false] {
        ui.state.dashboard_open = shown;
        ui.rebuild();
        let said = ui.words().said;
        let handle = said.iter().find(|node| node.id == "activator");
        assert_eq!(handle.expect("the handle").on, Some(shown));
    }
}

#[test]
fn the_marks_of_classics_strip_are_not_read_out_as_letters() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    ui.state.stats_overlay.mode = StatsOverlayMode::CompactStrip;
    ui.rebuild();
    assert!(ui.scene().find("classic:strip_marks").is_some());
    let said = ui.words().said;
    assert!(said.iter().any(|node| node.id == "cstrip:fps"));
    assert!(!said.iter().any(|node| node.id == "classic:strip_marks"));
}

#[test]
fn a_window_too_narrow_for_what_is_in_it_is_drawn_all_the_same() {
    let narrow = |width, height, insets| DisplayMetrics {
        width,
        height,
        scale: 1.0,
        insets,
        touch: false,
        dark_mode: true,
    };
    for look in LOOKS {
        // The first view has sliders in every look, and here they are in sight.
        for width in [40, 41, 44, 52, 63] {
            let mut ui = open_at(look, narrow(width, 4_000, [0.0; 4]), 0);
            ui.state.text_scale = 2.0;
            ui.mark_dirty();
            let _ = ui.draw_cpu();
        }
    }
    // A cutout's inset is no whole number, and a tip as wide as the room beside it rounds past it.
    for width in 100..600 {
        let mut ui = open(
            UiShellId::Classic,
            narrow(width, 480, [59.0, 0.3, 34.0, 47.7]),
        );
        ui.state.text_scale = 2.0;
        ui.state.modal = ModalKind::Files;
        ui.rebuild();
        ui.state.asked_why = Some("files:up".to_owned());
        ui.mark_dirty();
        ui.rebuild();
        assert!(ui.scene().find("why").is_some(), "{width}");
    }
}

/// The place of every control that is in sight, by its id.
fn widths(ui: &SelkiesUi) -> Vec<(String, f32, f32)> {
    let items = ui.scene().items().filter(|item| item.node.is_control());
    items
        .map(|item| (item.node.id.clone(), item.rect[0], item.rect[2]))
        .collect()
}

#[test]
fn nothing_changes_its_width_as_what_it_is_in_begins_to_scroll() {
    let window = |height| DisplayMetrics {
        height,
        ..ViewportPreset::Desktop1080p.metrics()
    };
    for look in LOOKS {
        for view in 0..View::ALL.len() {
            // All of it at once, and then a window in which it scrolls.
            let whole = widths(&open_at(look, window(6_000), view));
            let part = widths(&open_at(look, window(420), view));
            for (id, left, wide) in &part {
                let held = whole.iter().find(|(other, ..)| other == id);
                let same = held
                    .is_some_and(|(_, x, w)| (x - left).abs() < 0.01 && (w - wide).abs() < 0.01);
                assert!(
                    same,
                    "{look}, view {view}: {id} {left} {wide}, was {held:?}"
                );
            }
        }
    }
}

#[test]
fn the_bar_of_what_scrolls_lies_beside_the_controls() {
    for look in LOOKS {
        for preset in [ViewportPreset::Desktop720p, ViewportPreset::MobilePortrait] {
            let ui = open_at(look, preset.metrics(), 0);
            for part in &ui.scene().parts {
                for area in &part.areas {
                    // Where `draw_scrollbar` has it.
                    let bar = area.view[0] + area.view[2] - 7.5;
                    let under = part
                        .items
                        .iter()
                        .filter(|item| item.clip == Some(area.view));
                    for item in under {
                        let end = item.rect[0] + item.rect[2];
                        assert!(end <= bar, "{look}: {} ends at {end}, {bar}", item.node.id);
                    }
                    assert!(bar + 5.0 <= part.rect[0] + part.rect[2], "{look}");
                }
            }
        }
    }
}

#[test]
fn classics_soft_keys_stand_in_one_row_with_their_words_whole() {
    let key = |id: &str, name: &str| PageTool {
        card: "keys".to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        on: id.starts_with("hold:").then_some(true),
        own: false,
    };
    for metrics in [
        ViewportPreset::Desktop1080p.metrics(),
        ViewportPreset::MobilePortrait.metrics(),
    ] {
        let mut ui = open(UiShellId::Classic, metrics);
        ui.state.device.touch = true;
        ui.state.page_tools = vec![
            key("hold:ControlLeft", "CTRL"),
            key("hold:AltLeft", "ALT"),
            key("hold:MetaLeft", "WIN"),
            key("key:Tab", "TAB"),
            key("key:Escape", "ESC"),
        ];
        ui.mark_dirty();
        ui.rebuild();
        let look = Look::new(&ui.state, &ui.metrics);
        let row: Vec<&Placed> = ui
            .scene()
            .items()
            .filter(|item| item.node.id.starts_with("tool:"))
            .collect();
        assert_eq!(row.len(), 5);
        for item in row {
            assert_eq!(
                item.rect[1],
                ui.scene().find("tool:key:Tab").unwrap().rect[1]
            );
            // As the painter insets a button without a mark.
            let room = item.rect[2] - look.px(12.0);
            let words = measure_text(Face::Bold, look.body(), &item.node.name).0;
            assert!(words <= room + 0.5, "{}: {words} in {room}", item.node.name);
        }
    }
}

#[test]
fn classics_strip_keeps_its_place_as_its_figures_change() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    ui.state.stats_overlay.mode = StatsOverlayMode::CompactStrip;
    let meter = |key: &str, value: &str| Told {
        key: key.to_owned(),
        value: value.to_owned(),
        ..Told::default()
    };
    let mut held = None;
    for (fps, kbps, rtt, cpu) in [
        (0.0, 0, 0.0, "2.3%"),
        (9.0, 900, 4.0, "11%"),
        (60.0, 12_400, 38.0, "100%"),
        (144.0, 99_900, 212.0, "7.0%"),
    ] {
        ui.state.telemetry.push(TelemetrySample {
            fps,
            video_bitrate_kbps: kbps,
            rtt_ms: rtt,
            ..TelemetrySample::default()
        });
        ui.state.told = Some(PageFigures {
            meters: vec![meter("cpu", cpu)],
            ..PageFigures::default()
        });
        ui.mark_dirty();
        ui.rebuild();
        let strip = ui.scene().items();
        let strip: Vec<[f32; 4]> = strip
            .filter(|item| item.node.id.starts_with("cstrip:"))
            .map(|item| item.rect)
            .collect();
        assert_eq!(strip.len(), 4);
        assert_eq!(*held.get_or_insert_with(|| strip.clone()), strip, "{fps}");
    }
}

#[test]
fn classics_figures_are_read_whole() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    ui.state.open_sections.insert("stats".to_owned());
    let told = |key: &str, name: &str, value: &str, detail: &str| Told {
        key: key.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        detail: detail.to_owned(),
        ..Told::default()
    };
    let why = "No hardware decoder for this stream \u{b7} H.264 \u{b7} 1920x1080";
    ui.state.told = Some(PageFigures {
        rows: vec![
            told("encoder", "", "x264 \u{b7} H.264 4:2:0", ""),
            told("capture", "", "X11 \u{b7} Readback (Framebuffer)", ""),
            told("decoder", "", "Software", why),
        ],
        tiles: vec![
            told("shown", "Frames not shown in time", "0", ""),
            told("keys", "Key frame requests", "0", ""),
        ],
        meters: Vec::new(),
    });
    ui.mark_dirty();
    let tree = ui.inspect();
    let of = |id: &str| tree.elements.iter().any(|one| one.id.starts_with(id));
    assert!(of("line:sections.stats.encoderLabel") && of("stat:shown"));
    let cut = tree.elements.iter().filter(|one| one.text_clipped);
    let cut: Vec<&str> = cut.map(|one| one.id.as_str()).collect();
    assert!(cut.is_empty(), "{cut:?}");
}

#[test]
fn the_handle_goes_with_a_pages_gaming_mode_and_comes_back_after_it() {
    for look in LOOKS {
        let mut ui = closed(look, ViewportPreset::Desktop1080p.metrics());
        ui.state.device.browser = true;
        for on in [true, false] {
            ui.state
                .settings
                .set_client_override("gaming_mode", json!(on), true);
            ui.mark_dirty();
            ui.rebuild();
            assert_eq!(ui.handle_rect().is_none(), on, "{look}");
        }
    }
}

#[test]
fn a_viewer_switches_between_the_displays_its_page_offers() {
    for look in LOOKS {
        let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
        ui.state.snapshot.role = SessionRole::Viewer;
        ui.state.drawer_open = true;
        ui.state.page_tools = [("primary", true), ("display2", false)]
            .map(|(id, on)| PageTool {
                card: "displays".to_owned(),
                id: format!("display:{id}"),
                name: id.to_owned(),
                on: Some(on),
                own: false,
            })
            .to_vec();
        if look == UiShellId::Classic {
            ui.state.open_list = "classic:displays".to_owned();
        }
        ui.mark_dirty();
        ui.rebuild();
        let asked = press(&mut ui, "tool:display:display2");
        assert_eq!(asked, [UiCommand::PageTool("display:display2".to_owned())]);
    }
}

#[test]
fn a_browser_that_gives_no_devices_has_its_reason_said() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 2);
        assert!(ui.scene().find("audio:error").is_none());
        "Permission denied.".clone_into(&mut ui.state.audio_devices.error);
        ui.mark_dirty();
        ui.rebuild();
        assert!(ui.scene().find("audio:error").is_some(), "{look}");
    }
}

#[test]
fn the_host_is_asked_for_a_player_and_figures_where_they_are_on_the_screen() {
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    ui.state.open_sections.clear();
    ui.mark_dirty();
    ui.rebuild();
    assert!(!ui.media_panel_open() && !ui.stats_active());
    let _ = press(&mut ui, "section:media:head");
    assert!(ui.media_panel_open() && !ui.stats_active());
    let _ = press(&mut ui, "section:media:head");
    let _ = press(&mut ui, "section:stats:head");
    assert!(!ui.media_panel_open() && ui.stats_active());
    for look in LOOKS {
        assert!(open_at(look, ViewportPreset::Desktop1080p.metrics(), 4).media_panel_open());
    }
}

#[test]
fn classic_writes_every_name_whole_in_every_language() {
    let tall = DisplayMetrics {
        height: 4000,
        ..ViewportPreset::Desktop1080p.metrics()
    };
    let mut cut = Vec::new();
    for touch in [false, true] {
        for locale in Locale::ALL {
            for view in 0..View::ALL.len() {
                let mut ui = open_at(UiShellId::Classic, DisplayMetrics { touch, ..tall }, view);
                ui.state.locale = locale;
                ui.mark_dirty();
                ui.rebuild();
                for element in ui.inspect().elements {
                    if element.text_cut {
                        cut.push(format!("{locale:?} {}: {}", element.id, element.label));
                    }
                }
            }
        }
    }
    cut.sort();
    cut.dedup();
    assert!(cut.is_empty(), "{} are cut: {cut:#?}", cut.len());
}

#[test]
fn letters_have_a_pixel_of_theirs_for_each_of_the_screens() {
    // A browser's zoom gives a page scales between those of screens.
    for scale in [0.9, 1.0, 1.1, 1.5, 2.625, 3.5] {
        let mut ui = open_at(
            UiShellId::Classic,
            ViewportPreset::Desktop1080p.metrics(),
            0,
        );
        ui.metrics.scale = scale;
        ui.mark_dirty();
        let frame = ui.draw_gpu();
        let letters = frame.commands.iter().filter_map(|command| match command {
            UiCmd::Glyph { rect, .. } => Some(*rect),
            _ => None,
        });
        let letters: Vec<_> = letters.collect();
        assert!(letters.len() > 50);
        let whole = |part: f32| (part * scale - (part * scale).round()).abs() < 0.01;
        let off = letters
            .iter()
            .find(|rect| !rect.iter().all(|part| whole(*part)));
        assert!(off.is_none(), "at {scale}: {off:?}");
    }
}

#[test]
fn without_a_graphics_card_the_window_is_drawn_on_all_its_pixels() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop720p.metrics(), 0);
        let (one, two) = (ui.draw_cpu(), ui.draw_cpu_sized((2560, 1440)));
        assert_eq!((one.width, two.width, two.height), (1280, 2560, 1440));
        // It is the same picture, and finer than the other enlarged.
        let (mut far, mut finer) = (0, 0);
        for y in 0..720 {
            for x in 0..1280 {
                let own = [(0, 0), (1, 0), (0, 1), (1, 1)]
                    .map(|(dx, dy)| two.pixel(x * 2 + dx, y * 2 + dy).expect("in it"));
                finer += u32::from(own.iter().any(|part| *part != own[0]));
                let mean = own.iter().map(|part| i32::from(part.g)).sum::<i32>() / 4;
                let was = i32::from(one.pixel(x, y).expect("in it").g);
                far += u32::from((mean - was).abs() > 100);
            }
        }
        assert!(finer > 2000, "{look}: {finer}");
        assert!(far < 1280 * 720 / 100, "{look}: {far}");
    }
}

#[test]
fn a_handle_used_by_key_or_by_voice_leads_into_the_interface() {
    let handle = UiInput::Use {
        id: "activator".to_owned(),
    };
    for look in LOOKS {
        let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
        ui.state.dashboard_open = false;
        ui.rebuild();
        let _ = ui.handle_input(&handle);
        assert!(ui.state.dashboard_open, "{look}");
        assert!(
            ui.wants_keyboard_capture(),
            "{look}: what is typed now walks it"
        );
    }
    // The handle of the one look that keeps it beside its open drawer shuts it.
    let mut ui = open(UiShellId::Classic, ViewportPreset::Desktop1080p.metrics());
    let _ = ui.handle_input(&handle);
    assert!(!ui.state.dashboard_open);
}

#[test]
fn a_page_lists_the_way_to_the_interface_by_key_as_its_keyboard_has_it() {
    let mut ui = open_at(
        UiShellId::Tactile,
        ViewportPreset::Desktop1080p.metrics(),
        3,
    );
    let chord = |ui: &SelkiesUi, name: &str| {
        let line = ui
            .scene()
            .find(&format!("line:sections.shortcuts.{name}"))
            .map(|item| item.node.what.clone());
        match line {
            Some(What::Line { value, .. }) => Some(value),
            _ => None,
        }
    };
    assert_eq!(
        chord(&ui, "focusDashboard"),
        None,
        "a program has no such way"
    );
    ui.state.device.browser = true;
    ui.rebuild();
    let told = chord(&ui, "focusDashboard");
    assert_eq!(told.as_deref(), Some("Ctrl + Alt + Shift + M"));
    ui.state.device.apple = true;
    ui.state.locale = Locale::Es;
    ui.rebuild();
    let told = chord(&ui, "focusDashboard");
    assert_eq!(told.as_deref(), Some("Ctrl + Cmd + Shift + M"));
    let click = chord(&ui, "pointerLock").expect("listed");
    assert!(
        !click.ends_with("Left Click"),
        "{click}: in the user's language"
    );
}

#[test]
fn a_phone_is_told_of_the_pad_on_its_screen() {
    let mut ui = open_at(
        UiShellId::Classic,
        ViewportPreset::Desktop1080p.metrics(),
        3,
    );
    ui.state.device.browser = true;
    ui.state.live_gamepads.clear();
    let mut said = |mobile, drawn| {
        ui.state.device.mobile = mobile;
        ui.state.touch_gamepad_open = drawn;
        ui.rebuild();
        let words = ui.scene().find("pads:none").map(|t| t.node.name.clone());
        words.expect("said")
    };
    let desktop = said(false, false);
    assert_eq!(said(false, true), desktop);
    let phone = said(true, false);
    let drawn = said(true, true);
    assert!(phone != desktop && drawn != phone && drawn != desktop);
}

#[test]
fn a_session_over_another_transport_than_the_picked_one_says_why() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 0);
        let why = ui.state.translator().t("transport.fellBack").to_owned();
        let says = |ui: &SelkiesUi| ui.scene().items().any(|item| item.node.name == why);
        assert!(!says(&ui), "{look}");
        ui.state.transport_in_use = Some(TransportUse {
            picked: "webtransport".to_owned(),
            carries: "websockets".to_owned(),
            fell_back: true,
            ..TransportUse::default()
        });
        ui.mark_dirty();
        ui.rebuild();
        assert!(says(&ui), "{look}");
    }
}

#[test]
fn the_players_can_be_picked_from_before_there_is_one() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 4);
        ui.state.media_player = None;
        ui.state.media_players.clear();
        ui.mark_dirty();
        ui.rebuild();
        assert!(ui.scene().find("list:media").is_some(), "{look}");
    }
}

#[test]
fn an_encoder_the_browser_does_not_play_cannot_be_picked() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 0);
        ui.state.device.unplayable = vec!["h265enc".to_owned()];
        ui.state.device.modes.push("webtransport".to_owned());
        ui.mark_dirty();
        ui.rebuild();
        let says = |ui: &SelkiesUi, id: &str| {
            let node = &ui
                .scene()
                .find(id)
                .unwrap_or_else(|| panic!("{look}: {id}"))
                .node;
            (node.disabled, format!("{} {}", node.name, node.hint))
        };
        if look == UiShellId::Classic {
            let _ = press(&mut ui, "list:encoder");
        }
        let (off, words) = says(&ui, "set:encoder:h265enc");
        assert!(
            off && words.contains("Unsupported Browser"),
            "{look}: {words}"
        );
        assert!(!says(&ui, "set:encoder:h264enc").0, "{look}");
        if look == UiShellId::Classic {
            ui.state.open_list = "list:transport".to_owned();
            ui.mark_dirty();
            ui.rebuild();
        }
        let (off, words) = says(&ui, "set:transport:webtransport");
        assert!(!off && words.contains("experimental"), "{look}: {words}");
        // Not the one the server starts with either, where the browser has none.
        let why = "transport.noWebTransport".to_owned();
        ui.state.device.barred = [("webtransport".to_owned(), why)].into();
        let _ = ui.state.set("transport", json!("webtransport"));
        ui.mark_dirty();
        ui.rebuild();
        assert!(says(&ui, "set:transport:webtransport").0, "{look}");
    }
}

#[test]
fn a_count_is_said_in_the_form_its_language_has_for_it() {
    let said = |locale, count| Translator::new(locale).counted("files.itemCount", count);
    assert_eq!([1, 2].map(|n| said(Locale::En, n)), ["1 item", "2 items"]);
    let russian = [1, 3, 5, 11, 12, 21, 22, 111].map(|n| said(Locale::Ru, n));
    let ends = [
        "элемент",
        "элемента",
        "элементов",
        "элементов",
        "элементов",
        "элемент",
        "элемента",
        "элементов",
    ];
    for (said, end) in russian.iter().zip(ends) {
        assert_eq!(said.split(' ').next_back(), Some(end), "{said}");
    }
    let arabic = [1, 2, 3, 11, 100].map(|n| said(Locale::Ar, n));
    assert_eq!(BTreeSet::from(arabic).len(), 5);
    assert_eq!(said(Locale::Ar, 2), "عنصران");
}

#[test]
fn an_apps_job_can_be_ended_and_what_it_said_put_away() {
    for look in LOOKS {
        for (state, button, op) in [
            ("queued", "job:job_cancel", "cancel"),
            ("running", "job:job_cancel", "cancel"),
            ("done", "job:job_clear", "clear"),
            ("failed", "job:job_clear", "clear"),
        ] {
            let mut ui = open(look, ViewportPreset::Desktop1080p.metrics());
            ui.state.modal = ModalKind::Apps;
            ui.state.apps.entries = vec![AppEntry {
                name: "one".to_owned(),
                ..AppEntry::default()
            }];
            ui.state.apps.selected_app = Some("one".to_owned());
            ui.state.apps.jobs = vec![AppJobInfo {
                id: 7,
                app: "one".to_owned(),
                state: state.to_owned(),
                ..AppJobInfo::default()
            }];
            ui.mark_dirty();
            ui.rebuild();
            let asked = format!("{:?}", press(&mut ui, button));
            assert!(
                asked.contains(op) && asked.contains('7'),
                "{look} {state}: {asked}"
            );
        }
    }
}

#[test]
fn a_graph_has_the_servers_line_an_axis_and_a_reading_under_the_pointer() {
    let words = |ui: &SelkiesUi, id: &str| {
        let said = ui.words().said;
        let one = said.iter().find(|one| one.id == id);
        one.unwrap_or_else(|| panic!("{id}")).value.clone()
    };
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), 5);
        let _ = ui.state.set("framerate", json!(60));
        ui.state.telemetry = TelemetryHistory::new();
        for i in 0..600 {
            ui.state.telemetry.push(TelemetrySample {
                timestamp_ms: i * 1000,
                fps: if i < 300 { 20.0 } else { 40.0 },
                encoded_fps: Some(50.0),
                video_bitrate_kbps: 8_000,
                rtt_ms: 0.4,
                ..TelemetrySample::default()
            });
        }
        ui.mark_dirty();
        ui.rebuild();
        assert_eq!(words(&ui, "graph:fps"), "40 Client, 50 Server", "{look}");
        assert_eq!(words(&ui, "graph:bandwidth"), "8.0 Mbps", "{look}");
        assert_eq!(words(&ui, "graph:latency"), "0.4 ms", "{look}");
        let placed = ui.scene().find("graph:fps").expect("the graph");
        let What::Graph { lines, top, .. } = &placed.node.what else {
            panic!("{look}: {:?}", placed.node.what);
        };
        assert_eq!((top.0, top.1.as_str()), (60.0, "60 fps"), "{look}");
        assert!(lines.iter().all(|line| line.samples.len() == 120), "{look}");
        let [x, y, w, h] = placed.rect;
        let at = |along: f32| UiInput::PointerMove {
            x: x + w * along,
            y: y + h * 0.7,
        };
        let _ = ui.handle_input(&at(0.2));
        ui.rebuild();
        assert_eq!(words(&ui, "graph:fps"), "20 Client, 50 Server", "{look}");
        let _ = ui.handle_input(&UiInput::PointerMove { x: x + 5.0, y: 1.0 });
        ui.rebuild();
        assert_eq!(words(&ui, "graph:fps"), "40 Client, 50 Server", "{look}");
    }
}

/// The view of a room among [`View::ALL`].
fn room_view() -> usize {
    View::Room.place()
}

#[test]
fn a_line_is_written_sent_and_answered_in_every_look() {
    for look in LOOKS {
        let mut ui = open_at(look, ViewportPreset::Desktop1080p.metrics(), room_view());
        ui.state.room.as_mut().expect("a room").answers = None;
        ui.state.set_text(LINE, "hi there");
        ui.rebuild();
        ui.write_in(LINE);
        let sent = key(&mut ui, KeyCode::Enter);
        let say = |text: &str, answers: Option<&str>| {
            UiCommand::Room(RoomAsk::Say {
                text: text.to_owned(),
                answers: answers.map(str::to_owned),
            })
        };
        assert!(sent.contains(&say("hi there", None)), "{look}: {sent:?}");
        assert_eq!(ui.state.text(LINE), "", "{look}: the field is empty again");
        let id = "room:said:1".to_owned();
        ui.focused_id = Some(id);
        let none = key(&mut ui, KeyCode::Enter);
        assert!(none.is_empty(), "{look}: nothing is sent by it");
        ui.rebuild();
        assert!(ui.scene().find("room:answering").is_some(), "{look}");
        ui.state.set_text(LINE, "yes");
        ui.write_in(LINE);
        let sent = key(&mut ui, KeyCode::Enter);
        assert!(sent.contains(&say("yes", Some("1"))), "{look}: {sent:?}");
    }
}

#[test]
fn what_strangers_wrote_is_shown_as_plain_text() {
    let ui = open_at(
        UiShellId::Aura,
        ViewportPreset::Desktop1080p.metrics(),
        room_view(),
    );
    let name = &ui.scene().find("room:person:eve").expect("Eve").node.name;
    assert!(name.starts_with("<b>Eve</b>"), "{name:?}");
    assert!(
        !name.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{name:?}"
    );
}

#[test]
fn an_application_is_asked_to_open_in_a_room_from_the_hub() {
    for preset in [ViewportPreset::Desktop1080p, ViewportPreset::MobilePortrait] {
        let mut ui = hub_of(UiShellId::Aura, preset.metrics());
        ui.state.hub.active_tab = HubTab::SealSkinApps;
        ui.rebuild();
        let asked = |ui: &SelkiesUi| ui.state.hub.sealskin.as_ref().expect("one").in_room;
        assert!(!asked(&ui));
        assert!(press(&mut ui, "hub:in_room").is_empty());
        assert!(asked(&ui));
        assert!(ui.inspect().lints().is_empty(), "{preset:?}");
    }
}

#[test]
fn a_camera_is_as_large_alone_as_among_others() {
    for (look, preset) in [
        (UiShellId::Aura, ViewportPreset::Desktop1080p),
        (UiShellId::Aura, ViewportPreset::MobilePortrait),
    ] {
        let width = |online: usize| {
            let mut ui = open_at(look, preset.metrics(), room_view());
            let room = ui.state.room.as_mut().expect("a room");
            for (at, person) in room.people.iter_mut().enumerate() {
                person.camera = at < online;
            }
            ui.rebuild();
            let scene = ui.scene();
            let faces = scene
                .items()
                .filter(|item| item.node.id.starts_with("room:face:"));
            let widths: Vec<f32> = faces.map(|item| item.rect[2]).collect();
            assert_eq!(widths.len(), online, "{preset:?}");
            widths[0]
        };
        let alone = width(1);
        assert!((alone - width(2)).abs() < 0.5, "{preset:?}: {alone}");
    }
}

#[test]
fn only_the_host_hands_out_what_the_room_has() {
    let hands_out = ["room:input:", "room:pad:", "room:speaker:", "room:app:"];
    for role in [RoomRole::Host, RoomRole::Participant, RoomRole::Viewer] {
        let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
        enter_room(&mut ui, role);
        ui.state.active_tab = room_view();
        ui.state.drawer_open = true;
        ui.rebuild();
        let has = |start: &str| {
            ui.scene()
                .items()
                .any(|item| item.node.id.starts_with(start))
        };
        for start in hands_out {
            assert_eq!(has(start), role == RoomRole::Host, "{role:?} {start}");
        }
        assert_eq!(has("room:mic"), role != RoomRole::Viewer, "{role:?}");
        assert!(has(LINE), "{role:?} may write");
    }
}

#[test]
fn a_room_asks_for_a_name_before_it_is_entered() {
    let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    ui.state.link = Some(LinkAsk {
        address: "https://seal.example/room/x".to_owned(),
        room: true,
        ..LinkAsk::default()
    });
    ui.rebuild();
    let open = |ui: &SelkiesUi| ui.scene().find("link:open").expect("it").node.disabled;
    assert!(open(&ui), "nobody goes in without a name");
    assert!(
        ui.scene().find("link:says").is_some(),
        "another program asked"
    );
    ui.state.set_text(NAME, "Ann");
    ui.rebuild();
    assert!(!open(&ui));
}

#[test]
fn the_cameras_stand_over_the_stream_while_the_interface_is_closed() {
    let mut ui = open(UiShellId::Aura, ViewportPreset::Desktop1080p.metrics());
    enter_room(&mut ui, RoomRole::Participant);
    ui.state.dashboard_open = false;
    ui.rebuild();
    assert!(ui.scene().find("room:face:ann").is_some());
    assert!(
        ui.scene().find("room:face:bob").is_none(),
        "no picture came"
    );
    let top = |ui: &SelkiesUi| ui.scene().find("room:face:ann").expect("Ann").rect[1];
    let free = top(&ui);
    ui.state.room.as_mut().expect("a room").camera = true;
    ui.rebuild();
    assert!(
        top(&ui) >= 28.0 && top(&ui) > free,
        "under the window's badges"
    );
    let _ = press(&mut ui, "room:face:ann");
    assert!(ui.state.dashboard_open, "a press opens the room");
    assert_eq!(ui.state.active_tab, room_view());
    ui.state.dashboard_open = false;
    ui.state.room.as_mut().expect("a room").faces_hidden = true;
    ui.rebuild();
    assert!(ui.scene().find("room:face:ann").is_none());
    ui.state.leave_room();
    let gone = ui.state.drain_pending_hub_image_releases();
    assert_eq!(gone.len(), 2, "the pictures go with the room");
}
