/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The classic left-edge sidebar layout: header with overflow menu, icon-only stream toggle tiles,
//! display switcher, inline touch soft keys, collapsible accordion sections in catalog order,
//! compact top-center stream strip, and footer links.

use serde_json::json;

use super::{Make, known_as, quick, session, stream};
use crate::contract::{DisplayMode, SessionRole, UiCommand};
use crate::icons::ui as icon;
use crate::state::{PageTool, StatsOverlayMode, Told, UiState};
use crate::theme::Translucency;
use crate::tree::{Act, Node, Tone, What, Width, clean};

/// The sidebar header: brand wordmark on the left, header menu button on the right, and an
/// explicit close button when a narrow touch screen leaves no room for a handle beside the drawer.
pub fn header(state: &UiState, touch: bool, show_close: bool) -> Node {
    let make = Make::new(state);
    let brand = Node::new(
        "brand",
        clean(state.app_title()),
        What::Brand {
            sub: String::new(),
            good: !state.poor_connection,
        },
    );
    let btn_w = if touch { 44.0 } else { 32.0 };
    let mut menu = Node::button(
        "classic:menu",
        make.words("topMenu.menu"),
        Act::List("classic:menu".to_owned()),
    )
    .with_icon(icon::LIST)
    .with_hint(make.t.t("topMenu.menu"))
    .wide(Width::Own(btn_w));
    menu.children = header_menu_items(&make, touch);

    let mut row = vec![brand, menu];
    if show_close {
        row.push(
            Node::button(
                "close_dashboard",
                make.words("common.close"),
                Act::named("close_dashboard"),
            )
            .with_icon(icon::CLOSE)
            .with_hint(make.t.t("common.close"))
            .wide(Width::Own(btn_w)),
        );
    }
    Node::bar("classic:header", row)
}

/// The items inside the classic header menu popup: session modes, touch switches, native session
/// actions, and the bottom appearance bar (standard-theme switcher, translucency cycle, theme pill).
fn header_menu_items(make: &Make<'_>, touch: bool) -> Vec<Node> {
    let s = make.s;
    let r = s.renderable();
    let caps = s.snapshot.capabilities;
    let viewer = s.snapshot.role == SessionRole::Viewer;
    let mut items = Vec::new();

    if r.fullscreen {
        let on = s.snapshot.display_mode == DisplayMode::Fullscreen;
        let act = if on {
            "mode:windowed"
        } else {
            "mode:fullscreen"
        };
        items.push(
            Node::button(
                "mode:fullscreen",
                make.words("topMenu.toggleFullscreen"),
                Act::named(act),
            )
            .with_icon(if on {
                icon::EXIT_FULLSCREEN
            } else {
                icon::FULLSCREEN
            })
            .with_hint(make.t.t("topMenu.toggleFullscreen")),
        );
    }
    if !viewer && r.gaming_mode {
        items.push(
            Node::button(
                "control:input.gaming_mode",
                make.words("gamingModeTitle"),
                Act::named("control:input.gaming_mode"),
            )
            .with_icon(icon::GAMEPAD)
            .with_hint(make.t.t("gamingModeHint")),
        );
    }
    if !viewer && caps.supports_seamless {
        let on = s.snapshot.display_mode == DisplayMode::Seamless;
        let act = if on { "mode:windowed" } else { "mode:seamless" };
        let mut chip = Node::chip(
            "mode:seamless",
            make.words("display.seamless"),
            on,
            Act::named(act),
        )
        .with_icon(icon::LAYERS);
        if let Some(reason) = s.seamless_refusal.as_ref().filter(|_| !on) {
            chip = chip.with_hint(make.t.t(&crate::rules::seamless_key(reason)));
            chip.disabled = true;
        }
        items.push(chip);
    }
    if s.device.touch && !viewer {
        if r.keyboard_button {
            items.extend(make.switch("keyboard_button", "keyboardButtonToggleTitle", ""));
            items.push(
                Node::button(
                    "keyboard:show",
                    make.words("topMenu.virtualKeyboard"),
                    Act::Set("show_virtual_keyboard", json!(true)),
                )
                .with_icon(icon::KEYBOARD),
            );
        }
        if r.trackpad {
            items.extend(make.switch("trackpad_mode", "trackpadModeTitle", ""));
            if !s.on("trackpad_mode") {
                items.extend(make.switch("touch_scroll", "touchScrollTitle", ""));
            }
        }
    }
    if caps.supports_sealskin_hub {
        items.push(
            Node::button(
                "session:return_hub",
                make.words("hub.title"),
                Act::named("session:return_hub"),
            )
            .with_icon(icon::GRID),
        );
    }
    if caps.is_native {
        items.push(
            Node::button(
                "disconnect",
                make.words("hub.disconnect"),
                Act::named("disconnect"),
            )
            .with_icon(icon::POWER)
            .with_tone(Tone::Danger),
        );
    }

    let mut appearance = Vec::new();
    let icon_w = if touch { 44.0 } else { 38.0 };
    if let Some(target) = s.exit_classic_target() {
        let target_name = session::look_name(make, target);
        appearance.push(
            Node::button(
                "classic:exit",
                format!("{}: {target_name}", make.words("layout.title")),
                Act::named("classic:exit"),
            )
            .with_icon(icon::LAYERS)
            .with_hint(target_name)
            .wide(Width::Own(icon_w)),
        );
    }
    let grade = crate::look::grade_of(s.translucency);
    appearance.push(
        Node::chip(
            "classic:translucency",
            format!(
                "{}: {}/4",
                make.words("topMenu.translucentPanels"),
                grade.level() + 1
            ),
            grade != Translucency::Opaque,
            Act::named("classic:translucency"),
        )
        .with_icon(icon::EYE)
        .with_hint(make.t.t("topMenu.translucentPanels"))
        .wide(Width::Own(icon_w)),
    );
    appearance.push(Node::group("classic:appearance_pad", Vec::new()));
    appearance.push(
        Node::chip(
            "theme:toggle",
            make.words("toggleThemeTitle"),
            s.theme_dark,
            Act::named("theme:toggle"),
        )
        .with_icon(if s.theme_dark { icon::MOON } else { icon::SUN })
        .with_hint(make.t.t("toggleThemeTitle"))
        .wide(Width::Own(if touch { 50.0 } else { 44.0 })),
    );
    items.push(Node::bar("classic:appearance", appearance));
    items
}

