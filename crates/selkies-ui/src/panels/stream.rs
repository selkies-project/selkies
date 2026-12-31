/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The settings of the stream: its picture, the desktop it shows, and its sound.

use serde_json::json;

use super::{Make, known_as};
use crate::contract::{SessionRole, UiCommand};
use crate::icons::ui as icon;
use crate::presets::QualityPreset;
use crate::rules::RESOLUTIONS;
use crate::tree::{Act, Node, Prose, What, clean};

/// Why the session runs over another transport than the one that was picked, where it does.
pub(super) fn other_transport(make: &Make<'_>) -> Option<String> {
    if !make.s.device.transport_note.is_empty() {
        return Some(clean(&make.s.device.transport_note));
    }
    let now = make.s.transport_in_use.as_ref()?;
    if now.fell_back {
        return Some(make.t.t("transport.fellBack").to_owned());
    }
    let names = [known_as(&now.picked), known_as(&now.carries)];
    let vars = [("picked", &*names[0]), ("carries", &*names[1])];
    now.is_not_offered()
        .then(|| make.t.t_fmt("client.notOffered", &vars))
}

/// The picture: presets, its format, and what it costs.
pub(super) fn video(make: &Make<'_>) -> Vec<Node> {
    let format = [
        transport(make),
        other_transport(make)
            .or_else(|| {
                let everybody = make.t.t("transport.everybody");
                transport(make).map(|_| everybody.to_owned())
            })
            .map(|says| Node::text("transport:says", says, Prose::Body)),
        make.choice("encoder", "sections.video.encoderLabel", known_as),
        make.select(
            "webcam_encoder",
            "sections.video.webcamEncoderLabel",
            |word| match word {
                "auto" => make.words("sections.media.automatic"),
                other => known_as(other),
            },
        ),
        make.switch("video_fullcolor", "sections.video.fullColorLabel", ""),
        make.switch("video_10bit", "sections.video.tenBitLabel", ""),
        Some(refresh(make)),
    ];
    let performance = [
        make.slider("framerate", "sections.video.framerateLabel"),
        make.choice(
            "rate_control_mode",
            "sections.video.rateControlLabel",
            known_as,
        ),
        make.slider("video_bitrate", "sections.video.bitrateLabel"),
        make.slider("video_crf", "sections.video.crfLabel"),
        make.slider("jpeg_quality", "sections.video.jpegQualityLabel"),
        make.switch(
            "video_streaming_mode",
            "sections.video.streamingModeLabel",
            "sections.video.streamingModeDetails",
        ),
        make.switch("use_cpu", "sections.video.useCpuLabel", ""),
        make.switch(
            "cpu_encode_threading",
            "sections.video.cpuEncodeThreadingLabel",
            "",
        ),
    ];
    let still = [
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
    ];
    let mut out: Vec<Node> = presets(make).into_iter().collect();
    out.extend(make.card(
        "format",
        "settingsSections.format",
        format.into_iter().flatten().collect(),
    ));
    out.extend(make.card(
        "performance",
        "settingsSections.performance",
        performance.into_iter().flatten().collect(),
    ));
    out.extend(make.card(
        "still",
        "client.stillPicture",
        still.into_iter().flatten().collect(),
    ));
    out
}

/// The button that brings a whole new picture, while there is one.
pub(super) fn refresh(make: &Make<'_>) -> Node {
    Node::button(
        "video:refresh",
        make.words("sections.video.refreshVideoButton"),
        Act::Run(UiCommand::RefreshVideo),
    )
    .with_hint(make.t.t("sections.video.refreshVideoTitle"))
    .disabled_if(!make.s.on("video_enabled"))
}

/// The transports the server offers, where there is a choice.
fn transport(make: &Make<'_>) -> Option<Node> {
    if !make.s.shown("transport") {
        return None;
    }
    let in_use = make.s.transport_in_use.as_ref();
    let word = in_use.map_or_else(|| make.s.word("transport"), |now| now.picked.clone());
    let now = match word {
        word if word.is_empty() => match make.s.snapshot.transport {
            crate::contract::TransportKind::WebSockets => "websockets".to_owned(),
            crate::contract::TransportKind::WebRtc => "webrtc".to_owned(),
        },
        word => word,
    };
    let picks = make
        .s
        .device
        .modes
        .iter()
        .map(|mode| {
            let says = make.of_transport(mode);
            let why = says[1];
            make.pick(
                format!("set:transport:{mode}"),
                make.with(known_as(mode), &says),
                *mode == now,
            )
            .acting(Act::Set("transport", json!(mode)))
            .disabled_if(!why.is_empty())
            .with_hint(if why.is_empty() { says[0] } else { why })
            .sharing(96.0)
        })
        .collect();
    make.choose("transport", make.words("streamingModeTitle"), picks)
}

