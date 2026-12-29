/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! What each setting offers now: whether it shows, whether it is fixed, which values it has, and
//! what setting it does.
//!
//! The rules are the web dashboard's (`web/selkies-dashboard/src/state/settings.ts` and
//! `selkies-web-core/lib/conditional-settings.ts`), kept here so that a native program has them
//! too. A setting is known by the server's key for it; what only the client holds
//! (`audio_volume`, `anti_aliasing`) has a key of its own. `hidpi` is the one that reads the other
//! way round: it is on while `use_css_scaling` is off.
//!
//! [`crate::settings`] decides which value holds among the server's, the user's, and the derived
//! ones; nothing here keeps a value.

use serde_json::{Value, json};

use crate::contract::{TransportKind, UiCommand};
use crate::settings::{ConditionalContext, DPI_STOPS, ServerSettingState};
use crate::state::UiState;

/// The frame rates the slider stops at.
const FRAME_RATES: &[u32] = &[
    8, 10, 12, 15, 18, 20, 24, 25, 30, 36, 40, 45, 48, 50, 60, 72, 75, 80, 90, 100, 120, 144, 165,
    180, 200, 240,
];

/// The audio bitrates the server takes, in bits per second.
const AUDIO_RATES: &[u32] = &[
    32_000, 48_000, 64_000, 96_000, 128_000, 192_000, 256_000, 320_000, 384_000, 510_000,
];

/// The size of the sound's buffer, in milliseconds. Up to [`PACKET_MOST`] it is the length of a packet,
/// which everybody on the display shares, and over it what this client alone keeps in reserve.
const BUFFER: &str = "audio_target_buffer_ms";
/// The length of a packet of sound that the display runs with.
const PACKET: &str = "audio_frame_duration_ms";
/// The longest packet a size of the buffer stands for, in milliseconds.
const PACKET_MOST: f64 = 10.0;
/// How many sizes of either are looked at: each of the one is looked for among the others, and a
/// server's list may have any length.
const SIZES_MOST: usize = 64;
/// What one channel of raw sound takes, in kbit/s: 32 bits at 48 kHz.
const RAW_CHANNEL_KBPS: f64 = 1_536.0;

/// The sizes offered for the desktop.
pub const RESOLUTIONS: &[&str] = &[
    "1920x1080",
    "1280x720",
    "1366x768",
    "1920x1200",
    "2560x1440",
    "3840x2160",
    "1024x768",
    "800x600",
    "640x480",
    "320x240",
];

/// The longest side a desktop is set to by hand, in pixels.
const LARGEST_SIDE: u32 = 16_384;

/// How many words of a server's list a setting is picked from, several times what any has.
const MOST_CHOICES: usize = 64;

/// The codecs a webcam is sent in.
const WEBCAM_ENCODERS: &[&str] = &["auto", "h264", "h265", "vp8", "vp9", "av1", "mjpeg"];

/// The value of `framerate` that follows the display.
pub const FOLLOW_DISPLAY: &str = "display";

/// The encoders with a rate control.
const VIDEO_ENCODERS: &[&str] = &["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc"];

/// The codec an encoder's name stands for, as the server's `encoder_backends` table names it.
pub(crate) fn codec(encoder: &str) -> &str {
    match encoder {
        "x264enc" => "h264",
        other => other.strip_suffix("enc").unwrap_or(other),
    }
}

/// How a codec is encoded on the server, from its `encoder_backends` entry.
#[derive(Clone, Copy)]
pub(crate) struct Backends<'a>(pub(crate) &'a Value);

