/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Declarative catalog of every Selkies UI control across all 10 categories.
//!
//! [`CONTROL_CATALOG`] is the single source of truth shared by VECTOR-01's Knob Matrix and
//! Command Palette, AURA's floating panels, TACTILE's control deck, and PULSE's quick drawer.
//! [`filter_controls`] narrows the catalog by category, search query, active transport, host
//! [`ClientCapabilities`], and secondary-display scoping so every shell stays consistent without
//! duplicating capability or transport checks.

use serde::{Deserialize, Serialize};

use crate::contract::{ClientCapabilities, TransportKind};
use crate::i18n::{Locale, Translator};

/// Top-level functional category grouping controls in tabs, drawers, and the Knob Matrix.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlCategory {
    /// Video codec, bitrate, frame rate, CRF, color depth, and paint-over controls.
    Video,
    /// Resolution, scaling, HiDPI, fullscreen, multi-display, and Seamless controls.
    Display,
    /// Audio stream toggle, bitrate, volume, mute, speaker, and microphone controls.
    Audio,
    /// Webcam uplink and remote MPRIS media-player controls.
    Media,
    /// Gaming mode, pointer lock, raw motion, trackpad, touch, IME, soft keys, and macOS remaps.
    Input,
    /// Physical gamepad forwarding, rumble, and touch-gamepad profiles.
    Gamepad,
    /// Remote application launcher, Pelorus agent, virtual machine actions, and session lifecycle.
    Workspace,
    /// File transfer, file portal, printing, and clipboard synchronization controls.
    Files,
    /// Session sharing links, viewer input/gamepad grants, and recording controls.
    Collaboration,
    /// Live performance readouts, OSD level, diagnostics, transport, shell, theme, and presets.
    Telemetry,
}

impl ControlCategory {
    /// All 10 control categories in canonical UI tab order.
    pub const ALL: [ControlCategory; 10] = [
        ControlCategory::Video,
        ControlCategory::Display,
        ControlCategory::Audio,
        ControlCategory::Media,
        ControlCategory::Input,
        ControlCategory::Gamepad,
        ControlCategory::Workspace,
        ControlCategory::Files,
        ControlCategory::Collaboration,
        ControlCategory::Telemetry,
    ];

    /// Terse i18n lookup key for this category's display title.
    pub const fn label_key(self) -> &'static str {
        match self {
            ControlCategory::Video => "sections.video.title",
            ControlCategory::Display => "sections.screen.title",
            ControlCategory::Audio => "sections.audio.title",
            ControlCategory::Media => "sections.media.title",
            ControlCategory::Input => "category.input",
            ControlCategory::Gamepad => "sections.gamepads.title",
            ControlCategory::Workspace => "category.workspace",
            ControlCategory::Files => "sections.files.title",
            ControlCategory::Collaboration => "category.collaboration",
            ControlCategory::Telemetry => "sections.stats.title",
        }
    }
}

/// Interactive widget presentation rendered for a [`ControlSpec`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ControlWidgetKind {
    /// Boolean on/off switch.
    Toggle,
    /// Stepped or continuous numeric slider with display unit.
    Slider {
        /// Inclusive lower bound.
        min: f64,
        /// Inclusive upper bound.
        max: f64,
        /// Increment step.
        step: f64,
        /// Short unit label (for example `"kbps"`, `"fps"`, `"%"`, or `""`).
        unit: &'static str,
    },
    /// Discrete selector over a fixed list of option identifiers.
    Select {
        /// Static option identifiers.
        options: &'static [&'static str],
    },
    /// One-shot trigger button.
    Action,
    /// Non-editable status or telemetry readout.
    Readout,
    /// Text or numeric input field.
    TextInput,
}

/// Transport protocol constraint for a [`ControlSpec`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportSupport {
    /// Available on both WebSockets and WebRTC transports.
    Both,
    /// Available only on the WebSockets transport (for example JPEG stripe quality).
    WebSocketsOnly,
    /// Available only on the WebRTC transport.
    WebRtcOnly,
}

impl TransportSupport {
    /// Returns `true` when this support constraint admits `transport`.
    pub const fn matches(self, transport: TransportKind) -> bool {
        match self {
            TransportSupport::Both => true,
            TransportSupport::WebSocketsOnly => matches!(transport, TransportKind::WebSockets),
            TransportSupport::WebRtcOnly => matches!(transport, TransportKind::WebRtc),
        }
    }
}