/// The horizontal row of icon-only stream toggle tiles directly below the header.
pub fn streams(state: &UiState, touch: bool) -> Option<Node> {
    let tiles = quick::streams(state);
    if tiles.is_empty() {
        return None;
    }
    if touch {
        let sized = tiles.into_iter().map(|node| node.sharing(46.0)).collect();
        Some(Node::group("classic:streams", sized))
    } else {
        let sized = tiles
            .into_iter()
            .map(|node| node.wide(Width::Full))
            .collect();
        Some(Node::bar("classic:streams", sized))
    }
}

/// The full-width display switcher dropdown row, where the page has displays to switch between, which a
/// view-only page may as well.
pub fn displays(state: &UiState) -> Option<Node> {
    let tools: Vec<&PageTool> = state
        .page_tools
        .iter()
        .filter(|tool| tool.card == "displays")
        .collect();
    if tools.is_empty() {
        return None;
    }
    let make = Make::new(state);
    let current = tools
        .iter()
        .find(|tool| tool.on == Some(true))
        .or_else(|| tools.first())
        .map_or_else(
            || make.words("sections.screen.displaySwitcherTitle"),
            |tool| clean(&tool.name),
        );
    let picks: Vec<Node> = tools
        .into_iter()
        .map(|tool| {
            let act = Act::Run(UiCommand::PageTool(tool.id.clone()));
            let id = format!("tool:{}", tool.id);
            match tool.on {
                Some(on) => make.pick(id, clean(&tool.name), on).acting(act),
                None => Node::button(id, clean(&tool.name), act),
            }
            .wide(Width::Full)
        })
        .collect();
    Some(
        make.list("classic:displays", "", current, picks)
            .with_icon(icon::MONITOR)
            .with_hint(make.t.t("sections.screen.displaySwitcherTitle"))
            .wide(Width::Full),
    )
}