/// What a preset sets, in short.
fn summary(preset: &QualityPreset) -> String {
    let rate = |kbps: u32| {
        if kbps >= 1_000 {
            format!("{}M", f64::from(kbps) / 1_000.0)
        } else {
            format!("{kbps}k")
        }
    };
    [
        preset
            .chroma_444
            .filter(|&on| on)
            .map(|_| "4:4:4".to_owned()),
        preset.ten_bit.filter(|&on| on).map(|_| "10-bit".to_owned()),
        preset.video_bitrate_kbps.map(rate),
        preset.crf.map(|crf| format!("CRF {crf}")),
        preset.framerate.map(|fps| format!("{fps} fps")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" \u{b7} ")
}

/// The quality presets, or nothing without any.
pub(super) fn presets(make: &Make<'_>) -> Option<Node> {
    let mut picks = Vec::new();
    for preset in &make.s.presets.presets {
        let on = make.s.active_preset_id.as_ref() == Some(&preset.id);
        let (label, hint) = preset.words(make.t);
        picks.push(
            make.pick(format!("preset:{}", preset.id), clean(label), on)
                .with_sub(summary(preset))
                .with_hint(clean(hint))
                .with_icon(match picks.len() % 4 {
                    0 => icon::SPARKLE,
                    1 => icon::SLIDERS,
                    2 => icon::WIFI,
                    _ => icon::PLAY,
                })
                .sharing(150.0),
        );
    }
    let choice = make.choose("preset", "", picks)?;
    let mut card = make.card("presets", "presets.title", vec![choice])?;
    card.width = crate::tree::Width::Full;
    Some(card)
}

/// The desktop's size, what is shown of it, and its second screen.
pub(super) fn display(make: &Make<'_>) -> Vec<Node> {
    let mut shown: Vec<Node> = [
        make.select("scaling_dpi", "sections.screen.uiScalingLabel", |dpi| {
            format!("{:.0}%", dpi.parse::<f64>().unwrap_or(96.0) / 96.0 * 100.0)
        }),
        make.switch("hidpi", "sections.screen.hidpiLabel", ""),
        make.switch("anti_aliasing", "sections.screen.antiAliasingLabel", ""),
        make.switch(
            "force_aligned_resolution",
            "sections.screen.forceAlignedResolutionLabel",
            "sections.screen.forceAlignedResolutionDetails",
        ),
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
    ]
    .into_iter()
    .flatten()
    .collect();
    if make.s.renderable().second_screen && !make.s.is_secondary_display {
        let mut add = Node::button(
            "display2:open_picker",
            make.words("sections.screen.addScreenButton"),
            Act::named("display2:open_picker"),
        )
        .with_hint(make.t.t("sections.screen.addScreenTitle"))
        .with_icon(icon::MONITOR);
        if let Some((open, most)) = make.s.screens
            && open >= most
        {
            add.disabled = true;
            add.hint = make
                .t
                .t_fmt("screens.allOpen", &[("count", &most.to_string())]);
        }
        shown.push(add);
    }
    let mut size = Vec::new();
    if make.s.shown("resolution") {
        size.push(resolution(make));
        size.extend(typed_size(make));
    }
    size.extend(make.switch(
        "scaleLocallyManual",
        "sections.screen.scaleLocallyLabel",
        "",
    ));
    let mut out: Vec<Node> = make
        .tools("displays", "sections.screen.displaySwitcherTitle")
        .into_iter()
        .collect();
    out.extend(make.card("display", "settingsSections.display", shown));
    out.extend(
        make.card("resolution", "settingsSections.resolution", size)
            .map(|card| {
                let latest = &make.s.snapshot.telemetry;
                if latest.width > 0 {
                    card.with_sub(format!("{}x{}", latest.width, latest.height))
                } else {
                    card
                }
            }),
    );
    out
}

/// The sizes the desktop can be set to.
pub(super) fn resolution(make: &Make<'_>) -> Node {
    let context = make.s.context();
    let now = if context.manual_resolution {
        format!("{}x{}", context.width, context.height)
    } else {
        String::new()
    };
    let window = make.words("sections.screen.resetButton");
    let mut picks = vec![make.pick(
        "set:resolution:auto".to_owned(),
        window.clone(),
        now.is_empty(),
    )];
    picks.extend(
        RESOLUTIONS
            .iter()
            .map(|&size| make.pick(format!("set:resolution:{size}"), size, now == size)),
    );
    let value = if now.is_empty() { window } else { now };
    make.list(
        "list:resolution",
        make.words("sections.screen.presetLabel"),
        value,
        picks,
    )
}

/// Where a size that is not in the list is typed.
fn typed_size(make: &Make<'_>) -> [Node; 3] {
    let apply = Act::named("size:apply");
    let side = |id: &str, name: &str, example: &str| {
        Node::field(id, make.words(name), make.s.text(id), apply.clone())
            .saying_while_empty(make.t.t(example))
            // Under 200 a field has no room for its name, which here tells the two apart.
            .sharing(200.0)
    };
    [
        side(
            "size:width",
            "sections.screen.widthLabel",
            "sections.screen.widthPlaceholder",
        ),
        side(
            "size:height",
            "sections.screen.heightLabel",
            "sections.screen.heightPlaceholder",
        ),
        Node::button(
            "size:apply",
            make.words("sections.screen.setManualButton"),
            apply.clone(),
        )
        .disabled_if(make.s.typed_size().is_none())
        .sharing(230.0),
    ]
}

/// The sound's quality and the devices it comes from and goes to. A viewer has what is of this device
/// alone: the volume, and where the sound goes.
pub(super) fn audio(make: &Make<'_>) -> Vec<Node> {
    let r = make.s.renderable();
    let controls = make.s.snapshot.role != SessionRole::Viewer;
    let mut quality = Vec::new();
    if r.audio_toggle {
        quality.extend(make.slider("audio_volume", "audio.volume"));
        quality.extend(make.switch("audio_muted", "audio.mute", ""));
    }
    if controls {
        let codec = |word: &str| match word {
            "opus" => "Opus".to_owned(),
            "pcm" => "PCM".to_owned(),
            other => clean(other),
        };
        if let Some(codecs) = make.choice("audio_codec", "sections.audio.codecLabel", codec) {
            // It is everybody's, which has to be seen before it is pressed.
            let says = make.t.t("sections.audio.codecDetails");
            quality.push(codecs);
            quality.push(Node::text("audio_codec:says", says, Prose::Body));
        }
        quality.extend(make.slider("audio_bitrate", "sections.audio.bitrateLabel"));
        let buffer = make.slider("audio_target_buffer_ms", "sections.audio.bufferSizeLabel");
        let risky = buffer.is_some() && make.s.buffer_is_risky();
        quality.extend(
            buffer.map(|node| node.with_hint(make.t.t("sections.audio.bufferSizeDetails"))),
        );
        if risky {
            let says = make.t.t("client.bufferRisk");
            quality.push(Node::text("audio_buffer:says", says, Prose::Body));
        }
        quality.extend(make.switch(
            "audio_low_latency_hint",
            "sections.audio.lowLatencyHintLabel",
            "sections.audio.lowLatencyHintDetails",
        ));
    }
    let mut out: Vec<Node> = make
        .card("quality", "settingsSections.quality", quality)
        .into_iter()
        .collect();
    out.extend(make.card("devices", "settingsSections.devices", devices(make)));
    out
}

/// The pickers of the microphone and the speakers.
pub(super) fn devices(make: &Make<'_>) -> Vec<Node> {
    let held = &make.s.audio_devices;
    let default = make.words("audio.defaultDevice");
    let picker = |kind: &str, name: &str, list: &[crate::state::AudioDeviceEntry], now: &str| {
        // One that was picked and is gone plays on the system's own until it is back.
        let picked = list.iter().find(|d| d.id == now);
        let own = make.pick(
            format!("set:audio_{kind}:"),
            default.clone(),
            picked.is_none(),
        );
        let others = list.iter().map(|d| {
            make.pick(
                format!("set:audio_{kind}:{}", d.id),
                clean(&d.label),
                d.id == now,
            )
        });
        let picks: Vec<Node> = std::iter::once(own).chain(others).collect();
        let value = picked.map_or_else(|| default.clone(), |d| clean(&d.label));
        make.list(
            &format!("list:audio_{kind}"),
            make.words(name),
            value,
            picks,
        )
    };
    let mut out = Vec::new();
    if !held.error.is_empty() {
        out.push(Node::text("audio:error", clean(&held.error), Prose::Alarm));
    }
    if make.s.shown("audio_input") && make.s.snapshot.role != SessionRole::Viewer {
        out.push(
            picker(
                "input",
                "sections.audio.inputLabel",
                &held.inputs,
                &held.selected_input,
            )
            .with_icon(icon::MIC),
        );
    }
    if make.s.device.speakers {
        out.push(
            picker(
                "output",
                "sections.audio.outputLabel",
                &held.outputs,
                &held.selected_output,
            )
            .with_icon(icon::SPEAKER),
        );
    } else {
        out.push(Node::text(
            "audio:no_output_choice",
            make.t.t("sections.audio.outputNotSupported"),
            Prose::Body,
        ));
    }
    out
}

/// The streams as buttons that stay down while they run. Who only looks on has none, and a server may
/// have none shown, but for what the session has of this device: only the button closes that.
pub(super) fn streams(make: &Make<'_>) -> Vec<Node> {
    use crate::contract::StreamKind::{Audio, Gamepad, Microphone, Video};
    let r = make.s.renderable();
    if make.s.is_secondary_display {
        return Vec::new();
    }
    let all = r.core_buttons && make.s.snapshot.role != SessionRole::Viewer;
    let native = make.s.snapshot.capabilities.is_native;
    let on = |key: &str| make.s.on(key);
    let taken = |key: &str| native && on(key);
    let mut out = Vec::new();
    let mut add = |shown: bool,
                   id: &str,
                   name: &str,
                   hint_key: &str,
                   on: bool,
                   mark: &'static str,
                   act: Act| {
        if shown {
            let mut chip = Node::chip(id, make.words(name), on, act)
                .with_icon(mark)
                .with_hint(make.t.t(hint_key))
                .sharing(76.0);
            // It can still be turned off.
            if id == "stream:webcam" && !r.host_webcam {
                chip = chip
                    .with_hint(make.t.t("buttons.webcamMissing"))
                    .disabled_if(!on);
            }
            out.push(chip);
        }
    };
    let video = on("video_enabled");
    add(
        all && r.video_toggle,
        "stream:video",
        "settingsTabs.video",
        if video {
            "buttons.videoStreamDisableTitle"
        } else {
            "buttons.videoStreamEnableTitle"
        },
        video,
        icon::MONITOR,
        Act::Stream(Video, !video),
    );
    let audio = on("audio_enabled");
    add(
        all && r.audio_toggle,
        "stream:audio",
        "settingsTabs.audio",
        if audio {
            "buttons.audioStreamDisableTitle"
        } else {
            "buttons.audioStreamEnableTitle"
        },
        audio,
        icon::SPEAKER,
        Act::Stream(Audio, !audio),
    );
    let mic = on("microphone_enabled");
    add(
        (all && r.microphone_toggle) || taken("microphone_enabled"),
        "stream:microphone",
        "client.microphone",
        if mic {
            "buttons.microphoneDisableTitle"
        } else {
            "buttons.microphoneEnableTitle"
        },
        mic,
        icon::MIC,
        Act::Stream(Microphone, !mic),
    );
    let webcam = all && r.webcam_toggle && make.s.device.webcam;
    let webcam_on = on("webcam_enabled");
    add(
        webcam || taken("webcam_enabled"),
        "stream:webcam",
        "topMenu.webcam",
        if webcam_on {
            "buttons.webcamDisableTitle"
        } else {
            "buttons.webcamEnableTitle"
        },
        webcam_on,
        icon::WEBCAM,
        Act::Flip("webcam_enabled"),
    );
    let pad = on("gamepad_enabled");
    add(
        all && r.gamepad_toggle,
        "stream:gamepad",
        "client.gamepad",
        if pad {
            "buttons.gamepadDisableTitle"
        } else {
            "buttons.gamepadEnableTitle"
        },
        pad,
        icon::GAMEPAD,
        Act::Stream(Gamepad, !pad),
    );
    // What a page alone can hand the session.
    let own = make.s.page_tools.iter();
    let own = own.filter(|tool| tool.card == "streams");
    let own = own.filter(|tool| all || (native && tool.on == Some(true)));
    out.extend(own.map(|tool| {
        let act = Act::Run(UiCommand::PageTool(tool.id.clone()));
        let on = tool.on == Some(true);
        let mark = if tool.id == "stream:midi" {
            icon::PIANO
        } else {
            ""
        };
        let hint = if tool.id == "stream:midi" {
            make.t.t(if on {
                "buttons.midiDisableTitle"
            } else {
                "buttons.midiEnableTitle"
            })
        } else {
            ""
        };
        Node::chip(format!("tool:{}", tool.id), clean(&tool.name), on, act)
            .with_icon(mark)
            .with_hint(hint)
            .sharing(76.0)
    }));
    // The input stands after the streams.
    if let Some(at) = out.iter().position(|node| node.id == "stream:gamepad") {
        let pad = out.remove(at);
        out.push(pad);
    }
    out
}

/// A slider that belongs to no setting.
pub(super) fn track(id: &str, name: String, at: f32, step: f32, value: String) -> Node {
    Node::new(
        id,
        name,
        What::Slider {
            at: at.clamp(0.0, 1.0),
            step,
            value,
        },
    )
    .acting(Act::named(id))
}