/// Metadata entry describing one user-facing Selkies control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlSpec {
    /// Stable dotted ASCII control identifier.
    pub id: &'static str,
    /// Functional category this control belongs to.
    pub category: ControlCategory,
    /// Terse i18n lookup key for the control's label.
    pub label_key: &'static str,
    /// Interactive widget type.
    pub widget: ControlWidgetKind,
    /// Transport protocol availability.
    pub transport: TransportSupport,
    /// Whether the control is scoped per display (`_display2`).
    pub per_display: bool,
    /// Whether the control requires a native client binary (`caps.is_native`).
    pub native_only: bool,
    /// Whether the control is hidden on mobile touch platforms (`!caps.is_mobile`).
    pub desktop_only: bool,
    /// Backing server/storage setting key, if any.
    pub setting_key: Option<&'static str>,
}

const ENCODER_OPTIONS: &[&str] = &[
    "x264enc", "h264enc", "h265enc", "av1enc", "vp8enc", "vp9enc", "jpeg",
];
const WEBCAM_ENCODER_OPTIONS: &[&str] = &["h264", "vp8", "vp9", "av1"];
const RATE_CONTROL_OPTIONS: &[&str] = &["cbr", "vbr"];
const RESOLUTION_PRESET_OPTIONS: &[&str] = &["1280x720", "1920x1080", "2560x1440", "3840x2160"];
const DEVICE_OPTIONS: &[&str] = &["default"];
const IME_PREEDIT_OPTIONS: &[&str] = &["remote", "page"];
const TOUCH_GAMEPAD_OPTIONS: &[&str] = &["off", "8bit", "16bit", "modern"];
const PERF_OSD_OPTIONS: &[&str] = &["off", "compact_fps", "telemetry_bar", "full_graph"];
const TRANSPORT_OPTIONS: &[&str] = &["websockets", "webrtc"];
const SHELL_OPTIONS: &[&str] = &["tactile", "aura", "vector01", "pulse"];
const PRESET_OPTIONS: &[&str] = &[
    "placeholder_crisp",
    "placeholder_balanced",
    "placeholder_low_bandwidth",
    "placeholder_cinema",
];