/// Inline touch soft keys directly below the stream tiles when key tools or touch trackpad
/// controls are present.
pub fn soft_keys(state: &UiState) -> Vec<Node> {
    if state.snapshot.role == SessionRole::Viewer {
        return Vec::new();
    }
    let make = Make::new(state);
    let r = state.renderable();
    let key_tools: Vec<&PageTool> = state
        .page_tools
        .iter()
        .filter(|tool| tool.card == "keys")
        .collect();
    let mut out = Vec::new();

    if r.soft_buttons && !key_tools.is_empty() {
        let is_primary = |tool: &&PageTool| {
            tool.id.starts_with("hold:") || matches!(tool.id.as_str(), "key:Tab" | "key:Escape")
        };
        let (primary, extra): (Vec<&PageTool>, Vec<&PageTool>) =
            key_tools.into_iter().partition(is_primary);
        let to_node = |tool: &PageTool, least: f32| {
            let id = format!("tool:{}", tool.id);
            let act = Act::Run(UiCommand::PageTool(tool.id.clone()));
            let node = match tool.on {
                Some(on) => Node::chip(id, clean(&tool.name), on, act),
                None => Node::button(id, clean(&tool.name), act),
            };
            if !tool.own {
                return node.sharing(least);
            }
            let clean_name = clean(&tool.name);
            let away = UiCommand::PageTool(format!("chord:remove:{}", tool.name));
            let name = make.t.t_fmt("keyPalette.remove", &[("chord", &clean_name)]);
            let remove = Node::button(format!("{}:remove", node.id), name, Act::Run(away))
                .with_icon(icon::CLOSE)
                .wide(Width::Own(quick::CLOSER));
            Node::bar(
                format!("{}:own", node.id),
                vec![node.wide(Width::Full), remove],
            )
            .sharing(least + quick::CLOSER)
        };
        let has_primary = !primary.is_empty();
        if has_primary {
            let row = primary
                .into_iter()
                .map(|tool| to_node(tool, 44.0).wide(Width::Abreast))
                .collect();
            out.push(Node::group("classic:soft_primary", row));
        }
        let more_label = make.words(if state.classic_palette_open {
            "keyPalette.less"
        } else {
            "keyPalette.more"
        });
        if has_primary {
            out.push(
                Node::button(
                    "classic:soft_keys_more",
                    more_label,
                    Act::named("classic:soft_keys_more"),
                )
                .with_tone(Tone::Accent),
            );
        }
        if state.classic_palette_open || !has_primary {
            let (short, long): (Vec<&PageTool>, Vec<&PageTool>) =
                extra.into_iter().partition(|t| t.name.chars().count() < 6);
            if !short.is_empty() {
                out.push(Node::group(
                    "classic:soft_palette_keys",
                    short.into_iter().map(|t| to_node(t, 44.0)).collect(),
                ));
            }
            if !long.is_empty() {
                out.push(Node::group(
                    "classic:soft_palette_chords",
                    long.into_iter().map(|t| to_node(t, 100.0)).collect(),
                ));
            }
            out.extend(make.new_chord());
        }
    }
    if state.device.touch && r.trackpad && state.on("trackpad_mode") {
        out.extend(make.slider("trackpad_speed", "trackpadSpeedLabel"));
    }
    out
}

/// Builds a collapsible section only when `body` is non-empty, attaching its live GPU expansion
/// spring value.
fn fold(
    state: &UiState,
    make: &Make<'_>,
    id: &str,
    title_key: &str,
    body: Vec<Node>,
) -> Option<Node> {
    if body.is_empty() {
        return None;
    }
    let open = state.open_sections.contains(id);
    let open_t = state.motion.section_value(id, open);
    Some(Node::section(
        format!("section:{id}"),
        make.words(title_key),
        open,
        open_t,
        Act::named(format!("section:{id}")),
        body,
    ))
}

/// Streaming transport dropdown for Classic Video Settings, matching `FormatSettings`.
fn transport_select(make: &Make<'_>) -> Option<Node> {
    if !make.s.shown("transport") {
        return None;
    }
    let in_use = make.s.transport_in_use.as_ref();
    let word = in_use.map_or_else(|| make.s.word("transport"), |now| now.picked.clone());
    let now = if word.is_empty() {
        match make.s.snapshot.transport {
            crate::contract::TransportKind::WebSockets => "websockets".to_owned(),
            crate::contract::TransportKind::WebRtc => "webrtc".to_owned(),
        }
    } else {
        word
    };
    let picks: Vec<Node> = make
        .s
        .device
        .modes
        .iter()
        .map(|mode| {
            let why = make
                .s
                .device
                .barred
                .get(mode)
                .map_or("", |key| make.t.t(key));
            make.pick(
                format!("set:transport:{mode}"),
                known_as(mode),
                *mode == now,
            )
            .acting(Act::Set("transport", json!(mode)))
            .disabled_if(!why.is_empty() && *mode != now)
            .with_hint(why)
        })
        .collect();
    if picks.len() <= 1 {
        return None;
    }
    let hint = match in_use {
        Some(now_use) if now_use.fell_back => make.t.t("transport.fellBack").to_owned(),
        Some(now_use) if now_use.is_not_offered() => {
            let names = [known_as(&now_use.picked), known_as(&now_use.carries)];
            let vars = [
                ("picked", names[0].as_str()),
                ("carries", names[1].as_str()),
            ];
            make.t.t_fmt("client.notOffered", &vars)
        }
        _ => make.t.t("transport.everybody").to_owned(),
    };
    Some(
        make.list(
            "list:transport",
            make.words("streamingModeTitle"),
            known_as(&now),
            picks,
        )
        .with_hint(hint)
        .wide(Width::Full),
    )
}

