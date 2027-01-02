/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Doing what a node says: the one place an [`Act`] changes the state and tells the host.

use serde_json::json;

use crate::chord::Chord;
use crate::contract::{
    ConnectionStatus, DisplayMode, InputOwnership, Rect, RoomAsk, StreamKind, UiCommand, UiShellId,
};
use crate::field::CLIPBOARD_BOX;
use crate::panels::hub::{hears, typed_host};
use crate::room::{LINE, NAME};
use crate::state::{HubTab, LaunchProgress, ModalKind, StatsOverlayMode, UiState};
use crate::tree::{Act, Node, What};

/// The switch in the settings that keeps whether a stream runs.
const fn stream_key(kind: StreamKind) -> &'static str {
    match kind {
        StreamKind::Video => "video_enabled",
        StreamKind::Audio => "audio_enabled",
        StreamKind::Microphone => "microphone_enabled",
        StreamKind::Gamepad => "gamepad_enabled",
        StreamKind::Clipboard => "clipboard_enabled",
    }
}

/// Uses `node`, placed at `rect`, and returns what the host is to do.
pub fn press(node: &Node, rect: [f32; 4], state: &mut UiState) -> Vec<UiCommand> {
    if node.disabled {
        return Vec::new();
    }
    if !matches!(node.act, Act::List(_)) {
        state.open_list.clear();
    }
    match &node.act {
        Act::None | Act::Slide(_) => Vec::new(),
        Act::Set("transport", mode) => {
            state
                .settings
                .set_client_override("transport", mode.clone(), true);
            vec![UiCommand::SetSetting {
                key: "transport".to_owned(),
                value: mode.clone(),
            }]
        }
        Act::Set(key, value) => state.set(key, value.clone()),
        Act::Flip(key) => state.flip(key),
        Act::Stream(kind, on) => {
            let key = stream_key(*kind);
            state.settings.set_client_override(key, json!(on), true);
            vec![UiCommand::ToggleStream {
                kind: *kind,
                enabled: *on,
            }]
        }
        Act::List(id) => {
            if state.open_list == *id {
                state.open_list.clear();
                state.motion.popup_open.snap(0.0);
            } else {
                state.open_list.clone_from(id);
                if state.motion.gpu_animated {
                    state.motion.popup_open.snap(0.0);
                    state.motion.popup_open.set_target(1.0);
                } else {
                    state.motion.popup_open.snap(1.0);
                }
            }
            Vec::new()
        }
        Act::Ask(question) => {
            state.asked.clone_from(question);
            Vec::new()
        }
        Act::Run(command) => {
            state.asked.clear();
            // A notice is done with once what it offers is taken.
            if let Some(id) = node
                .id
                .strip_prefix("toast:")
                .and_then(|rest| rest.split(':').next()?.parse::<u64>().ok())
            {
                state.toasts.retain(|toast| toast.id != id);
            }
            vec![command.clone()]
        }
        Act::Named(name) => named(name, rect, state),
    }
}

/// The answer that leaves the certificate the user is asked about untrusted.
pub fn refuse_certificate() -> UiCommand {
    UiCommand::SetSetting {
        key: "certificate".to_owned(),
        value: json!("cancel"),
    }
}

/// The answer that leaves the link the user is asked about unopened.
pub fn refuse_link() -> UiCommand {
    UiCommand::SetSetting {
        key: "link".to_owned(),
        value: json!("cancel"),
    }
}

/// The answer that leaves the home folder the user is asked about as it is.
pub fn leave_home() -> UiCommand {
    UiCommand::SetSetting {
        key: "home_ask".to_owned(),
        value: json!("cancel"),
    }
}

/// Moves the slider `node` to `at` of its track.
pub fn slide(node: &Node, at: f32, state: &mut UiState) -> Vec<UiCommand> {
    match &node.act {
        _ if node.disabled => Vec::new(),
        Act::Slide(key) => state.slide_to(key, at),
        Act::Named(name) => slide_player(name, at, state),
        _ => Vec::new(),
    }
}