impl Backends<'_> {
    /// Whether the codec has an encoder on this side, `hardware` or `software`.
    pub(crate) fn has(self, side: &str) -> bool {
        self.0
            .get(side)
            .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    }

    /// What the table says of a side's 4:4:4, where it says anything.
    fn full_color(self, side: &str) -> Option<bool> {
        self.0.get("fullcolor")?.get(side)?.as_bool()
    }

    /// Whether 4:4:4 is asked of an engine that lacks it, so that the software encoder takes over.
    fn full_color_in_software(self, asked: bool) -> bool {
        asked
            && self.full_color("hardware") == Some(false)
            && self.full_color("software") == Some(true)
    }

    /// Whether a stream asked for in 4:4:4 is one: not where the side it runs on has only 4:2:0.
    /// VA-API and Media Foundation hand a 4:4:4 they lack to the software encoder, where another
    /// engine streams 4:2:0.
    pub(crate) fn streams_full_color(self, use_cpu: bool) -> bool {
        let engine = self.0.get("hardware").and_then(Value::as_str);
        let hands_over = matches!(engine, Some("vaapi" | "mediafoundation"))
            && self.full_color_in_software(true);
        let software = use_cpu || !self.has("hardware") || hands_over;
        let side = if software { "software" } else { "hardware" };
        self.full_color(side) != Some(false)
    }

    /// Which side a 10-bit stream runs on, `Some(true)` for software, or `None` where it is 8 bits.
    pub(crate) fn ten_bit_in_software(self, use_cpu: bool, full_color: bool) -> Option<bool> {
        let table = self.0.get("ten_bit")?;
        let carries = |side: &str| {
            let chroma = if full_color && self.full_color(side) == Some(true) {
                "444"
            } else {
                "420"
            };
            table
                .get(side)
                .and_then(|t| t.get(chroma))
                .and_then(Value::as_bool)
                == Some(true)
        };
        if use_cpu || !self.has("hardware") || self.full_color_in_software(full_color) {
            return carries("software").then_some(true);
        }
        if carries("hardware") {
            return Some(false);
        }
        carries("software").then_some(true)
    }
}

/// The stops of `all` within what the server takes, or its lowest where none is.
fn within(all: impl Iterator<Item = u32>, server: Option<&ServerSettingState>) -> Vec<u32> {
    let least = server.and_then(|s| s.min).unwrap_or(0.0);
    let most = server.and_then(|s| s.max).unwrap_or(f64::INFINITY);
    let stops: Vec<u32> = all
        .filter(|&stop| f64::from(stop) >= least && f64::from(stop) <= most)
        .collect();
    if stops.is_empty() {
        vec![least.max(0.0) as u32]
    } else {
        stops
    }
}

/// The numbers a server lists as allowed, which it may write as strings.
fn numbers(allowed: Option<&Vec<Value>>) -> Vec<u32> {
    allowed
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .filter_map(|n| u32::try_from(n).ok())
        .collect()
}