/// Classic Video Settings rows in exact `FormatSettings` + `PerformanceSettings` order, keeping
/// every dropdown as a dropdown.
fn video_rows(make: &Make<'_>) -> Vec<Node> {
    let rows = [
        transport_select(make),
        make.select("encoder", "sections.video.encoderLabel", known_as)
            .map(|n| n.wide(Width::Full)),
        make.select("webcam_encoder", "sections.video.webcamEncoderLabel", |w| {
            if w == "auto" {
                make.words("sections.media.automatic")
            } else {
                known_as(w)
            }
        })
        .map(|n| n.wide(Width::Full)),
        make.switch("video_fullcolor", "sections.video.fullColorLabel", ""),
        make.switch("video_10bit", "sections.video.tenBitLabel", ""),
        make.slider("framerate", "sections.video.framerateLabel"),
        make.select(
            "rate_control_mode",
            "sections.video.rateControlLabel",
            known_as,
        )
        .map(|n| n.wide(Width::Full)),
        make.slider("video_bitrate", "sections.video.bitrateLabel"),
        make.slider("video_crf", "sections.video.crfLabel"),
        make.switch(
            "video_streaming_mode",
            "sections.video.streamingModeLabel",
            "sections.video.streamingModeDetails",
        ),
        make.slider("jpeg_quality", "sections.video.jpegQualityLabel"),
        make.switch(
            "use_paint_over_quality",
            "sections.video.usePaintOverQualityLabel",
            "",
        ),
        make.switch(
            "video_lossless_still",
            "sections.video.losslessStillLabel",
            "",
        ),
        make.slider("video_paintover_crf", "sections.video.paintoverCrfLabel"),
        make.slider(
            "video_paintover_burst_frames",
            "sections.video.paintoverBurstLabel",
        ),
        make.slider(
            "paint_over_jpeg_quality",
            "sections.video.paintOverJpegQualityLabel",
        ),
        make.switch("use_cpu", "sections.video.useCpuLabel", ""),
        make.switch(
            "cpu_encode_threading",
            "sections.video.cpuEncodeThreadingLabel",
            "",
        ),
    ];
    rows.into_iter().flatten().collect()
}

/// Classic Screen Settings rows in exact `DisplaySettings` + `ResolutionSettings` order: Add
/// Screen button on top, display/input switches, UI scaling dropdown, resolution preset dropdown,
/// side-by-side Width/Height inputs, side-by-side Set/Reset buttons, and Scale Locally button.
fn screen_rows(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let mut rows = Vec::new();

    if s.renderable().second_screen && !s.is_secondary_display {
        let mut add = Node::button(
            "display2:open_picker",
            make.words("sections.screen.addScreenButton"),
            Act::named("display2:open_picker"),
        )
        .with_hint(make.t.t("sections.screen.addScreenTitle"))
        .wide(Width::Full);
        if let Some((open, most)) = s.screens
            && open >= most
        {
            add.disabled = true;
            add.hint = make
                .t
                .t_fmt("screens.allOpen", &[("count", &most.to_string())]);
        }
        rows.push(add);
    }

    let toggle_hint = |key: &str, enable: &'static str, disable: &'static str| {
        if s.on(key) { disable } else { enable }
    };

    rows.extend(
        [
            make.switch("anti_aliasing", "sections.screen.antiAliasingLabel", ""),
            make.switch(
                "hide_on_blur",
                "sections.screen.hideOnBlurLabel",
                "sections.screen.hideOnBlurTitle",
            ),
            make.switch(
                "use_browser_cursors",
                "sections.screen.useNativeCursorStylesLabel",
                "",
            ),
            make.switch(
                "raw_pointer_motion",
                "sections.screen.rawPointerMotionLabel",
                toggle_hint(
                    "raw_pointer_motion",
                    "sections.screen.rawPointerMotionEnableTitle",
                    "sections.screen.rawPointerMotionDisableTitle",
                ),
            ),
            make.switch(
                "mac_cmd_as_ctrl",
                "sections.screen.macCmdAsCtrlLabel",
                toggle_hint(
                    "mac_cmd_as_ctrl",
                    "sections.screen.macCmdAsCtrlEnableTitle",
                    "sections.screen.macCmdAsCtrlDisableTitle",
                ),
            ),
            make.switch(
                "mac_ctrl_click_as_right_click",
                "sections.screen.macCtrlClickAsRightClickLabel",
                toggle_hint(
                    "mac_ctrl_click_as_right_click",
                    "sections.screen.macCtrlClickAsRightClickEnableTitle",
                    "sections.screen.macCtrlClickAsRightClickDisableTitle",
                ),
            ),
            make.switch(
                "keyboard_keys_only",
                "sections.screen.keyboardKeysOnlyLabel",
                toggle_hint(
                    "keyboard_keys_only",
                    "sections.screen.keyboardKeysOnlyEnableTitle",
                    "sections.screen.keyboardKeysOnlyDisableTitle",
                ),
            ),
            make.switch(
                "ime_preedit",
                "sections.screen.preeditOnPageLabel",
                toggle_hint(
                    "ime_preedit",
                    "sections.screen.preeditOnPageEnableTitle",
                    "sections.screen.preeditOnPageDisableTitle",
                ),
            ),
            make.switch(
                "mac_option_as_alt",
                "sections.screen.macOptionAsAltLabel",
                toggle_hint(
                    "mac_option_as_alt",
                    "sections.screen.macOptionAsAltEnableTitle",
                    "sections.screen.macOptionAsAltDisableTitle",
                ),
            ),
            make.switch("hidpi", "sections.screen.hidpiLabel", ""),
            make.switch(
                "force_aligned_resolution",
                "sections.screen.forceAlignedResolutionLabel",
                "sections.screen.forceAlignedResolutionDetails",
            ),
            make.select("scaling_dpi", "sections.screen.uiScalingLabel", |dpi| {
                format!("{:.0}%", dpi.parse::<f64>().unwrap_or(96.0) / 96.0 * 100.0)
            })
            .map(|n| n.wide(Width::Full)),
        ]
        .into_iter()
        .flatten(),
    );

    if s.shown("resolution") {
        rows.push(stream::resolution(make).wide(Width::Full));
        let apply = Act::named("size:apply");
        let w_field = Node::field(
            "size:width",
            make.words("sections.screen.widthLabel"),
            s.text("size:width"),
            apply.clone(),
        )
        .saying_while_empty(make.t.t("sections.screen.widthPlaceholder"))
        .wide(Width::Full);
        let h_field = Node::field(
            "size:height",
            make.words("sections.screen.heightLabel"),
            s.text("size:height"),
            apply.clone(),
        )
        .saying_while_empty(make.t.t("sections.screen.heightPlaceholder"))
        .wide(Width::Full);
        rows.push(Node::bar("size:inputs", vec![w_field, h_field]));

        let set_btn = Node::button(
            "size:apply",
            make.words("sections.screen.setManualButton"),
            apply,
        )
        .with_hint(make.t.t("sections.screen.setManualButton"))
        .disabled_if(s.typed_size().is_none())
        .wide(Width::Full);
        let reset_btn = Node::button(
            "size:reset",
            make.words("sections.screen.resetButton"),
            Act::named("size:reset"),
        )
        .with_hint(make.t.t("sections.screen.resetButton"))
        .wide(Width::Full);
        rows.push(Node::bar("size:actions", vec![set_btn, reset_btn]));
    }

    if s.shown("scaleLocallyManual") {
        let on = s.on("scaleLocallyManual");
        let state_word = make.words(if on {
            "sections.screen.scaleLocallyOn"
        } else {
            "sections.screen.scaleLocallyOff"
        });
        let label = format!(
            "{}: {state_word}",
            make.words("sections.screen.scaleLocallyLabel")
        );
        let mut btn = Node::chip(
            "set:scaleLocallyManual",
            label.clone(),
            on,
            Act::Flip("scaleLocallyManual"),
        )
        .with_hint(label)
        .wide(Width::Full);
        if on {
            btn = btn.with_tone(Tone::Primary);
        }
        rows.push(btn);
    }

    if s.show_grab_shortcut_selector() {
        let mut picks: Vec<Node> = crate::state::GRAB_SHORTCUT_PRESETS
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
        rows.push(
            make.list(
                "list:grab_shortcut",
                make.words("client.grabShortcut"),
                clean(&s.grab_shortcut),
                picks,
            )
            .wide(Width::Full),
        );
    }

    rows
}