/// Moves the slider `node` by `steps` of its arrow keys.
pub fn step(node: &Node, steps: f32, state: &mut UiState) -> Vec<UiCommand> {
    match node.what {
        What::Slider { at, step, .. } => slide(node, at + step * steps, state),
        _ => Vec::new(),
    }
}

/// Moves the slider `node` by a tenth of its way or a stop, whichever is more, as its page keys do.
pub fn leap(node: &Node, up: bool, state: &mut UiState) -> Vec<UiCommand> {
    match node.what {
        What::Slider { at, step, .. } => {
            let way = step.max(0.1);
            slide(node, at + if up { way } else { -way }, state)
        }
        _ => Vec::new(),
    }
}

/// Moves one of the media player's sliders.
fn slide_player(name: &str, at: f32, state: &mut UiState) -> Vec<UiCommand> {
    let Some(player) = state.media_player.as_mut() else {
        return Vec::new();
    };
    let at = if at.is_finite() {
        at.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (action, value) = match name {
        "slider:media_seek" if player.can_seek && player.length_secs > 0.0 => {
            player.position_secs = at * player.length_secs;
            ("seek", player.position_secs)
        }
        "slider:media_volume" => {
            player.volume = Some(at);
            ("volume", at)
        }
        _ => return Vec::new(),
    };
    vec![UiCommand::MediaControl {
        action: action.to_owned(),
        value: Some(json!(value)),
    }]
}

/// Opens the interface over the stream, or closes it with all that is open in it.
pub fn open_interface(state: &mut UiState, open: bool) -> Vec<UiCommand> {
    state.dashboard_open = open;
    if !open {
        close_all(state);
        state.activator.wake();
    }
    let owner = if open {
        InputOwnership::OsdCaptured
    } else {
        InputOwnership::Streaming
    };
    state.snapshot.input_ownership = owner;
    vec![UiCommand::SetInputOwnership(owner)]
}

/// Opens the interface on the room, whose lines are read by that.
pub fn open_room(state: &mut UiState) -> Vec<UiCommand> {
    if state.room.is_none() {
        return Vec::new();
    }
    state.active_tab = crate::panels::View::Room.place();
    if state.active_shell == UiShellId::Classic {
        state.open_sections.insert("room".to_owned());
        state.motion.set_section_target("room", true);
    }
    open_interface(state, true)
}

/// Uses one of the controls of the room.
fn in_room(name: &str, state: &mut UiState) -> Vec<UiCommand> {
    if name == "open" {
        return open_room(state);
    }
    let (line, own) = (state.text(LINE).to_owned(), state.text(NAME).to_owned());
    let Some(room) = state.room.as_deref_mut() else {
        return Vec::new();
    };
    let (ask, written) = room.act(name, &line, &own);
    if let Some(field) = written {
        state.set_text(field, "");
    }
    if name.starts_with("answer:") && name != "answer:none" {
        state.edit(LINE);
    }
    ask.map(UiCommand::Room).into_iter().collect()
}

/// Closes every dialog, list, and question.
fn close_all(state: &mut UiState) {
    state.modal = ModalKind::None;
    state.screen_placement.open = false;
    state.open_list.clear();
    state.asked.clear();
}

/// Lists a folder of the session.
fn browse(state: &mut UiState, path: &str) -> Vec<UiCommand> {
    path.clone_into(&mut state.files.cwd);
    state.files.new_folder_open = false;
    state.files.loading = true;
    state.files.error = None;
    state.set_text("files:find", "");
    if let Some(asked) = state.file_prompts.first_mut() {
        asked.picked.clear();
    }
    vec![UiCommand::BrowseFiles {
        path: path.to_owned(),
    }]
}

/// Picks a file of the session for the application that asks, or takes it back; to save, its name.
fn pick(state: &mut UiState, path: &str) {
    let Some(asked) = state.file_prompts.first_mut() else {
        return;
    };
    if asked.save {
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        state.set_text("prompt:name", &name);
    } else if let Some(at) = asked.picked.iter().position(|picked| picked == path) {
        asked.picked.remove(at);
    } else {
        if !asked.multiple {
            asked.picked.clear();
        }
        asked.picked.push(path.to_owned());
    }
}

/// Something done with an app, or with the job `job` of one.
fn on_app(op: &str, app: Option<&str>, job: Option<&str>) -> Vec<UiCommand> {
    vec![UiCommand::AppsAction {
        op: op.to_owned(),
        app: app.map(str::to_owned),
        job_id: job.map(str::to_owned),
    }]
}

/// Shows the hub over a session that goes on.
fn to_hub(state: &mut UiState) {
    state.dashboard_open = false;
    close_all(state);
    state.snapshot.input_ownership = InputOwnership::Hub;
    let moved = &mut state.hub.transition;
    let (from, target) = (moved.origin_rect, moved.session_id_or_app_id.clone());
    moved.start_zoom_out(from, target);
}

/// Does what `name` stands for, for a control at `rect`. A name that means nothing does nothing.
pub fn named(name: &str, rect: [f32; 4], state: &mut UiState) -> Vec<UiCommand> {
    match name {
        "activator" => return open_interface(state, true),
        "close_dashboard" => return open_interface(state, false),
        "theme:toggle" => {
            state.theme_dark = !state.theme_dark;
            let scheme = if state.theme_dark { "dark" } else { "light" };
            return vec![UiCommand::SetSetting {
                key: "color_scheme".to_owned(),
                value: json!(scheme),
            }];
        }
        "activator:auto_hide" => {
            state.activator.auto_hide = !state.activator.auto_hide;
            state.activator.wake();
            let on = json!(state.activator.auto_hide);
            return vec![UiCommand::SetSetting {
                key: "activator_auto_hide".to_owned(),
                value: on,
            }];
        }
        "drawer:toggle" => state.drawer_open = !state.drawer_open,
        "recording:toggle" => {
            let next = !state.recording.active;
            state.recording.elapsed_secs = 0;
            return vec![UiCommand::SetRecording(next)];
        }
        "stats_overlay:expand" => {
            let next = match state.stats_overlay.mode {
                StatsOverlayMode::CompactStrip => StatsOverlayMode::FullPanel,
                _ => StatsOverlayMode::CompactStrip,
            };
            return figures(state, next);
        }
        "stats_overlay:close" => return figures(state, StatsOverlayMode::Off),
        "gamepad:touch_toggle" => {
            state.touch_gamepad_open = !state.touch_gamepad_open;
            return vec![UiCommand::SetTouchGamepad(state.touch_gamepad_open)];
        }
        "gamepad:rumble_toggle" => {
            state.gamepad_rumble = !state.gamepad_rumble;
            return vec![UiCommand::SetGamepadRumble(state.gamepad_rumble)];
        }
        // A browser may know the screens there are, and asks for the side only where it does not.
        "display2:open_picker" if state.device.browser => {
            return vec![UiCommand::LaunchSecondDisplay {
                direction: "auto".to_owned(),
            }];
        }
        "display2:open_picker" => state.screen_placement.open = true,
        "modal:palette" => {
            state.modal = ModalKind::CommandPalette;
            state.set_text("find", "");
            if state.motion.gpu_animated {
                state.motion.dialog_open.snap(0.0);
                state.motion.dialog_open.set_target(1.0);
            }
        }
        "modal:diagnostics" => {
            state.modal = ModalKind::Diagnostics;
            if state.motion.gpu_animated {
                state.motion.dialog_open.snap(0.0);
                state.motion.dialog_open.set_target(1.0);
            }
            if state.device.browser {
                state.diagnostics_text.clear();
                return vec![UiCommand::Diagnostics("collect".to_owned())];
            }
        }
        "certificate:sure" => {
            if let Some(asked) = &mut state.certificate {
                asked.sure = !asked.sure;
            }
        }
        "modal:close" if state.certificate.is_some() => return vec![refuse_certificate()],
        "modal:close" if state.link.is_some() => return vec![refuse_link()],
        "modal:close" if state.home_ask.is_some() => return vec![leave_home()],
        "modal:close" => {
            let asked = state.file_prompts.first().map(|asked| asked.id.clone());
            close_all(state);
            if let Some(id) = asked {
                return vec![UiCommand::AnswerFilePrompt {
                    id,
                    answer: "cancel".to_owned(),
                }];
            }
        }
        "files:open" => {
            state.modal = ModalKind::Files;
            if state.motion.gpu_animated {
                state.motion.dialog_open.snap(0.0);
                state.motion.dialog_open.set_target(1.0);
            }
            return browse(state, &state.files.cwd.clone());
        }
        "prompt:session" => {
            if let Some(asked) = state.file_prompts.first_mut() {
                asked.in_session = true;
                let name = asked.name.clone();
                state.set_text("prompt:name", &name);
                return browse(state, "");
            }
        }
        "prompt:device" => {
            if let Some(asked) = state.file_prompts.first_mut() {
                asked.in_session = false;
            }
        }
        "prompt:take" => {
            return crate::panels::dialogs::from_session(state)
                .into_iter()
                .collect();
        }
        "files:refresh" => return browse(state, &state.files.cwd.clone()),
        "files:up" => {
            let up = state
                .files
                .cwd
                .trim_end_matches('/')
                .rsplit_once('/')
                .map_or("", |(up, _)| up)
                .to_owned();
            return browse(state, &up);
        }
        "files:upload" => {
            return vec![UiCommand::UploadFileTo {
                directory: state.files.cwd.clone(),
            }];
        }
        "files:toggle_hidden" => state.files.show_hidden = !state.files.show_hidden,
        "files:mkdir_open" => {
            state.files.new_folder_open = !state.files.new_folder_open;
            state.set_text("files:name", "");
        }
        "files:mkdir_cancel" => state.files.new_folder_open = false,
        "files:mkdir_confirm" => {
            let folder = state.text("files:name").trim().to_owned();
            if folder.is_empty()
                || folder.contains(['/', '\\'])
                || matches!(folder.as_str(), "." | "..")
            {
                return Vec::new();
            }
            state.files.new_folder_open = false;
            let path = format!("{}/{folder}", state.files.cwd.trim_end_matches('/'))
                .trim_start_matches('/')
                .to_owned();
            return vec![UiCommand::CreateFolder { path }];
        }
        "apps:open" => {
            state.modal = ModalKind::Apps;
            state.apps.selected_app = None;
            state.apps.error = None;
            state.apps.loading = state.apps.entries.is_empty();
            if state.motion.gpu_animated {
                state.motion.dialog_open.snap(0.0);
                state.motion.dialog_open.set_target(1.0);
            }
            return on_app("refresh", None, None);
        }
        "apps:installed_only" => state.apps.installed_only = !state.apps.installed_only,
        "apps:back" => state.apps.selected_app = None,
        "clipboard:send" => {
            // Leaving the box for its button has sent it already.
            return if std::mem::take(&mut state.copy_written) {
                vec![UiCommand::SetClipboardText(
                    state.text(CLIPBOARD_BOX).to_owned(),
                )]
            } else {
                Vec::new()
            };
        }
        "size:apply" => {
            let size = state.typed_size();
            return size.map_or_else(Vec::new, |size| state.set_resolution(Some(size)));
        }
        "size:reset" => return state.set_resolution(None),
        "classic:exit" => {
            if let Some(target) = state.exit_classic_target()
                && state.switch_shell(target)
            {
                return vec![UiCommand::SwitchShell(target)];
            }
        }
        "classic:translucency" => {
            let cur = crate::look::grade_of(state.translucency).level();
            let next = (cur + 1) % 4;
            state.translucency = crate::look::clear_percent(next);
            return vec![UiCommand::SetSetting {
                key: "translucency".to_owned(),
                value: json!(state.translucency),
            }];
        }
        "classic:stats_strip" => {
            let next = if state.stats_overlay.mode == StatsOverlayMode::Off {
                state.stats_overlay.x_frac = 0.5;
                state.stats_overlay.y_frac = 0.0;
                StatsOverlayMode::CompactStrip
            } else {
                StatsOverlayMode::Off
            };
            return figures(state, next);
        }
        "classic:soft_keys_more" => {
            state.classic_palette_open = !state.classic_palette_open;
        }
        "clipboard:copy_local" => return vec![UiCommand::CopyClipboardSecret],
        "session:return_hub" => {
            to_hub(state);
            return vec![UiCommand::ReturnToHub];
        }
        "hub:resume" => {
            state.snapshot.input_ownership = InputOwnership::Streaming;
            let target = state.hub.transition.session_id_or_app_id.clone();
            state
                .hub
                .transition
                .start_zoom_in(Rect::from_f32(rect), target);
            return vec![UiCommand::SetInputOwnership(InputOwnership::Streaming)];
        }
        "disconnect" => {
            state.dashboard_open = false;
            close_all(state);
            state.snapshot.status = ConnectionStatus::Disconnected;
            if state.snapshot.capabilities.supports_sealskin_hub {
                state.snapshot.input_ownership = InputOwnership::Hub;
            }
            return vec![UiCommand::Disconnect];
        }
        "hub:refresh" => return vec![UiCommand::HubRefresh],
        "hub:open_link" => {
            let url = state.text("hub:link").trim().to_owned();
            if !is_link(&url) {
                return Vec::new();
            }
            state.set_text("hub:link", "");
            return vec![UiCommand::HubOpenLink { url }];
        }
        "hub:choose_file" => return vec![UiCommand::HubChooseFile],
        "hub:microphone_off" => {
            let (by_session, by_room) = hears(state);
            let mut off = Vec::new();
            if by_session {
                let key = stream_key(StreamKind::Microphone);
                state.settings.set_client_override(key, json!(false), true);
                off.push(UiCommand::ToggleStream {
                    kind: StreamKind::Microphone,
                    enabled: false,
                });
            }
            if by_room {
                off.push(UiCommand::Room(RoomAsk::Microphone(false)));
            }
            return off;
        }
        "hub:open_nothing" => return vec![UiCommand::HubOpenNothing],
        "hub:in_room" => {
            if let Some(held) = state.hub.sealskin.as_mut() {
                held.in_room = !held.in_room;
            }
            return Vec::new();
        }
        "hub:home_create" => {
            let name = state.text("home:name").trim().to_owned();
            if !is_home_name(&name) {
                return Vec::new();
            }
            state.set_text("home:name", "");
            return vec![UiCommand::HubCreateHome { name }];
        }
        "hub:win_min" => return vec![UiCommand::WindowMinimize],
        "hub:win_max" => return vec![UiCommand::WindowToggleMaximize],
        "hub:win_close" => return vec![UiCommand::WindowClose],
        "hub:pair" => {
            let target = state.text("pair:code").trim().to_owned();
            return if target.is_empty() {
                Vec::new()
            } else {
                vec![UiCommand::HubPairSealSkin { target }]
            };
        }
        "chord:add" => {
            let written = state.text("chord:new").to_owned();
            let Some(chord) = Chord::parse(&written) else {
                state.refused_chord = Some(written);
                return Vec::new();
            };
            state.set_text("chord:new", "");
            return vec![UiCommand::PageTool(format!("chord:add:{chord}"))];
        }
        "hub:host:save" => return keep_host(state, true, false),
        "hub:host:connect" => return keep_host(state, !state.text("host:id").is_empty(), true),
        "mode:windowed" => {
            return state
                .set_display_mode(DisplayMode::Windowed)
                .into_iter()
                .collect();
        }
        "mode:fullscreen" => {
            let mut out = if state.active_shell == UiShellId::Classic && state.dashboard_open {
                open_interface(state, false)
            } else {
                Vec::new()
            };
            out.extend(state.set_display_mode(DisplayMode::Fullscreen));
            return out;
        }
        "mode:seamless" => {
            return state
                .set_display_mode(DisplayMode::Seamless)
                .into_iter()
                .collect();
        }
        "control:input.gaming_mode" => {
            let mut out = open_interface(state, false);
            out.push(UiCommand::SetSetting {
                key: "gaming_mode".to_owned(),
                value: json!(true),
            });
            return out;
        }
        _ => return named_with(name, rect, state),
    }
    Vec::new()
}

/// Shows the figures over the stream as `mode` has them.
fn figures(state: &mut UiState, mode: StatsOverlayMode) -> Vec<UiCommand> {
    state.stats_overlay.mode = mode;
    let held = &state.stats_overlay;
    vec![UiCommand::SetStatsOverlay {
        mode: mode.as_u8(),
        x_frac: held.x_frac,
        y_frac: held.y_frac,
    }]
}

/// Hands the host the host that was typed, to keep it, to open a session on it, or both. What was
/// typed stays in the form until the session is open: one that does not open is mostly the address's
/// fault, and is tried again with the same password ([`forget_host`]).
fn keep_host(state: &mut UiState, save: bool, connect: bool) -> Vec<UiCommand> {
    if state.text("host:url").trim().is_empty() {
        return Vec::new();
    }
    let host = typed_host(state);
    if save {
        forget_host(state);
        state.hub.active_tab = HubTab::DirectHosts;
    }
    vec![UiCommand::HubSaveHost {
        host,
        save,
        connect,
    }]
}

/// Empties the form of a host.
pub fn forget_host(state: &mut UiState) {
    for id in [
        "host:id",
        "host:url",
        "host:name",
        "host:user",
        "host:password",
    ] {
        state.set_text(id, "");
    }
}

/// Does what a name with something after it stands for.
fn named_with(name: &str, rect: [f32; 4], state: &mut UiState) -> Vec<UiCommand> {
    let after = |prefix: &str| name.strip_prefix(prefix);
    if let Some(rest) = after("set:") {
        return rest
            .split_once(':')
            .map_or_else(Vec::new, |(key, word)| set_word(key, word, state));
    }
    if let Some(side) = after("display2:launch:") {
        state.screen_placement.open = false;
        return vec![UiCommand::LaunchSecondDisplay {
            direction: side.to_owned(),
        }];
    }
    if let Some(path) = after("prompt:pick:") {
        pick(state, path);
        return Vec::new();
    }
    if let Some(path) = after("files:cd:") {
        return browse(state, path);
    }
    if let Some(path) = after("files:download_zip:") {
        return vec![UiCommand::DownloadFolder {
            path: path.to_owned(),
        }];
    }
    if let Some(path) = after("files:download:") {
        return vec![UiCommand::DownloadFile {
            path: path.to_owned(),
        }];
    }
    if let Some(category) = after("apps:cat:") {
        state.apps.category_filter = if category == "__all" {
            String::new()
        } else {
            category.to_owned()
        };
        return Vec::new();
    }
    if let Some(app) = after("apps:select:") {
        state.apps.selected_app = Some(app.to_owned());
        return Vec::new();
    }
    if let Some(job) = after("apps:job_cancel:") {
        return on_app("cancel", None, Some(job));
    }
    if let Some(job) = after("apps:job_clear:") {
        state.apps.jobs.retain(|held| held.id.to_string() != job);
        return on_app("clear", None, Some(job));
    }
    for op in ["launch", "install", "remove", "update"] {
        if let Some(app) = after("apps:").and_then(|rest| rest.strip_prefix(op)?.strip_prefix(':'))
        {
            return on_app(op, Some(app), None);
        }
    }
    if let Some(slot) = after("share:copy:") {
        return vec![UiCommand::CopyShareLink {
            slot: slot.to_owned(),
        }];
    }
    if let Some(section) = after("section:") {
        let now_open = if state.open_sections.remove(section) {
            false
        } else {
            state.open_sections.insert(section.to_owned());
            true
        };
        state.motion.set_section_target(section, now_open);
        return Vec::new();
    }
    if let Some(rest) = after("room:") {
        return in_room(rest, state);
    }
    if let Some(at) = after("tab:").and_then(|at| at.parse().ok()) {
        state.active_tab = at;
        return Vec::new();
    }
    if let Some(shell) = after("shell:").and_then(UiShellId::parse) {
        return if state.switch_shell(shell) {
            vec![UiCommand::SwitchShell(shell)]
        } else {
            Vec::new()
        };
    }
    if let Some(preset) = after("preset:") {
        return state.apply_preset(preset);
    }
    if let Some(viewer) = after("grant_input:") {
        return grant(state, viewer, false);
    }
    if let Some(viewer) = after("grant_pad:") {
        return grant(state, viewer, true);
    }
    after("hub:").map_or_else(Vec::new, |rest| on_hub(rest, rect, state))
}

/// Hands a viewer the keyboard and pointer, or a gamepad, or takes it back.
fn grant(state: &mut UiState, viewer: &str, pad: bool) -> Vec<UiCommand> {
    let Some(held) = state
        .viewer_grants
        .iter_mut()
        .find(|held| held.client_id == viewer)
    else {
        return Vec::new();
    };
    let (key, on) = if pad {
        held.has_pad = !held.has_pad;
        held.pad_slot = held.has_pad.then(|| held.pad_slot.unwrap_or(1));
        ("viewer_grant_pad", held.has_pad)
    } else {
        held.has_input = !held.has_input;
        ("viewer_grant_input", held.has_input)
    };
    let value = json!({"client_id": viewer, "enabled": on, "slot": held.pad_slot});
    vec![UiCommand::SetSetting {
        key: key.to_owned(),
        value,
    }]
}

/// Gives a setting that is picked by a word its value.
fn set_word(key: &str, word: &str, state: &mut UiState) -> Vec<UiCommand> {
    match key {
        "translucency" => {
            let level = word.parse().unwrap_or(0);
            state.translucency = crate::look::clear_percent(level);
            let value = json!(state.translucency);
            vec![UiCommand::SetSetting {
                key: key.to_owned(),
                value,
            }]
        }
        "stats_overlay" => figures(state, StatsOverlayMode::from_u8(word.parse().unwrap_or(0))),
        "resolution" => {
            let size = word
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            state.set_resolution(size)
        }
        "audio_input" | "audio_output" => {
            let kind = key.trim_start_matches("audio_");
            let held = &mut state.audio_devices;
            word.clone_into(if kind == "input" {
                &mut held.selected_input
            } else {
                &mut held.selected_output
            });
            vec![UiCommand::SelectAudioDevice {
                kind: kind.to_owned(),
                device_id: word.to_owned(),
            }]
        }
        "grab_shortcut" => state.set_grab_shortcut(word).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Whether a workspace takes the text for a link.
pub fn is_link(text: &str) -> bool {
    let known = ["http://", "https://", "ftp://", "magnet:?"];
    let rest = known.iter().find_map(|scheme| text.strip_prefix(scheme));
    let is_plain = |c: char| !c.is_whitespace() && !c.is_control();
    rest.is_some_and(|rest| !rest.is_empty() && rest.chars().all(is_plain)) && text.len() <= 8192
}

/// Whether a home folder can have the name.
pub fn is_home_name(name: &str) -> bool {
    let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    !name.is_empty() && name.chars().all(fits) && !name.starts_with("auto-") && name != "cleanroom"
}

/// Does something with a host, an app, or a session of the hub.
fn on_hub(rest: &str, rect: [f32; 4], state: &mut UiState) -> Vec<UiCommand> {
    let Some((what, id)) = rest.split_once(':') else {
        return Vec::new();
    };
    let from = Rect::from_f32(rect);
    match what {
        "tab" => {
            state.hub.active_tab = match id {
                "0" => HubTab::DirectHosts,
                "1" => HubTab::SealSkinApps,
                "2" => HubTab::RunningSessions,
                _ => HubTab::PairConnect,
            };
            Vec::new()
        }
        "connect" => {
            let Some(url) = state
                .hub
                .saved_hosts
                .iter()
                .find(|host| host.id == id)
                .map(|host| host.url.clone())
            else {
                return Vec::new();
            };
            state.hub.transition.start_zoom_in(from, id);
            state.snapshot.status = ConnectionStatus::Connecting;
            vec![UiCommand::HubConnectDirect {
                url,
                username: None,
            }]
        }
        "edit" => {
            let Some(host) = state
                .hub
                .saved_hosts
                .iter()
                .find(|host| host.id == id)
                .cloned()
            else {
                return Vec::new();
            };
            // One that nobody named is called by its address, whichever that comes to be.
            let is_named = host.name != host.url;
            let name = if is_named { host.name.as_str() } else { "" };
            for (field, text) in [
                ("host:id", host.id.as_str()),
                ("host:url", &host.url),
                ("host:name", name),
            ] {
                state.set_text(field, text);
            }
            state.hub.active_tab = HubTab::PairConnect;
            Vec::new()
        }
        "home" => {
            state.open_list.clear();
            vec![UiCommand::HubPickHome {
                home: id.to_owned(),
            }]
        }
        "open_in" => vec![UiCommand::HubOpenIn {
            session_id: id.to_owned(),
        }],
        "home_delete" => vec![UiCommand::HubDeleteHome {
            name: id.to_owned(),
        }],
        "launch" => {
            let Some(workspace) = state.hub.sealskin.as_mut() else {
                return Vec::new();
            };
            let Some(app) = workspace.apps.iter().find(|app| app.id == id) else {
                return Vec::new();
            };
            workspace.active_launch = Some(LaunchProgress {
                launch_id: format!("launch-{id}"),
                app_name: app.name.clone(),
                stage: String::new(),
                pct: 25,
                error: None,
            });
            state.hub.transition.start_zoom_in(from, id);
            vec![UiCommand::HubLaunchApp {
                app_id: id.to_owned(),
            }]
        }
        "reattach" => {
            state.hub.transition.start_zoom_in(from, id);
            state.snapshot.status = ConnectionStatus::Connecting;
            vec![UiCommand::HubAttachSession {
                session_id: id.to_owned(),
            }]
        }
        "stop" => {
            if let Some(workspace) = state.hub.sealskin.as_mut() {
                workspace.running.retain(|session| session.session_id != id);
            }
            state.remove_hub_session_preview(id);
            vec![UiCommand::HubStopSession {
                session_id: id.to_owned(),
            }]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_nobody_named_is_not_called_by_the_address_it_had() {
        let mut state = UiState::new();
        crate::demo::seed_demo_hub(&mut state);
        let named = |state: &mut UiState| {
            on_hub("edit:workstation", [0.0; 4], state);
            state.set_text("host:url", "https://desk.lan");
            typed_host(state)["name"].clone()
        };
        assert_eq!(named(&mut state), "Linux Workstation");
        let host = &mut state.hub.saved_hosts[0];
        host.name.clone_from(&host.url);
        assert_eq!(named(&mut state), "https://desk.lan");
    }

    #[test]
    fn a_workspace_takes_links_and_home_names_as_its_server_does() {
        for link in ["https://a", "http://a/b?c#d", "ftp://a", "magnet:?xt=urn"] {
            assert!(is_link(link), "{link}");
        }
        for none in [
            "",
            "https://",
            "a.b",
            "file:///etc/passwd",
            "https://a b",
            "javascript:1",
        ] {
            assert!(!is_link(none), "{none}");
        }
        assert!(is_home_name("My-files_2"));
        for none in [
            "",
            "two words",
            "../up",
            "한글",
            "auto-firefox",
            "cleanroom",
        ] {
            assert!(!is_home_name(none), "{none}");
        }
    }
}