/// Complete audited catalog of Selkies controls across all 10 categories.
pub const CONTROL_CATALOG: &[ControlSpec] = &[
    // --- Video (17) ---
    ControlSpec {
        id: "video.stream_toggle",
        category: ControlCategory::Video,
        label_key: "buttons.videoStreamEnableTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "video.encoder",
        category: ControlCategory::Video,
        label_key: "sections.video.encoderLabel",
        widget: ControlWidgetKind::Select {
            options: ENCODER_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("encoder"),
    },
    ControlSpec {
        id: "video.bitrate",
        category: ControlCategory::Video,
        label_key: "sections.video.bitrateLabel",
        widget: ControlWidgetKind::Slider {
            min: 500.0,
            max: 50_000.0,
            step: 500.0,
            unit: "kbps",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_bitrate"),
    },
    ControlSpec {
        id: "video.framerate",
        category: ControlCategory::Video,
        label_key: "sections.video.framerateLabel",
        widget: ControlWidgetKind::Slider {
            min: 8.0,
            max: 240.0,
            step: 1.0,
            unit: "fps",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("framerate"),
    },
    ControlSpec {
        id: "video.crf",
        category: ControlCategory::Video,
        label_key: "sections.video.crfLabel",
        widget: ControlWidgetKind::Slider {
            min: 0.0,
            max: 51.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_crf"),
    },
    ControlSpec {
        id: "video.rate_control",
        category: ControlCategory::Video,
        label_key: "sections.video.rateControlLabel",
        widget: ControlWidgetKind::Select {
            options: RATE_CONTROL_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("rate_control_mode"),
    },
    ControlSpec {
        id: "video.chroma_444",
        category: ControlCategory::Video,
        label_key: "sections.video.fullColorLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_fullcolor"),
    },
    ControlSpec {
        id: "video.ten_bit",
        category: ControlCategory::Video,
        label_key: "sections.video.tenBitLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_10bit"),
    },
    ControlSpec {
        id: "video.streaming_mode",
        category: ControlCategory::Video,
        label_key: "sections.video.streamingModeLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_streaming_mode"),
    },
    ControlSpec {
        id: "video.use_cpu",
        category: ControlCategory::Video,
        label_key: "sections.video.useCpuLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("use_cpu"),
    },
    ControlSpec {
        id: "video.cpu_encode_threading",
        category: ControlCategory::Video,
        label_key: "sections.video.cpuEncodeThreadingLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("cpu_encode_threading"),
    },
    ControlSpec {
        id: "video.paint_over",
        category: ControlCategory::Video,
        label_key: "sections.video.usePaintOverQualityLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("use_paint_over_quality"),
    },
    ControlSpec {
        id: "video.paintover_crf",
        category: ControlCategory::Video,
        label_key: "sections.video.paintoverCrfLabel",
        widget: ControlWidgetKind::Slider {
            min: 0.0,
            max: 51.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_paintover_crf"),
    },
    ControlSpec {
        id: "video.paintover_burst_frames",
        category: ControlCategory::Video,
        label_key: "sections.video.paintoverBurstLabel",
        widget: ControlWidgetKind::Slider {
            min: 1.0,
            max: 30.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_paintover_burst_frames"),
    },
    ControlSpec {
        id: "video.lossless_still",
        category: ControlCategory::Video,
        label_key: "sections.video.losslessStillLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("video_lossless_still"),
    },
    ControlSpec {
        id: "video.jpeg_quality",
        category: ControlCategory::Video,
        label_key: "sections.video.jpegQualityLabel",
        widget: ControlWidgetKind::Slider {
            min: 1.0,
            max: 100.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::WebSocketsOnly,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("jpeg_quality"),
    },
    ControlSpec {
        id: "video.paintover_jpeg_quality",
        category: ControlCategory::Video,
        label_key: "sections.video.paintOverJpegQualityLabel",
        widget: ControlWidgetKind::Slider {
            min: 1.0,
            max: 100.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::WebSocketsOnly,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("paint_over_jpeg_quality"),
    },
    // --- Display (14) ---
    ControlSpec {
        id: "display.resolution_preset",
        category: ControlCategory::Display,
        label_key: "sections.screen.presetLabel",
        widget: ControlWidgetKind::Select {
            options: RESOLUTION_PRESET_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("manual_resolution"),
    },
    ControlSpec {
        id: "display.manual_width",
        category: ControlCategory::Display,
        label_key: "sections.screen.widthLabel",
        widget: ControlWidgetKind::TextInput,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("manual_width"),
    },
    ControlSpec {
        id: "display.manual_height",
        category: ControlCategory::Display,
        label_key: "sections.screen.heightLabel",
        widget: ControlWidgetKind::TextInput,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("manual_height"),
    },
    ControlSpec {
        id: "display.apply_manual_resolution",
        category: ControlCategory::Display,
        label_key: "sections.screen.setManualButton",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("manual_resolution"),
    },
    ControlSpec {
        id: "display.reset_resolution",
        category: ControlCategory::Display,
        label_key: "sections.screen.resetButton",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("manual_resolution"),
    },
    ControlSpec {
        id: "display.scale_locally",
        category: ControlCategory::Display,
        label_key: "sections.screen.scaleLocallyLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("scaleLocallyManual"),
    },
    ControlSpec {
        id: "display.ui_scaling",
        category: ControlCategory::Display,
        label_key: "sections.screen.uiScalingLabel",
        widget: ControlWidgetKind::Slider {
            min: 96.0,
            max: 288.0,
            step: 24.0,
            unit: "dpi",
        },
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("scaling_dpi"),
    },
    ControlSpec {
        id: "display.hidpi",
        category: ControlCategory::Display,
        label_key: "sections.screen.hidpiLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("use_css_scaling"),
    },
    ControlSpec {
        id: "display.anti_aliasing",
        category: ControlCategory::Display,
        label_key: "sections.screen.antiAliasingLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("anti_aliasing"),
    },
    ControlSpec {
        id: "display.force_aligned_resolution",
        category: ControlCategory::Display,
        label_key: "sections.screen.forceAlignedResolutionLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("force_aligned_resolution"),
    },
    ControlSpec {
        id: "display.fullscreen",
        category: ControlCategory::Display,
        label_key: "fullscreenTitle",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "display.seamless_mode",
        category: ControlCategory::Display,
        label_key: "display.seamless",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: true,
        desktop_only: true,
        setting_key: None,
    },
    ControlSpec {
        id: "display.multi_display_add",
        category: ControlCategory::Display,
        label_key: "sections.screen.addScreenButton",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("second_screen"),
    },
    ControlSpec {
        id: "display.hide_on_blur",
        category: ControlCategory::Display,
        label_key: "sections.screen.hideOnBlurLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("hide_on_blur"),
    },
    // --- Audio (7) ---
    ControlSpec {
        id: "audio.stream_toggle",
        category: ControlCategory::Audio,
        label_key: "buttons.audioStreamEnableTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("audio_enabled"),
    },
    ControlSpec {
        id: "audio.bitrate",
        category: ControlCategory::Audio,
        label_key: "sections.audio.bitrateLabel",
        widget: ControlWidgetKind::Slider {
            min: 32.0,
            max: 512.0,
            step: 32.0,
            unit: "kbps",
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("audio_bitrate"),
    },
    ControlSpec {
        id: "audio.volume",
        category: ControlCategory::Audio,
        label_key: "audio.volume",
        widget: ControlWidgetKind::Slider {
            min: 0.0,
            max: 100.0,
            step: 1.0,
            unit: "%",
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "audio.mute",
        category: ControlCategory::Audio,
        label_key: "audio.mute",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "audio.output_device",
        category: ControlCategory::Audio,
        label_key: "sections.audio.outputLabel",
        widget: ControlWidgetKind::Select {
            options: DEVICE_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "audio.input_device",
        category: ControlCategory::Audio,
        label_key: "sections.audio.inputLabel",
        widget: ControlWidgetKind::Select {
            options: DEVICE_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "audio.microphone_toggle",
        category: ControlCategory::Audio,
        label_key: "buttons.microphoneEnableTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("microphone_enabled"),
    },
    // --- Media (9) ---
    ControlSpec {
        id: "media.webcam_toggle",
        category: ControlCategory::Media,
        label_key: "buttons.webcamEnableTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("webcam_enabled"),
    },
    ControlSpec {
        id: "media.webcam_encoder",
        category: ControlCategory::Media,
        label_key: "sections.video.webcamEncoderLabel",
        widget: ControlWidgetKind::Select {
            options: WEBCAM_ENCODER_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("webcam_encoder"),
    },
    ControlSpec {
        id: "media.mpris_play_pause",
        category: ControlCategory::Media,
        label_key: "sections.media.play",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_player"),
    },
    ControlSpec {
        id: "media.mpris_stop",
        category: ControlCategory::Media,
        label_key: "sections.media.stop",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_player"),
    },
    ControlSpec {
        id: "media.mpris_previous",
        category: ControlCategory::Media,
        label_key: "sections.media.previous",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_player"),
    },
    ControlSpec {
        id: "media.mpris_next",
        category: ControlCategory::Media,
        label_key: "sections.media.next",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_player"),
    },
    ControlSpec {
        id: "media.mpris_volume",
        category: ControlCategory::Media,
        label_key: "sections.media.volumeLabel",
        widget: ControlWidgetKind::Slider {
            min: 0.0,
            max: 100.0,
            step: 1.0,
            unit: "%",
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_player"),
    },
    ControlSpec {
        id: "media.mpris_artwork",
        category: ControlCategory::Media,
        label_key: "sections.media.artworkLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("media_artwork"),
    },
    ControlSpec {
        id: "media.mpris_keys",
        category: ControlCategory::Media,
        label_key: "sections.media.keysLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("media_keys"),
    },
    // --- Input (14) ---
    ControlSpec {
        id: "input.gaming_mode",
        category: ControlCategory::Input,
        label_key: "gamingModeTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: None,
    },
    ControlSpec {
        id: "input.pointer_lock",
        category: ControlCategory::Input,
        label_key: "control.pointerLock",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: None,
    },
    ControlSpec {
        id: "input.raw_pointer_motion",
        category: ControlCategory::Input,
        label_key: "sections.screen.rawPointerMotionLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("raw_pointer_motion"),
    },
    ControlSpec {
        id: "input.browser_cursors",
        category: ControlCategory::Input,
        label_key: "sections.screen.useNativeCursorStylesLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: true,
        native_only: false,
        desktop_only: false,
        setting_key: Some("use_browser_cursors"),
    },
    ControlSpec {
        id: "input.trackpad_mode",
        category: ControlCategory::Input,
        label_key: "trackpadModeTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "input.touch_scroll",
        category: ControlCategory::Input,
        label_key: "touchScrollTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "input.trackpad_speed",
        category: ControlCategory::Input,
        label_key: "trackpadSpeedLabel",
        widget: ControlWidgetKind::Slider {
            min: 1.0,
            max: 10.0,
            step: 1.0,
            unit: "",
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "input.soft_keys",
        category: ControlCategory::Input,
        label_key: "keyPalette.title",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "input.keyboard_button",
        category: ControlCategory::Input,
        label_key: "keyboardButtonToggleTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "input.keyboard_keys_only",
        category: ControlCategory::Input,
        label_key: "sections.screen.keyboardKeysOnlyLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("keyboard_keys_only"),
    },
    ControlSpec {
        id: "input.ime_preedit",
        category: ControlCategory::Input,
        label_key: "sections.screen.preeditOnPageLabel",
        widget: ControlWidgetKind::Select {
            options: IME_PREEDIT_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("ime_preedit"),
    },
    ControlSpec {
        id: "input.mac_cmd_as_ctrl",
        category: ControlCategory::Input,
        label_key: "sections.screen.macCmdAsCtrlLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("mac_cmd_as_ctrl"),
    },
    ControlSpec {
        id: "input.mac_ctrl_click_as_right_click",
        category: ControlCategory::Input,
        label_key: "sections.screen.macCtrlClickAsRightClickLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("mac_ctrl_click_as_right_click"),
    },
    ControlSpec {
        id: "input.mac_option_as_alt",
        category: ControlCategory::Input,
        label_key: "sections.screen.macOptionAsAltLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: true,
        setting_key: Some("mac_option_as_alt"),
    },
    // --- Gamepad (3) ---
    ControlSpec {
        id: "gamepad.enable",
        category: ControlCategory::Gamepad,
        label_key: "buttons.gamepadEnableTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("gamepad_enabled"),
    },
    ControlSpec {
        id: "gamepad.rumble",
        category: ControlCategory::Gamepad,
        label_key: "sections.gamepads.rumbleActiveLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "gamepad.touch_profile",
        category: ControlCategory::Gamepad,
        label_key: "control.touchGamepadProfile",
        widget: ControlWidgetKind::Select {
            options: TOUCH_GAMEPAD_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    // --- Workspace (6) ---
    ControlSpec {
        id: "workspace.apps",
        category: ControlCategory::Workspace,
        label_key: "sections.apps.title",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("ui_sidebar_show_apps"),
    },
    ControlSpec {
        id: "workspace.pelorus",
        category: ControlCategory::Workspace,
        label_key: "pelorus.title",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("pelorus"),
    },
    ControlSpec {
        id: "workspace.vm_ctrl_alt_del",
        category: ControlCategory::Workspace,
        label_key: "control.vmCtrlAltDel",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("vm_controls"),
    },
    ControlSpec {
        id: "workspace.vm_reset",
        category: ControlCategory::Workspace,
        label_key: "sections.machine.reset",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("vm_controls"),
    },
    ControlSpec {
        id: "workspace.vm_power",
        category: ControlCategory::Workspace,
        label_key: "sections.machine.power",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("vm_controls"),
    },
    ControlSpec {
        id: "workspace.disconnect",
        category: ControlCategory::Workspace,
        label_key: "hub.disconnect",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    // --- Files (9) ---
    ControlSpec {
        id: "files.upload",
        category: ControlCategory::Files,
        label_key: "sections.files.uploadButton",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("ui_sidebar_show_files"),
    },
    ControlSpec {
        id: "files.download",
        category: ControlCategory::Files,
        label_key: "sections.files.downloadButtonTitle",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("ui_sidebar_show_files"),
    },
    ControlSpec {
        id: "files.portal",
        category: ControlCategory::Files,
        label_key: "control.filePortal",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("ui_sidebar_show_files"),
    },
    ControlSpec {
        id: "files.print",
        category: ControlCategory::Files,
        label_key: "sections.printing.printButton",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "files.print_automatic",
        category: ControlCategory::Files,
        label_key: "sections.printing.automaticLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "clipboard.send",
        category: ControlCategory::Files,
        label_key: "sections.clipboard.upLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("clipboard_send"),
    },
    ControlSpec {
        id: "clipboard.receive",
        category: ControlCategory::Files,
        label_key: "sections.clipboard.downLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("clipboard_receive"),
    },
    ControlSpec {
        id: "clipboard.binary",
        category: ControlCategory::Files,
        label_key: "sections.clipboard.binaryModeLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_binary_clipboard"),
    },
    ControlSpec {
        id: "clipboard.seamless",
        category: ControlCategory::Files,
        label_key: "sections.clipboard.seamlessLabel",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("clipboard_seamless"),
    },
    // --- Collaboration (5) ---
    ControlSpec {
        id: "collab.share_links",
        category: ControlCategory::Collaboration,
        label_key: "sharing.shareLinksTitle",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_sharing"),
    },
    ControlSpec {
        id: "collab.viewer_grants",
        category: ControlCategory::Collaboration,
        label_key: "grants.title",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_collab"),
    },
    ControlSpec {
        id: "collab.grant_input",
        category: ControlCategory::Collaboration,
        label_key: "grants.input",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_collab"),
    },
    ControlSpec {
        id: "collab.grant_gamepad",
        category: ControlCategory::Collaboration,
        label_key: "grants.gamepad",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_collab"),
    },
    ControlSpec {
        id: "collab.recording",
        category: ControlCategory::Collaboration,
        label_key: "recording.title",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_recording"),
    },
    // --- Telemetry (10) ---
    ControlSpec {
        id: "telemetry.fps",
        category: ControlCategory::Telemetry,
        label_key: "sections.stats.fpsLabel",
        widget: ControlWidgetKind::Readout,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.latency",
        category: ControlCategory::Telemetry,
        label_key: "sections.stats.latencyLabel",
        widget: ControlWidgetKind::Readout,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.bandwidth",
        category: ControlCategory::Telemetry,
        label_key: "sections.stats.bandwidthLabel",
        widget: ControlWidgetKind::Readout,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.perf_osd",
        category: ControlCategory::Telemetry,
        label_key: "osd.title",
        widget: ControlWidgetKind::Select {
            options: PERF_OSD_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.export_diagnostics",
        category: ControlCategory::Telemetry,
        label_key: "sections.stats.diagnosticsLabel",
        widget: ControlWidgetKind::Action,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.transport_switch",
        category: ControlCategory::Telemetry,
        label_key: "transport.title",
        widget: ControlWidgetKind::Select {
            options: TRANSPORT_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: Some("enable_dual_mode"),
    },
    ControlSpec {
        id: "telemetry.shell_switch",
        category: ControlCategory::Telemetry,
        label_key: "shell.title",
        widget: ControlWidgetKind::Select {
            options: SHELL_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.theme",
        category: ControlCategory::Telemetry,
        label_key: "toggleThemeTitle",
        widget: ControlWidgetKind::Toggle,
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.translucency",
        category: ControlCategory::Telemetry,
        label_key: "theme.translucency",
        widget: ControlWidgetKind::Slider {
            min: 0.0,
            max: 100.0,
            step: 5.0,
            unit: "%",
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
    ControlSpec {
        id: "telemetry.presets",
        category: ControlCategory::Telemetry,
        label_key: "presets.title",
        widget: ControlWidgetKind::Select {
            options: PRESET_OPTIONS,
        },
        transport: TransportSupport::Both,
        per_display: false,
        native_only: false,
        desktop_only: false,
        setting_key: None,
    },
];

/// Filters [`CONTROL_CATALOG`] for tabs, VECTOR-01's Knob Matrix, and the Command Palette.
///
/// Enforces category matching, case-insensitive substring matching over control ID, setting key,
/// and English label, transport constraints, host [`ClientCapabilities`] (hiding native-only,
/// desktop-only, Seamless, and recording controls when unsupported), and secondary-display
/// scoping.
pub fn filter_controls(
    category: Option<ControlCategory>,
    query: &str,
    transport: TransportKind,
    caps: ClientCapabilities,
    is_secondary_display: bool,
) -> Vec<&'static ControlSpec> {
    let needle = query.trim().to_ascii_lowercase();
    let translator = Translator::new(Locale::En);

    CONTROL_CATALOG
        .iter()
        .filter(|spec| {
            if let Some(cat) = category
                && spec.category != cat
            {
                return false;
            }
            if !spec.transport.matches(transport) {
                return false;
            }
            if spec.native_only && !caps.is_native {
                return false;
            }
            if spec.desktop_only && caps.is_mobile {
                return false;
            }
            if spec.id == "display.seamless_mode" && !caps.supports_seamless {
                return false;
            }
            if spec.id == "collab.recording" && !caps.supports_recording {
                return false;
            }
            if is_secondary_display
                && !spec.per_display
                && !matches!(
                    spec.id,
                    "video.stream_toggle"
                        | "display.fullscreen"
                        | "display.anti_aliasing"
                        | "telemetry.theme"
                        | "telemetry.translucency"
                        | "telemetry.shell_switch"
                )
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            if spec.id.to_ascii_lowercase().contains(&needle)
                || spec.label_key.to_ascii_lowercase().contains(&needle)
                || spec
                    .setting_key
                    .is_some_and(|key| key.to_ascii_lowercase().contains(&needle))
            {
                return true;
            }
            translator
                .tl(spec.label_key)
                .to_ascii_lowercase()
                .contains(&needle)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::i18n_data;

    #[test]
    fn catalog_covers_all_ten_categories_with_unique_ids_and_valid_i18n_keys() {
        assert!(CONTROL_CATALOG.len() >= 75);
        let mut ids = HashSet::new();
        for spec in CONTROL_CATALOG {
            assert!(ids.insert(spec.id), "duplicate control id: {}", spec.id);
            assert!(
                i18n_data::lookup(Locale::En, spec.label_key).is_some(),
                "missing i18n key `{}` for control `{}`",
                spec.label_key,
                spec.id
            );
        }
        for category in ControlCategory::ALL {
            assert!(
                i18n_data::lookup(Locale::En, category.label_key()).is_some(),
                "missing category label key `{}`",
                category.label_key()
            );
            assert!(
                CONTROL_CATALOG.iter().any(|spec| spec.category == category),
                "category {category:?} has no controls"
            );
        }
    }

    #[test]
    fn filter_controls_respects_transport_capabilities_secondary_display_and_query() {
        let web = ClientCapabilities::web();
        let desktop = ClientCapabilities::desktop_native();
        let mobile = ClientCapabilities::mobile_native();

        let ws_video = filter_controls(
            Some(ControlCategory::Video),
            "",
            TransportKind::WebSockets,
            web,
            false,
        );
        assert!(ws_video.iter().any(|c| c.id == "video.jpeg_quality"));

        let rtc_video = filter_controls(
            Some(ControlCategory::Video),
            "",
            TransportKind::WebRtc,
            web,
            false,
        );
        assert!(!rtc_video.iter().any(|c| c.id == "video.jpeg_quality"));

        let desktop_display = filter_controls(
            Some(ControlCategory::Display),
            "",
            TransportKind::WebSockets,
            desktop,
            false,
        );
        assert!(
            desktop_display
                .iter()
                .any(|c| c.id == "display.seamless_mode")
        );

        let mobile_display = filter_controls(
            Some(ControlCategory::Display),
            "",
            TransportKind::WebSockets,
            mobile,
            false,
        );
        assert!(
            !mobile_display
                .iter()
                .any(|c| c.id == "display.seamless_mode")
        );

        let web_display = filter_controls(
            Some(ControlCategory::Display),
            "",
            TransportKind::WebSockets,
            web,
            false,
        );
        assert!(!web_display.iter().any(|c| c.id == "display.seamless_mode"));

        let secondary_all = filter_controls(None, "", TransportKind::WebSockets, desktop, true);
        assert!(secondary_all.iter().any(|c| c.id == "video.bitrate"));
        assert!(!secondary_all.iter().any(|c| c.id == "audio.bitrate"));
        assert!(
            !secondary_all
                .iter()
                .any(|c| c.id == "display.multi_display_add")
        );

        let search_turbo =
            filter_controls(None, "turbo", TransportKind::WebSockets, desktop, false);
        assert!(search_turbo.iter().any(|c| c.id == "video.streaming_mode"));
    }
}