/// Classic Audio Settings rows in exact `AudioQualitySettings` + `AudioDeviceSettings` order:
/// Audio Codec as a dropdown with hover tooltip (no inline explanation paragraph).
fn audio_rows(make: &Make<'_>) -> Vec<Node> {
    let r = make.s.renderable();
    let controls = make.s.snapshot.role != SessionRole::Viewer;
    let mut rows = Vec::new();
    if r.audio_toggle {
        rows.extend(make.slider("audio_volume", "audio.volume"));
        rows.extend(make.switch("audio_muted", "audio.mute", ""));
    }
    if controls {
        let codec_label = |word: &str| match word {
            "opus" => "Opus".to_owned(),
            "pcm" => "PCM".to_owned(),
            other => clean(other),
        };
        if let Some(mut codecs) =
            make.select("audio_codec", "sections.audio.codecLabel", codec_label)
        {
            if codecs.hint.is_empty() {
                codecs = codecs.with_hint(make.t.t("sections.audio.codecDetails"));
            }
            rows.push(codecs.wide(Width::Full));
        }
        let is_pcm = make.s.word("audio_codec") == "pcm";
        let bitrate_hint = make.t.t(if is_pcm {
            "sections.audio.pcmBitrateDetails"
        } else {
            "sections.audio.bitrateDetails"
        });
        if let Some(mut bitrate) = make.slider("audio_bitrate", "sections.audio.bitrateLabel") {
            if bitrate.hint.is_empty() {
                bitrate = bitrate.with_hint(bitrate_hint);
            }
            rows.push(bitrate);
        }
        if let Some(mut buffer) =
            make.slider("audio_target_buffer_ms", "sections.audio.bufferSizeLabel")
        {
            if buffer.hint.is_empty() {
                let hint = if make.s.buffer_is_risky() {
                    make.t.t("client.bufferRisk")
                } else {
                    make.t.t("sections.audio.bufferSizeDetails")
                };
                buffer = buffer.with_hint(hint);
            }
            rows.push(buffer);
        }
        rows.extend(make.switch(
            "audio_low_latency_hint",
            "sections.audio.lowLatencyHintLabel",
            "sections.audio.lowLatencyHintDetails",
        ));
    }
    rows.extend(
        stream::devices(make)
            .into_iter()
            .map(|n| n.wide(Width::Full)),
    );
    rows
}