/// A number a server or a user has written as one, or as a string.
fn amount(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

/// The reasons a server or this device gives for not showing the session's windows as windows of
/// their own, each a string of the dictionary's `seamless`.
const SEAMLESS_REASONS: [&str; 7] = [
    "not_connected",
    "viewer",
    "no_window_manager",
    "too_many_clients",
    "no_graphics_card",
    "no_compositor",
    "no_frame_masks",
];

/// The key of the words for such a reason; one this does not know is said in general.
pub fn seamless_key(reason: &str) -> String {
    let known = SEAMLESS_REASONS.iter().find(|known| **known == reason);
    format!("seamless.{}", known.unwrap_or(&"unsupported"))
}

impl UiState {
    /// What the derived settings are derived from, now.
    pub fn context(&self) -> ConditionalContext {
        let own = |key: &str| {
            self.settings
                .server_setting(key)
                .filter(|s| s.locked || s.overridden)
                .map(|s| s.value.clone())
                .or_else(|| self.settings.client_override(key).cloned())
        };
        let size = |key| {
            own(key)
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0)
        };
        let picked = self
            .settings
            .client_override("rate_control_mode")
            .filter(|_| self.settings.is_explicit("rate_control_mode"));
        let mode = self
            .settings
            .held("rate_control_mode")
            .or(picked)
            .or_else(|| {
                self.settings
                    .server_setting("rate_control_mode")
                    .map(|s| &s.value)
            })
            .and_then(Value::as_str)
            .unwrap_or("cbr")
            .to_owned();
        ConditionalContext {
            manual_resolution: own("manual_resolution") == Some(Value::Bool(true)),
            width: size("manual_width"),
            height: size("manual_height"),
            dpr: self.device.density,
            rate_control: mode,
            is_macos: self.device.macos,
            transport: self.snapshot.transport,
        }
    }

    /// The value a setting has now.
    pub fn value(&self, key: &str) -> Value {
        self.settings.resolve(key, &self.context()).value
    }

    /// Whether a switch is on.
    pub fn on(&self, key: &str) -> bool {
        if key == "hidpi" {
            return !self.on("use_css_scaling");
        }
        if key == "ime_preedit" {
            return self.word(key) == "page";
        }
        self.value(key).as_bool().unwrap_or(matches!(
            key,
            "video_enabled"
                | "audio_enabled"
                | "gamepad_enabled"
                | "clipboard_seamless"
                | "clipboard_send"
                | "clipboard_receive"
                | "print_auto"
                | "keyboard_shortcuts"
        ))
    }

    /// The word a setting has now, what it starts from where nothing has said, or an empty one.
    pub fn word(&self, key: &str) -> String {
        let start = match key {
            "encoder" => "h264enc",
            "webcam_encoder" => "auto",
            _ => "",
        };
        self.value(key).as_str().unwrap_or(start).to_owned()
    }

    /// The number a setting has now, or what it starts from where nothing has said.
    pub fn number(&self, key: &str) -> f64 {
        let value = self.value(key);
        if key == "framerate" && value.as_str() == Some(FOLLOW_DISPLAY) {
            return f64::from(self.device.refresh.unwrap_or(60));
        }
        value
            .as_f64()
            .or_else(|| value.as_str()?.parse().ok())
            .unwrap_or(match key {
                "framerate" => 60.0,
                "video_bitrate" => 8_000.0,
                "video_crf" => 25.0,
                "video_paintover_crf" => 18.0,
                "video_paintover_burst_frames" => 5.0,
                "jpeg_quality" => 40.0,
                "paint_over_jpeg_quality" => 90.0,
                "audio_bitrate" => 128_000.0,
                "audio_volume" => 100.0,
                "trackpad_speed" => 1.0,
                "scaling_dpi" => 96.0,
                "audio_channels" => 2.0,
                _ => 0.0,
            })
    }

    /// The encoder in use.
    pub fn encoder(&self) -> String {
        self.word("encoder")
    }

    /// Whether the encoder in use has a rate control.
    fn is_video_encoder(&self) -> bool {
        VIDEO_ENCODERS.contains(&self.encoder().as_str())
    }

    /// Whether the encoder in use runs at a constant bitrate.
    pub fn is_constant_rate(&self) -> bool {
        self.is_video_encoder() && self.word("rate_control_mode") != "crf"
    }

    /// Whether the server's switch `key` is on, or missing.
    fn allows(&self, key: &str) -> bool {
        self.settings.policy_flag(key, true)
    }

    /// Whether a setting is shown: the server lets it be changed, and it does something with the
    /// encoder, transport, and device in use.
    pub fn shown(&self, key: &str) -> bool {
        let device = &self.device;
        let encoder = self.encoder();
        let video = self.is_video_encoder();
        let jpeg = encoder == "jpeg" && self.snapshot.transport != TransportKind::WebRtc;
        let table = self
            .settings
            .server_setting("encoder_backends")
            .map(|s| &s.value)
            .filter(|v| v.is_object());
        let backends = table.and_then(|t| t.get(codec(&encoder))).map(Backends);
        let (cpu, full, ten) = (
            self.on("use_cpu"),
            self.on("video_fullcolor"),
            self.on("video_10bit"),
        );
        let constant = self.is_constant_rate();
        let subsampled = video && !self.streams_full_color();
        let lossless =
            subsampled && self.offered("video_lossless_still") && self.on("video_lossless_still");
        let paints = (constant || self.on("use_paint_over_quality")) && video && !lossless;
        let primary = !self.is_secondary_display;
        if key == "audio_bitrate" && self.sound_is_raw() {
            return true;
        }
        self.offered(key)
            && match key {
                "audio_codec" => self.picks_sound(),
                BUFFER => self.picks_buffer() && self.buffer().0.len() > 1,
                // It is asked of a browser.
                "audio_low_latency_hint" => device.browser && self.picks_buffer(),
                "transport" => self.allows("enable_dual_mode") && self.device.modes.len() > 1,
                "webcam_encoder" => {
                    self.snapshot.transport != TransportKind::WebRtc && device.webcam
                }
                "video_fullcolor" => {
                    video
                        && matches!(codec(&encoder), "h264" | "h265" | "vp9" | "av1")
                        && device.full_color
                        && self.shows_form(true, false)
                }
                "video_10bit" => {
                    video
                        && device.ten_bit
                        && self.shows_form(full, true)
                        && backends.is_some_and(|b| b.ten_bit_in_software(cpu, full).is_some())
                }
                "rate_control_mode" => video && self.allows("enable_rate_control"),
                "video_bitrate" => constant,
                "video_crf" => video && !constant,
                "video_streaming_mode" => {
                    video
                        && !(constant
                            && !cpu
                            && backends.is_some_and(|b| {
                                b.has("hardware")
                                    && b.0.get("cbr_streams") == Some(&Value::Bool(true))
                                    && !b.full_color_in_software(full)
                                    && !(ten && b.ten_bit_in_software(cpu, full) == Some(true))
                            }))
                }
                "jpeg_quality" => jpeg,
                "use_paint_over_quality" => (video && !constant) || encoder == "jpeg",
                "video_lossless_still" => subsampled,
                "video_paintover_crf" | "video_paintover_burst_frames" => paints,
                "paint_over_jpeg_quality" => jpeg && self.on("use_paint_over_quality"),
                "use_cpu" => match (encoder.as_str(), table) {
                    ("jpeg", _) => false,
                    (name, None) => name == "h264enc",
                    _ => backends.is_some_and(|b| b.has("hardware") && b.has("software")),
                },
                "cpu_encode_threading" => {
                    encoder == "jpeg"
                        || table.is_none()
                        || backends.is_none_or(|b| {
                            !b.has("hardware")
                                || (cpu && b.has("software"))
                                || b.full_color_in_software(full)
                                || (ten && b.ten_bit_in_software(cpu, full) == Some(true))
                        })
                }
                "hidpi" => primary && device.browser,
                "force_aligned_resolution" | "scaling_dpi" => primary,
                "resolution" => {
                    !self
                        .settings
                        .server_setting("manual_resolution")
                        .is_some_and(|s| s.locked)
                        && (!primary || self.allows("enable_resize"))
                }
                "mac_cmd_as_ctrl" | "mac_ctrl_click_as_right_click" | "mac_option_as_alt" => {
                    device.macos
                }
                // What only a page has to be told, or to do.
                "keyboard_keys_only"
                | "ime_preedit"
                | "raw_pointer_motion"
                | "use_browser_cursors"
                | "clipboard_seamless"
                | "enable_binary_clipboard"
                | "anti_aliasing"
                | "scaleLocallyManual" => device.browser,
                // The button that raises the keyboard floats over the page.
                "keyboard_button" => device.browser && device.touch,
                "trackpad_mode" | "trackpad_speed" | "touch_scroll" => {
                    device.browser || device.touch
                }
                // A page has its own card for what is printed.
                "print_auto" => !device.browser && self.allows("printing_enabled"),
                // The program does this on a desktop alone so far.
                "media_keys" | "keyboard_shortcuts" => !self.is_phone(),
                "audio_input" => self.renderable().microphone_toggle,
                _ => true,
            }
    }

    /// Whether the server is in the WebTransport mode, in which it sends Opus to those that fell back
    /// to the WebSocket too.
    fn in_webtransport_mode(&self) -> bool {
        match &self.transport_in_use {
            Some(now) => now.mode == "webtransport",
            None => self.word("transport") == "webtransport",
        }
    }

    /// Whether how much sound is held is picked here: over WebRTC the browser holds its own, and a
    /// further display of a page plays none.
    fn picks_buffer(&self) -> bool {
        let carried = match &self.transport_in_use {
            Some(now) => now.carries != "webrtc",
            None => self.snapshot.transport == TransportKind::WebSockets,
        };
        carried && !self.is_secondary_display
    }

    /// Whether the codec of the sound is picked here too, which in the WebTransport mode is Opus.
    fn picks_sound(&self) -> bool {
        self.picks_buffer() && !self.in_webtransport_mode()
    }

    /// Whether the sound comes as it is, which takes the same bitrate always.
    pub(crate) fn sound_is_raw(&self) -> bool {
        self.picks_sound() && self.word("audio_codec") == "pcm" && !self.device.opus_for_pcm
    }

    /// The sizes of the sound's buffer from the smallest, and the one in force. One that is a packet
    /// is there where the server allows packets of that length, and another client may have picked it.
    fn buffer(&self) -> (Vec<f64>, f64) {
        let allowed = |key| {
            let held = self.settings.server_setting(key);
            let all = held.and_then(|held| held.allowed.as_ref());
            all.into_iter()
                .flatten()
                .take(SIZES_MOST)
                .filter_map(amount)
        };
        let packets: Vec<f64> = allowed(PACKET).collect();
        let held = self.settings.server_setting(BUFFER);
        let first = held.and_then(|held| amount(&held.value));
        let first = first.unwrap_or(PACKET_MOST);
        let mut stops: Vec<f64> = allowed(BUFFER)
            .filter(|ms| *ms > PACKET_MOST || packets.contains(ms))
            .collect();
        if !stops.contains(&first) {
            stops.push(first);
        }
        stops.sort_by(f64::total_cmp);
        let own = amount(&self.value(BUFFER)).filter(|ms| stops.contains(ms));
        let own = own.unwrap_or(first);
        let packet = amount(&self.value(PACKET)).filter(|_| own <= PACKET_MOST);
        let shared = packet.filter(|ms| *ms <= PACKET_MOST && stops.contains(ms));
        (stops, shared.unwrap_or(own))
    }

    /// Whether the sound's buffer is so small that a computer has to give the sound precedence.
    pub fn buffer_is_risky(&self) -> bool {
        self.picks_buffer() && self.buffer().1 <= 5.0
    }

    /// The sizes of the sound's buffer, or the stops of another slider.
    fn places(&self, key: &str) -> Vec<f64> {
        if key == BUFFER {
            return self.buffer().0;
        }
        self.stops(key).into_iter().map(f64::from).collect()
    }

    /// How far a slider goes with one press of a key.
    pub fn step(&self, key: &str) -> f32 {
        1.0 / (self.places(key).len().max(2) - 1) as f32
    }

    /// Whether the glass of this device is a trackpad.
    pub fn trackpad(&self) -> bool {
        self.device.touch && self.on("trackpad_mode")
    }

    /// Whether this is the program on a phone, which has no way to show what plays yet.
    pub const fn is_phone(&self) -> bool {
        let can = self.snapshot.capabilities;
        can.is_native && can.is_mobile
    }

    /// Whether the server lets `key` be changed at all.
    fn offered(&self, key: &str) -> bool {
        let key = if key == "hidpi" {
            "use_css_scaling"
        } else {
            key
        };
        self.settings.is_renderable(key)
    }

    /// Whether a setting that shows cannot be moved, with the key of the string that says why.
    pub fn fixed(&self, key: &str) -> Option<&'static str> {
        match key {
            "audio_bitrate" if self.sound_is_raw() => Some("sections.audio.pcmBitrateDetails"),
            "hidpi" if !self.allows("enable_resize") => {
                Some("sections.screen.hidpiDisabledNoResizeTitle")
            }
            "hidpi" if self.context().manual_resolution => {
                Some("sections.screen.hidpiDisabledManualTitle")
            }
            "scaling_dpi"
                if self
                    .settings
                    .server_setting(key)
                    .is_some_and(|s| s.overridden) =>
            {
                Some("client.setByServer")
            }
            _ => None,
        }
    }

    /// The stops of a setting that is a slider, from its left end.
    pub fn stops(&self, key: &str) -> Vec<u32> {
        let server = self.settings.server_setting(key);
        let allowed = numbers(server.and_then(|s| s.allowed.as_ref()));
        match key {
            "framerate" => {
                let mut stops = within(FRAME_RATES.iter().copied(), server);
                if let Some(rate) = self.device.refresh
                    && let Err(at) = stops.binary_search(&rate)
                    && server.is_none_or(|s| s.accepts(&json!(rate)))
                {
                    stops.insert(at, rate);
                }
                stops
            }
            "video_bitrate" => within(
                [100, 250, 500, 750]
                    .into_iter()
                    .chain((1..=100).map(|m| m * 1_000))
                    .chain([
                        150_000, 200_000, 300_000, 400_000, 500_000, 750_000, 1_000_000,
                    ]),
                server,
            ),
            "video_crf" | "video_paintover_crf" => within((5..=50).rev(), server),
            "audio_bitrate" if !allowed.is_empty() => allowed,
            "audio_bitrate" => within(AUDIO_RATES.iter().copied(), server),
            "video_paintover_burst_frames" => within(1..=30, server),
            "audio_volume" => (0..=100).collect(),
            _ => within(1..=100, server),
        }
    }

    /// Where a slider stands, from 0 to 1.
    pub fn slide(&self, key: &str) -> f32 {
        if key == "trackpad_speed" {
            return ((self.number(key) - 0.25) / 3.75).clamp(0.0, 1.0) as f32;
        }
        if key == "audio_bitrate" && self.sound_is_raw() {
            return 1.0;
        }
        let (stops, now) = if key == BUFFER {
            self.buffer()
        } else {
            (self.places(key), self.number(key))
        };
        let nearest = stops
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let (a, b) = ((**a - now).abs(), (**b - now).abs());
                a.total_cmp(&b)
            })
            .map_or(0, |(at, _)| at);
        if stops.len() < 2 {
            1.0
        } else {
            nearest as f32 / (stops.len() - 1) as f32
        }
    }

    /// A slider's value in words.
    pub fn figure(&self, key: &str) -> String {
        let n = self.number(key);
        match key {
            "framerate" if self.word(key) == FOLLOW_DISPLAY => format!("{n:.0} fps \u{2022}"),
            "framerate" => format!("{n:.0} fps"),
            "video_bitrate" if n >= 1_000.0 => format!("{} Mbps", n / 1_000.0),
            "video_bitrate" => format!("{n:.0} kbps"),
            "audio_bitrate" if self.sound_is_raw() => {
                let channels = self.number("audio_channels").max(1.0);
                format!("{:.0} kbps", channels * RAW_CHANNEL_KBPS)
            }
            "audio_bitrate" => format!("{:.0} kbps", n / 1_000.0),
            BUFFER => format!("{} ms", self.buffer().1),
            "audio_volume" => format!("{n:.0}%"),
            "trackpad_speed" => format!("{n:.2}\u{d7}"),
            _ => format!("{n:.0}"),
        }
    }

    /// The key of the string that says why a word of a choice cannot be picked on this device.
    pub fn barred(&self, key: &str, word: &str) -> Option<&'static str> {
        if key != "encoder" {
            return None;
        }
        if self.device.unplayable.iter().any(|one| one == word) {
            return Some("sections.video.encoderUnsupported");
        }
        (!self.plays(word)).then_some("client.noDecoderHere")
    }

    /// The words a setting is picked from.
    pub fn choices(&self, key: &str) -> Vec<String> {
        let allowed = self
            .settings
            .server_setting(key)
            .and_then(|s| s.allowed.as_ref());
        let words: Vec<String> = allowed
            .into_iter()
            .flatten()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .take(MOST_CHOICES)
            .collect();
        if !words.is_empty() {
            return words;
        }
        let own: &[&str] = match key {
            "encoder" if self.snapshot.transport == TransportKind::WebRtc => VIDEO_ENCODERS,
            "encoder" => &["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc", "jpeg"],
            "rate_control_mode" => &["cbr", "crf"],
            "webcam_encoder" => WEBCAM_ENCODERS,
            "scaling_dpi" => return DPI_STOPS.iter().map(u32::to_string).collect(),
            _ => &[],
        };
        own.iter().map(|&s| s.to_owned()).collect()
    }

    /// Gives a setting a value as the user's pick, with what follows from it, and returns what the
    /// host is to be told. Nothing happens where the server refuses the value.
    pub fn set(&mut self, key: &str, value: Value) -> Vec<UiCommand> {
        let (key, value) = if key == "hidpi" {
            ("use_css_scaling", json!(value != Value::Bool(true)))
        } else {
            (key, value)
        };
        let follows = key == "framerate" && value == json!(FOLLOW_DISPLAY);
        if !follows
            && self
                .settings
                .server_setting(key)
                .is_some_and(|s| s.locked || !s.accepts(&value))
        {
            return Vec::new();
        }
        self.set_setting(key, value).into_iter().collect()
    }

    /// Turns a switch over.
    pub fn flip(&mut self, key: &str) -> Vec<UiCommand> {
        let on = !self.on(key);
        let value = match key {
            "ime_preedit" if on => json!("page"),
            "ime_preedit" => json!("remote"),
            _ => json!(on),
        };
        self.set(key, value)
    }

    /// Moves a slider to `at` of its track.
    pub fn slide_to(&mut self, key: &str, at: f32) -> Vec<UiCommand> {
        let at = if at.is_finite() {
            at.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if key == "trackpad_speed" {
            let quarter = (f64::from(at) * 15.0).round() / 4.0;
            return self.set(key, json!(0.25 + quarter));
        }
        if key == BUFFER {
            return self.size_buffer(at);
        }
        let stops = self.stops(key);
        let stop = stops[(at * (stops.len() - 1) as f32).round() as usize];
        let value = if key == "framerate" && self.device.refresh == Some(stop) {
            json!(FOLLOW_DISPLAY)
        } else {
            json!(stop)
        };
        if self.value(key) == value {
            Vec::new()
        } else {
            self.set(key, value)
        }
    }

    /// Moves the size of the sound's buffer to `at` of its track, as the server spells it.
    fn size_buffer(&mut self, at: f32) -> Vec<UiCommand> {
        let (stops, now) = self.buffer();
        let size = stops[(at * (stops.len() - 1) as f32).round() as usize];
        let spelled = |key| {
            let held = self.settings.server_setting(key)?;
            let mut all = held.allowed.iter().flatten();
            all.find(|value| amount(value) == Some(size)).cloned()
        };
        let packet = spelled(PACKET).filter(|_| size <= PACKET_MOST);
        let Some(pick) = spelled(BUFFER).filter(|_| size.total_cmp(&now).is_ne()) else {
            return Vec::new();
        };
        let asked = self.set(BUFFER, pick);
        // The server says it again once the display runs with it.
        if let Some(packet) = packet.filter(|_| !asked.is_empty()) {
            self.settings.set_client_override(PACKET, packet, true);
        }
        asked
    }

    /// Writes the size set by hand into its fields as it changes, whoever sets it.
    pub fn show_size(&mut self) {
        let held = self.context();
        let size = (held.width, held.height);
        if size == self.size_shown {
            return;
        }
        self.size_shown = size;
        for (id, side) in [("size:width", size.0), ("size:height", size.1)] {
            let side = if side > 0 {
                side.to_string()
            } else {
                String::new()
            };
            self.set_text(id, &side);
        }
    }

    /// The size typed by hand, where both of its sides are one a desktop can have.
    pub fn typed_size(&self) -> Option<(u32, u32)> {
        let side = |id: &str| {
            let typed = self.text(id).trim().parse().ok();
            typed.filter(|side| (2..=LARGEST_SIDE).contains(side))
        };
        Some((side("size:width")?, side("size:height")?))
    }

    /// Sets the desktop to a size, or back to the window's with `None`.
    pub fn set_resolution(&mut self, size: Option<(u32, u32)>) -> Vec<UiCommand> {
        let Some((width, height)) = size.map(|(w, h)| (w / 2 * 2, h / 2 * 2)) else {
            for key in [
                "manual_width",
                "manual_height",
                "use_css_scaling",
                "scaling_dpi",
            ] {
                self.settings.clear_client_override(key);
            }
            return self.set("manual_resolution", json!(false));
        };
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let mut out = self.set("manual_width", json!(width));
        out.extend(self.set("manual_height", json!(height)));
        out.extend(self.set("manual_resolution", json!(true)));
        out
    }
}