/// Pipeline status rows used by both the Stats section and the compact stream strip.
fn pipeline_status_rows(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let mut rows = Vec::new();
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
        rows.push(
            Node::new(
                format!("line:{name}"),
                make.words(name),
                What::Line {
                    value: clean(&row.value),
                    good: row.good,
                },
            )
            .with_hint(clean(&row.detail)),
        );
    }
    if s.told.is_none() {
        let info = &s.stream_info;
        let mut push = |name: &str, value: String, good: Option<bool>| {
            if !value.trim().is_empty() {
                rows.push(Node::new(
                    format!("line:{name}"),
                    make.words(name),
                    What::Line {
                        value: clean(&value),
                        good,
                    },
                ));
            }
        };
        push(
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
        push(
            "sections.stats.encoderLabel",
            encoder,
            Some(info.hardware_encode),
        );
        push(
            "sections.stats.decoderLabel",
            info.decoder_name.clone(),
            Some(info.hardware_decode),
        );
        push(
            "sections.stats.connectionLabel",
            quick::transport(s),
            Some(!s.poor_connection),
        );
    }
    rows
}

/// Classic Stats section matching `StatsSection` in `stats.tsx` and `sidebar.css`:
/// strip switch, pipeline rows with top-right Copy button, 3 full-width graphs (FPS, Bandwidth,
/// Latency), 2-column metric tiles, compact single-row horizontal host meters, and Diagnostics.
fn stats_rows(make: &Make<'_>) -> Vec<Node> {
    let s = make.s;
    let history = &s.telemetry;
    let latest = history.latest().copied().unwrap_or_default();
    let mbps = |kbps: u32| kbps as f32 / 1_000.0;

    let mut rows = vec![
        Node::new(
            "classic:stats_strip",
            make.words("sections.stats.stripLabel"),
            What::Switch {
                on: s.stats_overlay.mode != StatsOverlayMode::Off,
            },
        )
        .acting(Act::named("classic:stats_strip")),
    ];

    let copy_btn = Node::button(
        "stats:copy",
        make.words("sections.stats.copyLabel"),
        Act::Run(UiCommand::Diagnostics("copy".to_owned())),
    )
    .with_icon(icon::CLIPBOARD)
    .with_hint(make.t.t("sections.stats.copyLabel"))
    .wide(Width::Own(if s.finger_sized { 44.0 } else { 30.0 }));

    let mut pipeline = pipeline_status_rows(make);
    if !pipeline.is_empty() {
        let first = pipeline.remove(0).wide(Width::Full);
        rows.push(Node::bar("stats:head_row", vec![first, copy_btn]));
        rows.extend(pipeline);
    } else {
        rows.push(Node::bar(
            "stats:head_row",
            vec![Node::group("stats:head_pad", Vec::new()), copy_btn],
        ));
    }

    // Exact Classic graph order: FPS, Bandwidth, Latency, full width inside the section.
    let graph = |id: &str, name: &str, series: Vec<f32>, value: String| {
        Node::new(id, make.words(name), What::Graph { series, value }).wide(Width::Full)
    };
    rows.push(graph(
        "graph:fps",
        "sections.stats.fpsLabel",
        history.fps_series(),
        format!("{:.0} fps", latest.fps),
    ));
    rows.push(graph(
        "graph:bandwidth",
        "sections.stats.bandwidthLabel",
        history
            .samples()
            .iter()
            .map(|x| mbps(x.video_bitrate_kbps))
            .collect(),
        format!("{:.1} Mbps", mbps(latest.video_bitrate_kbps)),
    ));
    rows.push(graph(
        "graph:latency",
        "sections.stats.latencyLabel",
        history.latency_series(),
        quick::round_trip(latest.rtt_ms),
    ));

    // 2-column metric tiles sized to fit cleanly side by side inside the 210 px section body.
    let told_tile = |tile: &Told| {
        let value = if tile.value == "idle" {
            make.words("client.idle")
        } else {
            clean(&tile.value)
        };
        Node::new(
            format!("stat:{}", tile.key),
            clean(&tile.name),
            What::Figure {
                value,
                bad: tile.good == Some(false),
            },
        )
        .with_hint(clean(&tile.detail))
        .sharing(84.0)
    };
    let mut tiles: Vec<Node> = s
        .told
        .iter()
        .flat_map(|page| &page.tiles)
        .map(told_tile)
        .collect();
    if s.told.is_none() {
        tiles.extend(
            history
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
                    .sharing(84.0)
                }),
        );
    }
    if !tiles.is_empty() {
        rows.push(Node::group("stats:tiles", tiles));
    }

    // Compact single-row horizontal host meters.
    let told_meter = |held: &Told| {
        let name = match held.key.as_str() {
            "cpu" => "CPU",
            "gpu" => "GPU",
            "gpumem" => "VRAM",
            _ => "RAM",
        };
        Node::new(
            format!("meter:{}", held.key),
            name,
            What::Meter {
                at: held.share.unwrap_or(0.0).clamp(0.0, 1.0),
                value: clean(&held.value),
            },
        )
        .with_hint(clean(&held.detail))
        .wide(Width::Full)
    };
    let mut host: Vec<Node> = s
        .told
        .iter()
        .flat_map(|page| &page.meters)
        .map(told_meter)
        .collect();
    if s.told.is_none() {
        for (id, name, share) in [
            ("cpu", "CPU", latest.cpu_pct),
            ("gpu", "GPU", latest.gpu_pct),
            ("memory", "RAM", latest.mem_pct),
        ] {
            if share > 0.0 {
                host.push(
                    Node::new(
                        format!("meter:{id}"),
                        name,
                        What::Meter {
                            at: share / 100.0,
                            value: format!("{share:.0}%"),
                        },
                    )
                    .wide(Width::Full),
                );
            }
        }
    }
    rows.extend(host);

    rows.push(
        Node::button(
            "modal:diagnostics",
            make.words("sections.stats.diagnosticsLabel"),
            Act::named("modal:diagnostics"),
        )
        .with_icon(icon::TERMINAL)
        .with_hint(make.t.t("sections.stats.diagnosticsLabel"))
        .wide(Width::Full),
    );
    rows
}

/// The quiet top-center status strip over the stream for Classic mode: tiny pipeline status icons
/// side by side followed by compact borderless figures (value over tiny caption).
pub fn stream_strip(state: &UiState) -> (Vec<Node>, f32) {
    let make = Make::new(state);
    let latest = state.telemetry.latest().copied().unwrap_or_default();
    let pipeline = pipeline_status_rows(&make);
    let marks_code: String = pipeline
        .iter()
        .map(|row| match row.what {
            What::Line {
                good: Some(true), ..
            } => 'g',
            What::Line {
                good: Some(false), ..
            } => 'w',
            _ => 'n',
        })
        .collect();
    let mut items = Vec::new();
    let mut total_w = 20.0_f32;
    if !marks_code.is_empty() {
        let mw = marks_code.len() as f32 * 16.0 + 4.0;
        items.push(
            Node::new(
                "classic:strip_marks",
                "",
                What::Line {
                    value: marks_code,
                    good: None,
                },
            )
            .wide(Width::Own(mw)),
        );
        total_w += mw + 10.0;
    }
    // Each has the room of its usual figures at once, or the strip would change its size as they do.
    let mut push_fig = |id: &str, caption: String, value: String, bad: bool| {
        let usual = match id {
            "fps" => "000",
            "bw" => "00.0 Mbps",
            "rtt" => "000 ms",
            _ => "100%",
        };
        let val_w = value.chars().count().max(usual.len()) as f32 * 8.0;
        let cap_w = caption.chars().count() as f32 * 6.0;
        let w = val_w.max(cap_w).max(36.0) + 12.0;
        items.push(
            Node::new(format!("cstrip:{id}"), caption, What::Figure { value, bad })
                .wide(Width::Own(w)),
        );
        total_w += w + 10.0;
    };
    push_fig(
        "fps",
        make.words("sections.stats.fpsLabel"),
        format!("{:.0}", latest.fps),
        false,
    );
    push_fig(
        "bw",
        make.words("sections.stats.bandwidthLabel"),
        format!("{:.1} Mbps", latest.video_bitrate_kbps as f32 / 1_000.0),
        false,
    );
    push_fig(
        "rtt",
        make.words("sections.stats.latencyLabel"),
        quick::round_trip(latest.rtt_ms),
        latest.rtt_ms > 150.0,
    );
    if let Some(page) = &state.told {
        for meter in &page.meters {
            let cap = match meter.key.as_str() {
                "cpu" => "CPU",
                "gpu" => "GPU",
                "gpumem" => "VRAM",
                _ => "RAM",
            };
            push_fig(&meter.key, cap.to_owned(), clean(&meter.value), false);
        }
    } else {
        for (id, cap, pct) in [
            ("cpu", "CPU", latest.cpu_pct),
            ("gpu", "GPU", latest.gpu_pct),
            ("ram", "RAM", latest.mem_pct),
        ] {
            if pct > 0.0 {
                push_fig(id, cap.to_owned(), format!("{pct:.0}%"), false);
            }
        }
    }
    (items, total_w)
}

/// All collapsible sections and dialog link rows in exact classic dashboard catalog order.
pub fn sections(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let r = state.renderable();
    let viewer = state.snapshot.role == SessionRole::Viewer;
    let primary = !viewer && !state.is_secondary_display;
    let mut out = Vec::new();

    // 1. Pelorus
    if primary {
        out.extend(fold(
            state,
            &make,
            "pelorus",
            "sections.pelorus.title",
            make.tool_rows("pelorus"),
        ));
    }

    // 2. Video Settings
    if !viewer && r.video_settings {
        out.extend(fold(
            state,
            &make,
            "video",
            "sections.video.title",
            video_rows(&make),
        ));
    }

    // 3. Screen Settings
    if !viewer && r.screen_settings {
        out.extend(fold(
            state,
            &make,
            "screen",
            "sections.screen.title",
            screen_rows(&make),
        ));
    }

    // 4. Audio Settings
    if (!viewer || state.snapshot.capabilities.is_native) && r.audio_settings {
        out.extend(fold(
            state,
            &make,
            "audio",
            "sections.audio.title",
            audio_rows(&make),
        ));
    }

    // 5. Media Player
    if primary && r.media {
        out.extend(fold(
            state,
            &make,
            "media",
            "sections.media.title",
            session::media(&make),
        ));
    }

    // 6. Machine
    if primary && r.machine {
        out.extend(fold(
            state,
            &make,
            "machine",
            "sections.machine.title",
            session::machine(&make),
        ));
    }

    // 7. Stats (hidden from viewers, matching the viewer permission invariant)
    if !viewer && r.stats {
        out.extend(fold(
            state,
            &make,
            "stats",
            "sections.stats.title",
            stats_rows(&make),
        ));
    }

    // 8. Clipboard
    if primary && r.clipboard {
        out.extend(fold(
            state,
            &make,
            "clipboard",
            "sections.clipboard.title",
            session::clipboard(&make),
        ));
    }

    // 9. Files
    if primary && r.files && (r.file_upload || r.file_download) {
        let mut rows = Vec::new();
        if r.file_upload {
            rows.push(
                Node::button(
                    "files:upload_quick",
                    make.words("sections.files.uploadButton"),
                    Act::Run(UiCommand::UploadFileTo {
                        directory: String::new(),
                    }),
                )
                .with_icon(icon::UPLOAD)
                .with_hint(make.t.t("sections.files.uploadButton"))
                .wide(Width::Full),
            );
        }
        if r.file_download {
            rows.push(
                Node::button(
                    "files:open",
                    make.words("sections.files.downloadButtonTitle"),
                    Act::named("files:open"),
                )
                .with_icon(icon::FOLDER)
                .with_hint(make.t.t("sections.files.downloadButtonTitle"))
                .wide(Width::Full),
            );
        }
        out.extend(fold(state, &make, "files", "sections.files.title", rows));
    }

    // 10. Printing
    if primary {
        let mut rows = session::printing(&make);
        rows.extend(make.tool_rows("printing"));
        out.extend(fold(
            state,
            &make,
            "printing",
            "sections.printing.title",
            rows,
        ));
    }

    // 11. Apps (dialog link row)
    if primary && r.apps {
        out.push(Node::dialog_row(
            "apps:open",
            make.words("sections.apps.title"),
            make.t.t("sections.apps.openButton"),
            Act::named("apps:open"),
        ));
    }

    // 12. Sharing
    if primary && r.sharing {
        out.extend(fold(
            state,
            &make,
            "sharing",
            "sections.sharing.title",
            session::sharing(&make),
        ));
    }

    // 13. Gamepads
    if primary && r.gamepads {
        out.extend(fold(
            state,
            &make,
            "gamepads",
            "sections.gamepads.title",
            session::gamepads_rows(&make),
        ));
    }

    // 14. MIDI Devices (when host/page provides MIDI tools)
    if primary {
        out.extend(fold(
            state,
            &make,
            "midi",
            "topMenu.midi",
            make.tool_rows("midi"),
        ));
    }

    // 15. Shortcuts
    if !viewer && r.shortcuts {
        out.extend(fold(
            state,
            &make,
            "shortcuts",
            "sections.shortcuts.title",
            session::shortcuts_rows(&make),
        ));
    }

    // 15. Recording
    if primary && r.recording {
        out.extend(fold(
            state,
            &make,
            "recording",
            "recording.title",
            session::recording(&make),
        ));
    }

    out
}

/// Footer citation, credit links, and native session leave actions rendered beneath the last section.
pub fn footer(state: &UiState) -> Vec<Node> {
    let make = Make::new(state);
    let mut out = Vec::new();
    if state.snapshot.capabilities.is_native {
        let leave = super::leaving(state);
        if !leave.is_empty() {
            out.push(Node::group("classic:leave", leave));
        }
    }
    out.extend(make.tool_rows("about"));
    out
}
