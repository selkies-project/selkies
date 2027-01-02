/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Centralized configuration schema and resolution for the Selkies server.
//!
//! Every setting lives in one declarative table (`table::DEFINITIONS`, the definition of
//! record, which `docs/settings.md` is rendered from); `Settings::parse` resolves each entry
//! with precedence CLI flag > `SELKIES_<NAME>` environment variable > fallback variable(s) >
//! built-in default. CLI and environment names derive from `name`: `my_setting` becomes
//! `--my-setting` (and `--my_setting`) and `SELKIES_MY_SETTING`. This module also owns
//! everything both transports must agree on about settings: the client-facing settings
//! payload (`client_payload`), the shared per-setting sanitizer for client-proposed values
//! (`sanitize_client_setting`), the encoder ladder and the host's encoder backends, and the
//! WebSocket message size ceiling.
//!
//! Override value syntax, by setting type:
//!
//! - List/enum (`SELKIES_ENCODER="jpeg,h264enc"`): the first item is the default, the full
//!   list the allowed options; a single value locks the choice. `audio_bitrate` is the
//!   exception: a single number is where it starts, and the menu stays. Invalid items are
//!   dropped; an entirely invalid override keeps the full built-in menu and default.
//! - Bool (case-insensitive): `"true"`/`"1"` is on, anything else off, a bare flag
//!   (`--public`) is on; a `"|locked"` suffix (`"true|locked"`) forbids the client changing
//!   it.
//! - Range: `"8-240"` restricts the allowed span (initial value the built-in default,
//!   clamped in); a bare value `"60"` keeps the built-in span and makes it the initial
//!   value, widening the span if it falls outside; `"60,8-240"` sets both; a degenerate
//!   span `"60-60"` locks the setting.
//! - An override set to `""` means the built-in default; list types keep their explicit
//!   `""`/`"none"` = disable semantics.

pub mod encoder_probe;
pub mod table;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use log::{error, info, warn};
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use serde::Serialize;
use serde_json::{Map, Value as Json, json};

pub use table::DEFINITIONS;

/// The type of a setting, which decides how its text is parsed and published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Enum,
    List,
    Int,
    Float,
    Str,
    Range,
}

/// One entry of the settings table.
#[derive(Debug)]
pub struct SettingDef {
    pub name: &'static str,
    pub kind: Kind,
    /// The built-in default as text, parsed like an override.
    pub default: &'static str,
    pub help: &'static str,
    /// Fallback environment variables, earlier entries winning.
    pub env_vars: &'static [&'static str],
    /// The menu of an enum or list.
    pub allowed: &'static [&'static str],
    /// A numeric enum's span of values accepted beyond its curated stops.
    pub value_range: Option<(f64, f64)>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// A range's initial value.
    pub default_value: Option<f64>,
    /// A secret: never published to clients.
    pub sensitive: bool,
    /// Listener, filesystem, and lifecycle settings a browser has no use for.
    pub client_excluded: bool,
}

/// `gamepad_driver` in a build that has Selkies' own driver for Windows to offer
/// (`crates/selkies-pads/README.md`), in place of the table's, which is what a release has.
#[cfg(feature = "gamepad-driver")]
const OWN_GAMEPAD_DRIVER: SettingDef = SettingDef {
    name: "gamepad_driver",
    kind: Kind::Enum,
    default: "selkies",
    help: "The driver that makes the gamepads on Windows, which has none of its own for it: \"selkies\" uses Selkies' user-mode driver where an administrator installed it (selkies pads install), \"none\" leaves the host without gamepads, which the page says, and \"vigembus\" uses ViGEmBus where it is installed, a kernel driver nobody maintains any more, so a defect in it is one of the whole machine. Selkies neither brings it nor uses it unasked where it is installed. No effect elsewhere.",
    env_vars: &[],
    allowed: &["selkies", "none", "vigembus"],
    value_range: None,
    min: None,
    max: None,
    default_value: None,
    sensitive: false,
    client_excluded: true,
};

/// A number that keeps whether it was integral, for a range bound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Int(i64),
    Float(f64),
}

impl Num {
    /// Parse a range number: integral text stays an int, anything else a float; `inf` and
    /// `nan` are refused, since no span can carry them.
    pub fn parse(text: &str) -> Result<Num, String> {
        let value: f64 = text
            .trim()
            .parse()
            .map_err(|_| format!("{text:?} is not a number"))?;
        if !value.is_finite() {
            return Err(format!("{text:?} is not a finite number"));
        }
        Ok(Num::of(value))
    }

    /// The number, keeping whether it is integral.
    pub fn of(value: f64) -> Num {
        if value.fract() == 0.0 && value.abs() < 9.0e15 {
            Num::Int(value as i64)
        } else {
            Num::Float(value)
        }
    }

    pub fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }

    fn min(self, other: Num) -> Num {
        if self.as_f64() <= other.as_f64() {
            self
        } else {
            other
        }
    }

    fn max(self, other: Num) -> Num {
        if self.as_f64() >= other.as_f64() {
            self
        } else {
            other
        }
    }
}

impl fmt::Display for Num {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Num::Int(i) => write!(f, "{i}"),
            Num::Float(v) => write!(f, "{v}"),
        }
    }
}

impl Serialize for Num {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Num::Int(i) => s.serialize_i64(*i),
            Num::Float(v) => s.serialize_f64(*v),
        }
    }
}

/// A bool setting: its value and whether the operator locked it against the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoolSetting {
    pub on: bool,
    pub locked: bool,
}

/// A setting's resolved value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(BoolSetting),
    /// An enum's choice or a string setting.
    Str(String),
    List(Vec<String>),
    Int(i64),
    Float(f64),
    /// A range's span, low then high.
    Range(Num, Num),
}

impl Value {
    /// The value as the client payload carries it.
    fn to_json(&self) -> Json {
        match self {
            Value::Bool(b) => json!(b.on),
            Value::Str(s) => json!(s),
            Value::List(l) => json!(l),
            Value::Int(i) => json!(i),
            Value::Float(f) => json!(f),
            Value::Range(lo, hi) => json!([lo, hi]),
        }
    }
}

/// Resolve a configured value's truth: `true` or `1`, case-insensitively, ahead of any
/// `|locked` suffix. Everything else is false; an empty value keeps `default`.
pub fn parse_bool(value: Option<&str>, default: bool) -> bool {
    match value.map(str::trim) {
        None | Some("") => default,
        Some(text) => matches!(
            text.split('|')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase()
                .as_str(),
            "true" | "1"
        ),
    }
}

/// The 32 MiB above which proxies and WebSocket stacks in the field degrade or reject
/// frames, and so the most the server emits in one frame.
pub const WS_MESSAGE_SIZE_HARD_CAP: usize = 32 * 1024 * 1024;
/// The message size ceiling in both directions: enforced on receive, advertised to clients
/// so multipart chunk sizing fills the frame, and the bound on inflating a gzip frame.
pub const WS_MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// Encoders the WebRTC pipeline can produce: the full-frame codecs its RTP stack
/// packetizes; the jpeg framing is a websockets-stream concept.
pub const WEBRTC_ENCODER_CHOICES: &[&str] = &["h264enc", "h265enc", "vp8enc", "vp9enc", "av1enc"];
/// Spellings base images still ship in `SELKIES_ENCODER`; both mean full-frame H.264.
const ENCODER_ALIASES: &[(&str, &str)] = &[("x264enc", "h264enc"), ("openh264enc", "h264enc")];
/// The pixelflux codec each encoder name selects.
pub const ENCODER_CODECS: &[(&str, &str)] = &[
    ("jpeg", "jpeg"),
    ("h264enc", "h264"),
    ("h265enc", "h265"),
    ("vp8enc", "vp8"),
    ("vp9enc", "vp9"),
    ("av1enc", "av1"),
];
/// The name each pixelflux codec goes by in logs and notices.
pub const CODEC_LABELS: &[(&str, &str)] = &[
    ("jpeg", "JPEG"),
    ("h264", "H.264"),
    ("h265", "H.265"),
    ("vp8", "VP8"),
    ("vp9", "VP9"),
    ("av1", "AV1"),
];
/// Encoders with no hardware path: selecting one implies software encoding.
pub const CPU_ONLY_ENCODERS: &[&str] = &["jpeg"];
/// What a display streams with, as `SETTINGS` carries it: a controller beside the display's
/// owner changes these by its user's pick alone.
pub const STREAM_SETTINGS: &[&str] = &[
    "encoder",
    "framerate",
    "video_crf",
    "video_fullcolor",
    "video_10bit",
    "video_streaming_mode",
    "jpeg_quality",
    "paint_over_jpeg_quality",
    "use_paint_over_quality",
    "video_lossless_still",
    "video_paintover_crf",
    "video_paintover_burst_frames",
    "video_bitrate",
    "rate_control_mode",
    "use_cpu",
    "cpu_encode_threading",
    "audio_bitrate",
    "audio_codec",
    "audio_frame_duration_ms",
];
/// The fallback ladder, one order on both transports: the full-frame codecs by the measured
/// time per frame of their software encoders, and JPEG last.
pub const ENCODER_LADDER: &[&str] = &["h264enc", "av1enc", "vp8enc", "h265enc", "vp9enc", "jpeg"];
/// The full-frame codecs by compression efficiency, the order a host with an engine for
/// them takes them in.
pub const HARDWARE_LADDER: &[&str] = &["av1enc", "h265enc", "vp9enc", "h264enc", "vp8enc"];
/// `CaptureSettings.encode_node_index` where no setting names a node: pixelflux resolves it
/// through `auto_gpu` as the capture starts.
pub const AUTO_ENCODE_NODE: i32 = -2;
/// Non-bool settings a client may not change once an operator set them.
const OPERATOR_LOCKED_WHEN_OVERRIDDEN: &[&str] = &["scaling_dpi"];
/// The longest packet `audio_target_buffer_ms` asks for, in milliseconds: a longer one delays the
/// sound and protects it from nothing, so what is over it is the page's reserve.
const AUDIO_PACKET_MAX_MS: f64 = 10.0;
/// Pipelines a session starts on or off by policy, each named by a `*_on_start` setting.
pub const START_STATE_PIPELINES: &[&str] = &["video", "audio", "microphone", "webcam", "gamepad"];
/// Bounds for client numerics without declared ones; the min is not 0 because -1 sentinels
/// must not be clamped up.
const INT_SETTING_DEFAULT_MAX: f64 = 1_000_000.0;
const INT_SETTING_DEFAULT_MIN: f64 = -1_000_000.0;

/// The full-frame encoder that streams `codec`; H.264 for a codec nothing streams.
pub fn encoder_for_codec(codec: &str) -> &'static str {
    ENCODER_CODECS
        .iter()
        .find(|(_, streamed)| *streamed == codec)
        .map(|(enc, _)| *enc)
        .unwrap_or("h264enc")
}

/// The pixelflux codec name an encoder selects; an unknown name selects H.264, the codec
/// every path serves.
pub fn codec_for_encoder(encoder: &str) -> &'static str {
    let canonical = canonical_encoder(encoder);
    ENCODER_CODECS
        .iter()
        .find(|(enc, _)| *enc == canonical)
        .map(|(_, codec)| *codec)
        .unwrap_or("h264")
}

/// Map an encoder alias onto the encoder that serves it; any other value comes back
/// trimmed and unchanged, so the caller's own validation decides what it means.
pub fn canonical_encoder(name: &str) -> String {
    let text = name.trim();
    let key = text.to_lowercase();
    ENCODER_ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map(|(_, enc)| enc.to_string())
        .unwrap_or_else(|| text.to_string())
}

/// The label a codec goes by in logs and notices.
pub fn codec_label(codec: &str) -> &'static str {
    CODEC_LABELS
        .iter()
        .find(|(c, _)| *c == codec)
        .map(|(_, l)| *l)
        .unwrap_or("H.264")
}

/// The software encoder of each codec this pixelflux build carries, by codec name.
pub fn software_encoders() -> HashMap<&'static str, &'static str> {
    use pixelflux::encoders::{Codec, software_encoder};
    Codec::VIDEO
        .into_iter()
        .filter_map(|codec| software_encoder(codec).map(|enc| (codec.name(), enc.library)))
        .collect()
}

/// The codecs whose software encoder takes a `video_fullcolor` session as 4:4:4.
pub fn software_fullcolor() -> Vec<&'static str> {
    use pixelflux::encoders::{Codec, software_fullcolor};
    Codec::VIDEO
        .into_iter()
        .filter(|&codec| software_fullcolor(codec))
        .map(|codec| codec.name())
        .collect()
}

/// The formats each software encoder codes its codec in, as `chroma-depth` names.
pub fn software_formats() -> HashMap<&'static str, Vec<String>> {
    use pixelflux::encoders::{Codec, software_encoder, software_formats};
    Codec::VIDEO
        .into_iter()
        .filter(|&codec| software_encoder(codec).is_some())
        .map(|codec| (codec.name(), software_formats(codec).names()))
        .collect()
}

/// What the GPU behind a render node encodes, read once per node.
#[derive(Clone, Debug, Default)]
pub struct HardwareProbe {
    /// The backend serving each codec (`nvenc`, `vaapi`, `tegra`, `v4l2`).
    pub encoders: HashMap<&'static str, &'static str>,
    /// The codecs the node encodes 4:4:4.
    pub fullcolor: Vec<&'static str>,
    /// The formats the node encodes each codec in.
    pub formats: HashMap<&'static str, Vec<String>>,
    /// The codecs whose engine keeps a constant rate only while every frame is coded
    /// (pixelflux's `Formats::constant_rate_streams`).
    pub constant_rate_streams: Vec<&'static str>,
}

/// Probe the hardware encoders of a render node (`AUTO_ENCODE_NODE` for pixelflux's pick).
pub fn hardware_probe(encode_node_index: i32, auto_gpu: &str) -> HardwareProbe {
    let mut probe = HardwareProbe::default();
    for (codec, backend, formats) in pixelflux::hardware_encoders(encode_node_index, auto_gpu) {
        probe.encoders.insert(codec.name(), backend);
        if formats.fullcolor {
            probe.fullcolor.push(codec.name());
        }
        probe.formats.insert(codec.name(), formats.names());
        if formats.constant_rate_streams {
            probe.constant_rate_streams.push(codec.name());
        }
    }
    probe
}

/// Whether a session with this encoder is known to encode video on the CPU: a video encoder
/// encodes in software when forced; JPEG is no video.
pub fn software_video_path(encoder: &str, use_cpu: bool) -> bool {
    canonical_encoder(encoder) != "jpeg" && use_cpu
}

/// Derive whether a display's software encoder threads within a frame: a client's own
/// request wins, then an operator's value; unset, a VP8 session runs on one thread and any
/// other threaded, since libvpx's VP8 row threads cost screen content up to four times the
/// bits at the same quantizer.
pub fn effective_cpu_encode_threading(
    encoder: &str,
    requested: Option<bool>,
    default: bool,
    provided: bool,
) -> bool {
    if let Some(r) = requested {
        return r;
    }
    if provided {
        return default;
    }
    canonical_encoder(encoder) != "vp8enc"
}

/// Derive the software-encode flag for an encoder choice: a CPU-only encoder implies it,
/// any other honors the client's own request, else the server default.
pub fn effective_use_cpu(encoder: &str, requested: Option<bool>, default: bool) -> bool {
    if CPU_ONLY_ENCODERS.contains(&encoder) {
        return true;
    }
    requested.unwrap_or(default)
}

/// The directory the interposer sockets live in: the operator's, else
/// [`pixelflux::runtime_dir::path`].
pub fn socket_dir(configured: &str) -> String {
    if configured.is_empty() {
        pixelflux::runtime_dir::path()
    } else {
        configured.to_string()
    }
}

/// Parse the `gpu_id` setting: `None` for empty or invalid (no explicit pick), `-1` for the
/// explicit software-encode request, or a device index.
pub fn parse_gpu_id(value: &str) -> Option<i32> {
    let gid: i32 = value.trim().parse().ok()?;
    (gid >= -1).then_some(gid)
}

/// Parse a DRI render-node path like `/dev/dri/renderD128` into an index (128 is 0), or `-1`
/// for an invalid, malformed, or empty path, which disables hardware encoding.
pub fn parse_dri_node_to_index(node_path: &str) -> i32 {
    if node_path.is_empty() || !node_path.starts_with("/dev/dri/renderD") {
        if !node_path.is_empty() {
            warn!(target: "display", "Invalid DRI node format: '{node_path}'. Expected '/dev/dri/renderD...'. VA-API will be disabled.");
        }
        return -1;
    }
    let number = node_path.rsplit("renderD").next().unwrap_or("");
    match number.parse::<i32>() {
        Ok(n) if n >= 128 => n - 128,
        Ok(n) => {
            warn!(target: "display", "Parsed DRI node number {n} from '{node_path}' is less than 128. Invalid.");
            -1
        }
        Err(e) => {
            warn!(target: "display", "Could not parse DRI node '{node_path}': {e}. VA-API will be disabled.");
            -1
        }
    }
}

/// The backend of one side (hardware or software) of a codec, for the client payload.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CodecBackends {
    pub hardware: Option<String>,
    pub software: Option<String>,
    pub fullcolor: Sides<Option<bool>>,
    pub ten_bit: Sides<Option<TenBit>>,
    /// Whether a CBR session on the hardware engine runs under Turbo, which that engine's
    /// constant rate needs (`Settings::cbr_streams`).
    pub cbr_streams: bool,
}

impl CodecBackends {
    /// Whether the hardware engine takes a session of this chroma and depth.
    pub fn hardware_takes(&self, fullcolor: bool, ten_bit: bool) -> bool {
        let deep = self.ten_bit.hardware.as_ref();
        match (fullcolor, ten_bit) {
            (false, false) => self.hardware.is_some(),
            (true, false) => self.fullcolor.hardware == Some(true),
            (false, true) => deep.is_some_and(|formats| formats.chroma_420),
            (true, true) => deep.is_some_and(|formats| formats.chroma_444),
        }
    }
}

/// A value for each side a codec may run on.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Sides<T> {
    pub hardware: T,
    pub software: T,
}

/// Whether a side takes a `video_10bit` session at 10 bits, by chroma.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TenBit {
    #[serde(rename = "420")]
    pub chroma_420: bool,
    #[serde(rename = "444")]
    pub chroma_444: bool,
}

/// The resolved settings of this server process.
#[derive(Debug)]
pub struct Settings {
    values: HashMap<&'static str, Value>,
    overridden: HashSet<&'static str>,
    /// Each enum's and list's menu after the operator's narrowing.
    allowed: HashMap<&'static str, Vec<String>>,
    /// Each range's initial value after the override.
    default_value: HashMap<&'static str, Num>,
    /// The hardware probe of the encode node, once `narrow_encoders` took it.
    hardware: Option<HardwareProbe>,
    operator_encoder_allowed: Option<Vec<String>>,
    operator_encoder_value: Option<String>,
    pre_webrtc_encoder: Option<String>,
    webrtc_encoder_fallback: Option<String>,
    /// A client asserted the encoder during the webrtc leg, so the stash does not apply.
    pub encoder_client_set: bool,
    /// Command-line tokens no setting took, warned about by name.
    pub unknown_args: Vec<String>,
}

/// The settings that name a file with a secret in it. On Windows such a file is read only where no
/// other account may read it, and a service is installed with none that several may.
pub const SECRET_FILES: [&str; 4] = [
    "basic_auth_password_file",
    "tokens_file",
    "https_key",
    "rtc_config_json",
];

/// The text of the file at `path`, which holds a secret. Whoever set its mode decided who reads it.
#[cfg(target_os = "linux")]
fn read_secret(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// The text of the file at `path`, which holds a secret: refused where another account may read or
/// change it, since a file takes the readers of its folder, and in most folders those are everyone.
#[cfg(windows)]
fn read_secret(path: &Path) -> std::io::Result<String> {
    use selkies_winsec::files::{Others, open_checked};
    std::io::read_to_string(open_checked(path, Others::MayNothing)?)
}

fn definition(name: &str) -> Option<&'static SettingDef> {
    DEFINITIONS.iter().find(|d| d.name == name)
}

/// Split a comma-separated list into its non-empty trimmed items.
fn items(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The command line's raw value for each setting, the last one given where there are several.
/// Tokens no setting takes are returned for the warning.
pub(crate) fn scan_args(args: &[String]) -> (HashMap<&'static str, String>, Vec<String>) {
    let (found, unknown) = scan_each(args);
    let found = found.into_iter().map(|(def, value)| (def.name, value));
    (found.collect(), unknown)
}

/// Why `args` may not be where every account reads them, as it does the arguments of a service: one
/// is a secret, or an address that carries one, or no setting takes it, which a misspelled secret
/// looks like. The names are resolved as the server resolves them, and no value is repeated.
pub fn refuse_open_args(args: &[String]) -> Result<(), String> {
    let (found, unknown) = scan_each(args);
    for (def, value) in found {
        let name = def.name;
        // The address of a webhook is often all that a sender needs.
        if (def.sensitive && !SECRET_FILES.contains(&name)) || name == "audit_webhook_url" {
            return Err(format!("{name} is a secret"));
        }
        if holds_credentials(&value) {
            return Err(format!(
                "the address in {name} carries a user or a query, which may be a secret"
            ));
        }
    }
    match unknown.first() {
        Some(token) if token.starts_with("--") => {
            let name = token.split('=').next().unwrap_or_default();
            Err(format!("no setting is called {name}"))
        }
        Some(_) => Err("one of these belongs to no setting".to_string()),
        None => Ok(()),
    }
}

/// Whether a URL in `value` names a user or has something behind its path, where tokens go.
fn holds_credentials(value: &str) -> bool {
    value.split("://").skip(1).any(|rest| {
        let rest = rest.split_whitespace().next().unwrap_or_default();
        let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
        authority.contains('@') || rest.contains(['?', '#'])
    })
}

/// Each setting the command line names with its raw value, in order: `--name value`,
/// `--name=value`, the underscore spelling, a unique prefix as argparse takes one, and a bare bool
/// flag as `true`. Tokens no setting takes come back beside them.
fn scan_each(args: &[String]) -> (Vec<(&'static SettingDef, String)>, Vec<String>) {
    let mut found = Vec::new();
    let mut unknown = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let token = &args[i];
        i += 1;
        if !token.starts_with("--") {
            unknown.push(token.clone());
            continue;
        }
        let (flag, inline) = match token.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (token.as_str(), None),
        };
        let spelled = flag.trim_start_matches("--").replace('-', "_");
        let exact = DEFINITIONS.iter().find(|d| d.name == spelled);
        let def = exact.or_else(|| {
            let candidates: Vec<&SettingDef> = DEFINITIONS
                .iter()
                .filter(|d| d.name.starts_with(&spelled))
                .collect();
            (candidates.len() == 1).then(|| candidates[0])
        });
        let Some(def) = def else {
            unknown.push(token.clone());
            continue;
        };
        let value = match inline {
            Some(v) => v,
            None if def.kind == Kind::Bool => {
                if i < args.len() && !args[i].starts_with('-') {
                    i += 1;
                    args[i - 1].clone()
                } else {
                    "true".to_string()
                }
            }
            None => {
                if i < args.len() {
                    i += 1;
                    args[i - 1].clone()
                } else {
                    unknown.push(token.clone());
                    continue;
                }
            }
        };
        found.push((def, value));
    }
    (found, unknown)
}

/// The built-in default of `def` as text.
#[cfg(target_os = "linux")]
fn default_text(def: &SettingDef, _env: &dyn Fn(&str) -> Option<String>) -> String {
    def.default.to_string()
}

/// The built-in default of `def` as text. Where the table's is a path of Unix it is one in the state
/// directory here, as the environment `env` reads places it, or none where that names no place; no
/// certificate is configured, so one is made; no playback device is named, so what all of them play
/// is recorded; and the interfaces have the names of Windows.
#[cfg(windows)]
fn default_text(def: &SettingDef, env: &dyn Fn(&str) -> Option<String>) -> String {
    let name = match def.name {
        "https_cert" | "https_key" | "audio_device_name" => return String::new(),
        "rtc_config_json" => "rtc.json",
        "app_ready_file" => "appready",
        // What `selkies service password` makes.
        "basic_auth_password_file" => "password.txt",
        "webrtc_statistics_dir" => "statistics",
        // The switches whose networks Windows translates: Hyper-V's, WSL's, and that of containers.
        "webrtc_ignore_interfaces" => {
            return "vEthernet (Default Switch), vEthernet (WSL*, vEthernet (nat)".to_string();
        }
        _ => return def.default.to_string(),
    };
    selkies_winsec::files::state_dir_in(|name| env(name).map(Into::into))
        .map(|dir| dir.join(name).to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Settings {
    /// Resolve every setting from the command line and the environment.
    ///
    /// Unrecognized arguments are tolerated so a wrapper can pass its own through, which
    /// also means a misspelled flag is accepted and ignored rather than rejected; the caller
    /// warns about each by name (`unknown_args`), since a setting that never took its value
    /// looks the same as one left at its default.
    pub fn parse(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Settings {
        let (cli, unknown) = scan_args(args);
        let mut s = Settings {
            values: HashMap::new(),
            overridden: HashSet::new(),
            allowed: DEFINITIONS
                .iter()
                .filter(|d| !d.allowed.is_empty())
                .map(|d| (d.name, d.allowed.iter().map(|a| a.to_string()).collect()))
                .collect(),
            default_value: DEFINITIONS
                .iter()
                .filter_map(|d| d.default_value.map(|v| (d.name, Num::of(v))))
                .collect(),
            hardware: None,
            operator_encoder_allowed: None,
            operator_encoder_value: None,
            pre_webrtc_encoder: None,
            webrtc_encoder_fallback: None,
            encoder_client_set: false,
            unknown_args: unknown,
        };
        for def in DEFINITIONS {
            let std_env = env(&format!("SELKIES_{}", def.name.to_uppercase()));
            let fallback = def.env_vars.iter().find_map(|v| env(v));
            let cli_val = cli.get(def.name).cloned();
            let mut is_override = cli_val.is_some() || std_env.is_some() || fallback.is_some();
            let mut raw = cli_val
                .or(std_env)
                .or(fallback)
                .unwrap_or_else(|| default_text(def, env));
            if is_override && def.kind != Kind::List && raw.trim().is_empty() {
                is_override = false;
                raw = default_text(def, env);
            }
            let value = match s.parse_value(def, &raw, &mut is_override) {
                Ok(v) => v,
                Err(e) => {
                    error!(target: "settings", "Could not parse setting '{}' with value '{raw}'. Using default. Error: {e}", def.name);
                    s.parse_value(def, def.default, &mut false)
                        .unwrap_or_else(|_| Value::Str(def.default.to_string()))
                }
            };
            if is_override {
                s.overridden.insert(def.name);
            }
            s.values.insert(def.name, value);
        }
        s.resolve_manual_resolution();
        s.post_process();
        s
    }

    /// Parse one setting's text by its type, narrowing menus and spans as an override does.
    fn parse_value(
        &mut self,
        def: &'static SettingDef,
        raw: &str,
        is_override: &mut bool,
    ) -> Result<Value, String> {
        match def.kind {
            Kind::Bool => {
                let locked = raw
                    .trim()
                    .to_lowercase()
                    .split('|')
                    .skip(1)
                    .any(|part| part.trim() == "locked");
                Ok(Value::Bool(BoolSetting {
                    on: parse_bool(Some(raw), false),
                    locked,
                }))
            }
            Kind::Enum | Kind::List => {
                let master: Vec<String> = def.allowed.iter().map(|a| a.to_string()).collect();
                if !*is_override {
                    return Ok(if def.kind == Kind::Enum {
                        Value::Str(def.default.to_string())
                    } else {
                        Value::List(items(def.default))
                    });
                }
                if def.kind == Kind::List
                    && matches!(raw.trim().to_lowercase().as_str(), "" | "none")
                {
                    self.allowed.insert(def.name, Vec::new());
                    return Ok(Value::List(Vec::new()));
                }
                let mut user: Vec<String> = items(raw);
                if def.name == "encoder" {
                    user = user.iter().map(|i| canonical_encoder(i)).collect();
                }
                let user: Vec<String> = user
                    .into_iter()
                    .map(|item| {
                        master
                            .iter()
                            .find(|m| m.to_lowercase() == item.to_lowercase())
                            .cloned()
                            .unwrap_or(item)
                    })
                    .collect();
                let valid: Vec<String> = user
                    .iter()
                    .filter(|i| master.contains(i))
                    .cloned()
                    .collect();
                if def.kind == Kind::Enum
                    && let Some((lo, hi)) = def.value_range
                    && user.len() == 1
                    && let Ok(n) = user[0].parse::<f64>()
                    && lo <= n
                    && n <= hi
                {
                    // '128000.0' must not reach int consumers.
                    let text = if n == n.trunc() {
                        format!("{}", n as i64)
                    } else {
                        user[0].clone()
                    };
                    return Ok(Value::Str(text));
                }
                if !valid.is_empty() {
                    self.allowed.insert(def.name, valid.clone());
                    return Ok(if def.kind == Kind::Enum {
                        Value::Str(valid[0].clone())
                    } else {
                        Value::List(valid)
                    });
                }
                *is_override = false;
                if !user.is_empty() {
                    warn!(target: "settings", "Invalid value(s) '{raw}' for {}; keeping the full allowed set with the system default.", def.name);
                }
                let defaults: Vec<String> = items(def.default)
                    .into_iter()
                    .filter(|i| master.contains(i))
                    .collect();
                Ok(if def.kind == Kind::Enum {
                    Value::Str(
                        defaults
                            .first()
                            .cloned()
                            .unwrap_or_else(|| def.default.to_string()),
                    )
                } else {
                    Value::List(defaults)
                })
            }
            Kind::Int | Kind::Float => {
                let text = raw.trim();
                let mut n: f64 = if def.kind == Kind::Int {
                    text.parse::<i64>().map_err(|e| e.to_string())? as f64
                } else {
                    text.parse::<f64>().map_err(|e| e.to_string())?
                };
                let orig = n;
                if let Some(lo) = def.min {
                    n = n.max(lo);
                }
                if let Some(hi) = def.max {
                    n = n.min(hi);
                }
                if n != orig {
                    warn!(target: "settings", "Setting '{}' value {} out of range [{},{}], clamped to {}",
                        def.name, Num::of(orig), def.min.map(|v| Num::of(v).to_string()).unwrap_or("None".into()),
                        def.max.map(|v| Num::of(v).to_string()).unwrap_or("None".into()), Num::of(n));
                }
                Ok(if def.kind == Kind::Int {
                    Value::Int(n as i64)
                } else {
                    Value::Float(n)
                })
            }
            Kind::Str => Ok(Value::Str(raw.to_string())),
            Kind::Range => {
                let mut span: Option<(Num, Num)> = None;
                let mut initial: Option<Num> = None;
                for token in items(raw) {
                    match split_span(&token) {
                        Some((a, b)) => span = Some((Num::parse(a)?, Num::parse(b)?)),
                        None => initial = Some(Num::parse(&token)?),
                    }
                }
                if span.is_none() && initial.is_none() {
                    return Err("no span or value given".into());
                }
                match span {
                    None => {
                        let initial = initial.unwrap();
                        let (def_lo, def_hi) = default_span(def)?;
                        self.default_value.insert(def.name, initial);
                        Ok(Value::Range(def_lo.min(initial), def_hi.max(initial)))
                    }
                    Some((a, b)) => {
                        let (lo, hi) = (a.min(b), a.max(b));
                        if let Some(initial) = initial {
                            let clamped = lo.max(initial.min(hi));
                            if clamped != initial {
                                warn!(target: "settings", "Setting '{}' initial value {initial} outside span {lo}-{hi}, clamped to {clamped}", def.name);
                            }
                            self.default_value.insert(def.name, clamped);
                        } else if let Some(current) = self.default_value.get(def.name).copied() {
                            self.default_value.insert(def.name, lo.max(current.min(hi)));
                        }
                        Ok(Value::Range(lo, hi))
                    }
                }
            }
        }
    }

    /// Another machine's screen (`vnc_url`) needs no compositor here: the session is driven the way
    /// an X server is, with the machine in its place, whatever `wayland` says.
    fn resolve_remote_display(&mut self) {
        if self.vnc_url().is_empty() || !self.bool_setting("wayland").on {
            return;
        }
        info!(target: "settings", "vnc_url names the display; no Wayland compositor is started for it.");
        self.values.insert(
            "wayland",
            Value::Bool(BoolSetting {
                on: false,
                locked: true,
            }),
        );
    }

    /// Manual-resolution mode follows a positive manual width or height override, or an
    /// explicit `manual_resolution`: 0 is both the built-in default and the no-manual-width
    /// sentinel, so a templated launcher emitting `--manual-width 0` must not lock the display
    /// to 1024x768.
    fn resolve_manual_resolution(&mut self) {
        let width_overridden =
            self.overridden.contains("manual_width") && self.int_value("manual_width") > 0;
        let height_overridden =
            self.overridden.contains("manual_height") && self.int_value("manual_height") > 0;
        let manual = self.bool_setting("manual_resolution").on;
        if width_overridden || height_overridden || manual {
            info!(target: "settings", "A manual resolution setting was activated; locking to manual mode.");
            self.values.insert(
                "manual_resolution",
                Value::Bool(BoolSetting {
                    on: true,
                    locked: true,
                }),
            );
            if self.int_value("manual_width") <= 0 {
                self.values.insert("manual_width", Value::Int(1024));
                info!(target: "settings", "Manual width not set or invalid, defaulting to 1024.");
            }
            if self.int_value("manual_height") <= 0 {
                self.values.insert("manual_height", Value::Int(768));
                info!(target: "settings", "Manual height not set or invalid, defaulting to 768.");
            }
        }
    }

    /// Take the basic-authentication password from `basic_auth_password_file` where no password
    /// was given directly, marking it given so the credential check passes. The file's trailing
    /// newline is dropped, as an editor or `echo` leaves one; an unreadable or empty file, and
    /// one [`read_secret`] refuses, leaves the password unset and says why, naming the file and never
    /// its content. The default's, where there is one, need not be there.
    fn read_password_file(&mut self) {
        let path = self
            .str_value("basic_auth_password_file")
            .trim()
            .to_string();
        if path.is_empty() || self.overridden.contains("basic_auth_password") {
            return;
        }
        match read_secret(Path::new(&path)) {
            Ok(text) => {
                let password = text.trim_end_matches(['\n', '\r']).to_string();
                if password.is_empty() {
                    error!(target: "settings", "The basic-auth password file {path} is empty.");
                    return;
                }
                self.set_str("basic_auth_password", password);
                self.overridden.insert("basic_auth_password");
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && !self.overridden.contains("basic_auth_password_file") => {}
            Err(e) => {
                error!(target: "settings", "Could not read the basic-auth password file {path}: {e}.");
            }
        }
    }

    /// Normalize and cross-check settings whose meaning spans several entries: the subfolder
    /// stored the one way that composes (empty, or a leading slash and no trailing one), the
    /// transport mode lowercased, CRF alone where rate control is locked off, the paint-over
    /// and thread defaults, microphone requiring audio, the clipboard and start policies
    /// normalized, the TURN username defaulted, and a public listener as the both-family
    /// wildcard address.
    fn post_process(&mut self) {
        self.read_password_file();
        self.resolve_remote_display();
        let subfolder = self
            .str_value("subfolder")
            .trim()
            .trim_matches('/')
            .to_string();
        self.set_str(
            "subfolder",
            if subfolder.is_empty() {
                String::new()
            } else {
                format!("/{subfolder}")
            },
        );

        let mut mode = self.str_value("mode").trim().to_lowercase();
        if !["websockets", "webtransport", "webrtc"].contains(&mode.as_str()) {
            warn!(target: "settings", "Invalid mode value {:?}; using 'websockets'.", self.str_value("mode"));
            mode = "websockets".into();
        }
        self.set_str("mode", mode);

        self.apply_webrtc_encoder_filter();

        if !self.bool_setting("enable_rate_control").on {
            if self.overridden.contains("rate_control_mode")
                && self.str_value("rate_control_mode") != "crf"
            {
                warn!(target: "settings", "Ignoring rate_control_mode={}: enable_rate_control is false, so the encoder runs CRF.", self.str_value("rate_control_mode"));
            }
            self.set_str("rate_control_mode", "crf".into());
            self.allowed.insert("rate_control_mode", vec!["crf".into()]);
        }
        self.resolve_paint_over_default();
        self.resolve_cpu_encode_threading_default();
        self.resolve_audio_target_buffer_default();

        if !self.bool_setting("audio_enabled").on && self.bool_setting("microphone_enabled").on {
            warn!(target: "settings", "Microphone support requires audio to be enabled. Disabling microphone support.");
            let locked = self.bool_setting("microphone_enabled").locked;
            self.values.insert(
                "microphone_enabled",
                Value::Bool(BoolSetting { on: false, locked }),
            );
        }

        let clip = self
            .str_value("enable_clipboard")
            .split('|')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let clip = match clip.as_str() {
            "1" => "true",
            "0" => "false",
            mode => mode,
        };
        if !matches!(clip, "true" | "false" | "in" | "out") {
            warn!(target: "settings", "Invalid enable_clipboard value {:?}; using 'true'.", self.str_value("enable_clipboard"));
            self.set_str("enable_clipboard", "true".into());
        } else {
            self.set_str("enable_clipboard", clip.into());
        }

        for name in ["microphone_on_start", "webcam_on_start"] {
            let raw = self.str_value(name).to_string();
            let mode = raw.split('|').next().unwrap_or("").trim().to_lowercase();
            // The bool spellings these settings once took are still read.
            let mode = match mode.as_str() {
                "1" => "true".to_string(),
                "0" => "false".to_string(),
                _ => mode,
            };
            if !matches!(mode.as_str(), "true" | "false" | "demand") {
                warn!(target: "settings", "Invalid {name} value {raw:?}; using 'false'.");
                self.set_str(name, "false".into());
            } else {
                self.set_str(name, mode);
            }
        }

        if self.str_value("turn_rest_username").is_empty() {
            self.set_str("turn_rest_username", "selkies".into());
        }
        if self.bool_setting("public").on {
            self.set_str("addr", "0.0.0.0,::".into());
        }
    }

    /// Whether a setting was given on the command line or in the environment; one left to
    /// its default, or overridden to the empty string, reads as not provided.
    pub fn was_provided(&self, name: &str) -> bool {
        self.overridden.contains(name)
    }

    /// The setting's resolved value.
    pub fn value(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// Replace a string or enum setting's value (a transport switch, a client's encoder pick).
    pub fn set_str(&mut self, name: &'static str, value: String) {
        self.values.insert(name, Value::Str(value));
    }

    /// Replace a bool setting's value, keeping its lock.
    pub fn set_bool(&mut self, name: &'static str, on: bool) {
        let locked = self.bool_setting(name).locked;
        self.values
            .insert(name, Value::Bool(BoolSetting { on, locked }));
    }

    pub(crate) fn bool_setting(&self, name: &str) -> BoolSetting {
        match self.values.get(name) {
            Some(Value::Bool(b)) => *b,
            _ => BoolSetting {
                on: false,
                locked: false,
            },
        }
    }

    pub(crate) fn str_value(&self, name: &str) -> &str {
        match self.values.get(name) {
            Some(Value::Str(s)) => s,
            _ => "",
        }
    }

    pub(crate) fn list_value(&self, name: &str) -> &[String] {
        match self.values.get(name) {
            Some(Value::List(l)) => l,
            _ => &[],
        }
    }

    pub(crate) fn int_value(&self, name: &str) -> i64 {
        match self.values.get(name) {
            Some(Value::Int(i)) => *i,
            Some(Value::Float(f)) => *f as i64,
            _ => 0,
        }
    }

    pub(crate) fn float_value(&self, name: &str) -> f64 {
        match self.values.get(name) {
            Some(Value::Float(f)) => *f,
            Some(Value::Int(i)) => *i as f64,
            _ => 0.0,
        }
    }

    pub(crate) fn range_value(&self, name: &str) -> (Num, Num) {
        match self.values.get(name) {
            Some(Value::Range(lo, hi)) => (*lo, *hi),
            _ => (Num::Int(0), Num::Int(0)),
        }
    }

    /// A range's initial value: the operator's, else the table's.
    pub fn range_default(&self, name: &str) -> Option<Num> {
        self.default_value.get(name).copied()
    }

    /// The values an enum or list setting allows after the operator's narrowing, first the
    /// default; empty for a name that is neither.
    pub fn enum_allowed(&self, name: &str) -> Vec<String> {
        self.allowed.get(name).cloned().unwrap_or_default()
    }

    /// The DRI render-node index hardware encoders open: `encode_dri` names a node, else
    /// `gpu_id` picks one, else `AUTO_ENCODE_NODE`. `None` where no session encodes on
    /// hardware: `gpu_id` -1, an unusable `encode_dri`, or software encoding locked on.
    pub fn encode_node_index(&self) -> Option<i32> {
        let use_cpu = self.bool_setting("use_cpu");
        if use_cpu.on && use_cpu.locked {
            return None;
        }
        let node = self.str_value("encode_dri");
        if !node.is_empty() {
            let index = parse_dri_node_to_index(node);
            if index >= 0 && self.absent_encode_dri().is_some() {
                warn!(target: "display", "DRI node '{node}' does not exist. VA-API will be disabled, and NVENC takes the first NVIDIA GPU, if there is one.");
            }
            return (index >= 0).then_some(index);
        }
        match parse_gpu_id(self.str_value("gpu_id")) {
            None => Some(AUTO_ENCODE_NODE),
            Some(gid) if gid < 0 => None,
            Some(gid) => Some(gid),
        }
    }

    /// The path `encode_dri` names, where this host has nothing by it. Its index stands for a GPU
    /// with no driver to route by, which `pixelflux` takes for an NVIDIA card without its node.
    /// On Windows the path is a number alone.
    pub fn absent_encode_dri(&self) -> Option<&str> {
        let node = self.str_value("encode_dri");
        (cfg!(target_os = "linux") && !node.is_empty() && !Path::new(node).exists()).then_some(node)
    }

    /// The backends that serve each video codec on this host, by codec name, or `None`
    /// before `narrow_encoders` took the probe, so no consumer hides a choice on a guess.
    pub fn encoder_backends(&self) -> Option<HashMap<&'static str, CodecBackends>> {
        let hardware = self.hardware.as_ref()?;
        let software = software_encoders();
        let sw_fullcolor = software_fullcolor();
        let sw_formats = software_formats();
        let ten_bit = |backend: Option<&str>,
                       formats: &HashMap<&'static str, Vec<String>>,
                       codec: &str|
         -> Option<TenBit> {
            backend?;
            let listed = formats.get(codec).cloned().unwrap_or_default();
            Some(TenBit {
                chroma_420: listed.iter().any(|f| f == "420-10"),
                chroma_444: listed.iter().any(|f| f == "444-10"),
            })
        };
        Some(
            CODEC_LABELS
                .iter()
                .map(|(codec, _)| *codec)
                .filter(|codec| *codec != "jpeg")
                .map(|codec| {
                    let hw = hardware.encoders.get(codec).copied();
                    let sw = software.get(codec).copied();
                    (
                        codec,
                        CodecBackends {
                            hardware: hw.map(str::to_string),
                            software: sw.map(str::to_string),
                            fullcolor: Sides {
                                hardware: hw.map(|_| hardware.fullcolor.contains(&codec)),
                                software: sw.map(|_| sw_fullcolor.contains(&codec)),
                            },
                            ten_bit: Sides {
                                hardware: ten_bit(hw, &hardware.formats, codec),
                                software: ten_bit(sw, &sw_formats, codec),
                            },
                            cbr_streams: hw.is_some()
                                && hardware.constant_rate_streams.contains(&codec),
                        },
                    )
                })
                .collect(),
        )
    }

    /// Whether a `video_fullcolor` session on this encoder streams 4:4:4 from this host: by
    /// the encode node's engine where the codec has one and software is not forced, else by
    /// the build's software encoder. VA-API and Media Foundation refuse a 4:4:4 they lack rather
    /// than streaming 4:2:0, so that session is the software encoder's too.
    pub fn encoder_fullcolor(&self, encoder: &str, use_cpu: bool) -> Option<bool> {
        let backends = self.encoder_backends()?;
        let served = backends.get(codec_for_encoder(&canonical_encoder(encoder)))?;
        if use_cpu || served.hardware.is_none() {
            return served.fullcolor.software;
        }
        if served.fullcolor.hardware == Some(false)
            && matches!(
                served.hardware.as_deref(),
                Some("vaapi" | "mediafoundation")
            )
            && served.fullcolor.software == Some(true)
        {
            return Some(true);
        }
        served.fullcolor.hardware
    }

    /// Whether a CBR session on this encoder runs under Turbo whatever `video_streaming_mode`
    /// says: it runs on the encode node's engine, which keeps a constant rate only while every
    /// frame is coded (`CodecBackends::cbr_streams`). A session the software encoder takes, as
    /// a forced one does, or a 4:4:4 or 10-bit one the engine lacks and the software encoder
    /// codes (`encoder_fullcolor`, `encoder_ten_bit`), streams as asked.
    pub fn cbr_streams(
        &self,
        encoder: &str,
        use_cpu: bool,
        fullcolor: bool,
        ten_bit: bool,
    ) -> bool {
        let Some(backends) = self.encoder_backends() else {
            return false;
        };
        let Some(served) = backends.get(codec_for_encoder(&canonical_encoder(encoder))) else {
            return false;
        };
        let software_takes = |hardware: Option<bool>, software: Option<bool>| {
            hardware == Some(false) && software == Some(true)
        };
        let ten_bit_on = |table: &Option<TenBit>, side_fullcolor: Option<bool>| {
            table.as_ref().map(|t| {
                if fullcolor && side_fullcolor == Some(true) {
                    t.chroma_444
                } else {
                    t.chroma_420
                }
            })
        };
        served.cbr_streams
            && !use_cpu
            && !(fullcolor && software_takes(served.fullcolor.hardware, served.fullcolor.software))
            && !(ten_bit
                && software_takes(
                    ten_bit_on(&served.ten_bit.hardware, served.fullcolor.hardware),
                    ten_bit_on(&served.ten_bit.software, served.fullcolor.software),
                ))
    }

    /// Whether a `video_10bit` session on this encoder streams 10 bits from this host; each
    /// side answers at the chroma it would run.
    pub fn encoder_ten_bit(&self, encoder: &str, use_cpu: bool, fullcolor: bool) -> Option<bool> {
        let backends = self.encoder_backends()?;
        let served = backends.get(codec_for_encoder(&canonical_encoder(encoder)))?;
        let carried = |table: &Option<TenBit>, side_fullcolor: Option<bool>| -> Option<bool> {
            let t = table.as_ref()?;
            Some(if fullcolor && side_fullcolor == Some(true) {
                t.chroma_444
            } else {
                t.chroma_420
            })
        };
        let software = carried(&served.ten_bit.software, served.fullcolor.software);
        let hardware = carried(&served.ten_bit.hardware, served.fullcolor.hardware);
        if use_cpu || served.hardware.is_none() {
            return software;
        }
        if fullcolor
            && served.fullcolor.hardware == Some(false)
            && served.fullcolor.software == Some(true)
        {
            return software;
        }
        match hardware {
            Some(true) => Some(true),
            _ => software.filter(|&s| s).or(hardware),
        }
    }

    /// Whether a session on this encoder comes up on the codec it names rather than
    /// demoting; true for every encoder while the hardware side is unknown.
    pub fn encoder_served(&self, encoder: &str) -> bool {
        let Some(backends) = self.encoder_backends() else {
            return true;
        };
        let encoder = canonical_encoder(encoder);
        if CPU_ONLY_ENCODERS.contains(&encoder.as_str()) {
            return true;
        }
        backends
            .get(codec_for_encoder(&encoder))
            .map(|s| s.software.is_some() || s.hardware.is_some())
            .unwrap_or(false)
    }

    /// Where an encoder sits on the fallback ladder, lowest taken first.
    pub fn encoder_rung(&self, encoder: &str) -> (usize, usize) {
        let group = if encoder == "jpeg" {
            2
        } else {
            let hw = self.encoder_backends().and_then(|b| {
                b.get(codec_for_encoder(encoder))
                    .and_then(|s| s.hardware.clone())
            });
            if hw.is_some() { 0 } else { 1 }
        };
        let order = if group == 0 {
            HARDWARE_LADDER
        } else {
            ENCODER_LADDER
        };
        (
            group,
            order
                .iter()
                .position(|e| *e == encoder)
                .unwrap_or(order.len()),
        )
    }

    /// Probe the encode node in place and narrow the encoder menu to what it serves
    /// ([`Settings::narrow_encoders`]); the server runs the probe beside its startup instead
    /// ([`encoder_probe::start`]).
    pub fn resolve_encoder_backends(&mut self) {
        let probe = match self.encode_node_index() {
            None => HardwareProbe::default(),
            Some(node) => hardware_probe(node, self.str_value("auto_gpu")),
        };
        self.narrow_encoders(probe);
    }

    /// Take the hardware probe of the encode node and narrow the encoder menu to the encoders
    /// this host serves: an operator's pick that is not served falls back to the lowest served
    /// rung with a warning, and a menu narrowed to nothing reverts to every served encoder.
    pub fn narrow_encoders(&mut self, probe: HardwareProbe) {
        self.hardware = Some(probe);
        let operator_allowed = self
            .operator_encoder_allowed
            .clone()
            .unwrap_or_else(|| self.enum_allowed("encoder"));
        let mut served: Vec<String> = operator_allowed
            .iter()
            .filter(|e| self.encoder_served(e))
            .cloned()
            .collect();
        let dropped: Vec<String> = operator_allowed
            .iter()
            .filter(|e| !served.contains(e))
            .cloned()
            .collect();
        if served.is_empty() {
            served = ENCODER_CODECS
                .iter()
                .map(|(e, _)| e.to_string())
                .filter(|e| self.encoder_served(e))
                .collect();
            warn!(target: "settings", "No encoder of the configured menu ({}) is served on this host; offering {}.", operator_allowed.join(", "), served.join(", "));
        } else if !dropped.is_empty() {
            info!(target: "settings", "Encoders not served on this host are left off the menu: {}", dropped.join(", "));
        }
        self.operator_encoder_allowed = Some(served.clone());
        let value = self
            .operator_encoder_value
            .clone()
            .unwrap_or_else(|| self.str_value("encoder").to_string());
        if !served.contains(&value) {
            let fallback = served
                .iter()
                .min_by_key(|e| self.encoder_rung(e))
                .cloned()
                .unwrap_or_else(|| "h264enc".into());
            warn!(target: "settings", "Encoder {value:?} is not served on this host; using {fallback:?}.");
            self.operator_encoder_value = Some(fallback.clone());
            if self.str_value("encoder") == value {
                self.set_str("encoder", fallback);
            }
        }
        self.allowed.insert("encoder", served);
        self.apply_webrtc_encoder_filter();
    }

    /// Bring the `encoder` knob, the published menu and the value, in line with the
    /// transport: in webrtc mode both are brought into the WebRTC-producible subset of the
    /// operator's menu and a choice that cannot stream falls back with a warning; a switch
    /// back to websockets restores the operator's menu and value, and a client's
    /// websockets-only pick stashed by the clamp where the client asserted nothing newer.
    pub fn apply_webrtc_encoder_filter(&mut self) {
        if self.operator_encoder_allowed.is_none() {
            self.operator_encoder_allowed = Some(self.enum_allowed("encoder"));
            self.operator_encoder_value = Some(self.str_value("encoder").to_string());
        }
        let operator_allowed = self.operator_encoder_allowed.clone().unwrap();
        if self.str_value("mode") != "webrtc" {
            self.allowed.insert("encoder", operator_allowed.clone());
            if !operator_allowed.contains(&self.str_value("encoder").to_string()) {
                let v = self.operator_encoder_value.clone().unwrap_or_default();
                self.set_str("encoder", v);
            }
            if let Some(stash) = self.pre_webrtc_encoder.take() {
                if !self.encoder_client_set
                    && Some(self.str_value("encoder").to_string()) == self.webrtc_encoder_fallback
                    && operator_allowed.contains(&stash)
                {
                    self.set_str("encoder", stash);
                }
                self.webrtc_encoder_fallback = None;
            }
            return;
        }
        let mut allowed: Vec<String> = operator_allowed
            .iter()
            .filter(|e| WEBRTC_ENCODER_CHOICES.contains(&e.as_str()))
            .cloned()
            .collect();
        if allowed.is_empty() {
            allowed = WEBRTC_ENCODER_CHOICES
                .iter()
                .filter(|e| self.encoder_served(e))
                .map(|e| e.to_string())
                .collect();
        }
        self.allowed.insert("encoder", allowed.clone());
        let current = self.str_value("encoder").to_string();
        if !allowed.contains(&current) {
            let fallback = allowed
                .iter()
                .min_by_key(|e| self.encoder_rung(e))
                .cloned()
                .unwrap_or_else(|| "h264enc".into());
            if self.was_provided("encoder") {
                warn!(target: "settings", "Encoder {current:?} is not available for WebRTC ({}); using {fallback:?}.", allowed.join(", "));
            }
            self.pre_webrtc_encoder = Some(current);
            self.webrtc_encoder_fallback = Some(fallback.clone());
            self.encoder_client_set = false;
            self.set_str("encoder", fallback);
        } else {
            self.pre_webrtc_encoder = None;
            self.webrtc_encoder_fallback = None;
        }
    }

    /// Default paint-over off while Turbo drives a video encoder and on otherwise, JPEG
    /// included; an operator's value wins. Called again on a transport switch.
    pub fn resolve_paint_over_default(&mut self) {
        if self.was_provided("use_paint_over_quality") {
            return;
        }
        let on = canonical_encoder(self.str_value("encoder")) == "jpeg"
            || !self.bool_setting("video_streaming_mode").on;
        self.set_bool("use_paint_over_quality", on);
    }

    /// Default the software encode threads off for a VP8 session and on for any other, so
    /// the payload a page first takes already says what the session encoder runs with.
    pub fn resolve_cpu_encode_threading_default(&mut self) {
        if self.was_provided("cpu_encode_threading") {
            return;
        }
        let on = effective_cpu_encode_threading(self.str_value("encoder"), None, true, false);
        self.set_bool("cpu_encode_threading", on);
    }

    /// Start `audio_target_buffer_ms` at an operator's `audio_frame_duration_ms` where that is one of
    /// its packet durations and nothing sets the buffer itself.
    fn resolve_audio_target_buffer_default(&mut self) {
        if self.was_provided("audio_target_buffer_ms") {
            return;
        }
        let packet = self.audio_frame_duration_ms().to_string();
        if packet
            .parse::<f64>()
            .is_ok_and(|ms| ms <= AUDIO_PACKET_MAX_MS)
        {
            self.set_str("audio_target_buffer_ms", packet);
        }
    }

    /// The packet duration a buffer of `buffer_ms` runs with: the longest `audio_frame_duration_ms`
    /// allows up to the buffer and [`AUDIO_PACKET_MAX_MS`], or its shortest where all are longer.
    fn audio_packet_for(&self, buffer_ms: &str) -> Option<String> {
        let most = buffer_ms.parse::<f64>().ok()?.min(AUDIO_PACKET_MAX_MS);
        let mut allowed: Vec<(f64, String)> = self
            .enum_allowed("audio_frame_duration_ms")
            .into_iter()
            .filter_map(|text| Some((text.parse().ok()?, text)))
            .collect();
        allowed.sort_by(|a, b| a.0.total_cmp(&b.0));
        let fits = allowed.iter().rposition(|(ms, _)| *ms <= most);
        (!allowed.is_empty()).then(|| allowed.swap_remove(fits.unwrap_or(0)).1)
    }

    /// The packet duration a WebSockets or WebTransport capture starts with: what an operator's
    /// `audio_target_buffer_ms` runs with, else `audio_frame_duration_ms`.
    pub fn audio_packet_ms(&self) -> String {
        self.was_provided("audio_target_buffer_ms")
            .then(|| self.audio_packet_for(self.audio_target_buffer_ms()))
            .flatten()
            .unwrap_or_else(|| self.audio_frame_duration_ms().to_string())
    }

    /// The packet duration a page's pick gives: the pick where a buffer `audio_target_buffer_ms`
    /// allows runs with it, else the one the capture starts with.
    pub fn audio_packet_picked(&self, pick: String) -> String {
        let offered = self
            .enum_allowed("audio_target_buffer_ms")
            .iter()
            .any(|buffer| self.audio_packet_for(buffer).as_ref() == Some(&pick));
        if offered {
            pick
        } else {
            self.audio_packet_ms()
        }
    }

    /// Whether a connecting page starts with `pipeline` on: a shared viewer and a second
    /// display page keep the built-in start state whatever the settings say, and the
    /// microphone and webcam policies' `demand` starts nothing at connect.
    pub fn pipeline_starts_on(&self, pipeline: &str, display_id: &str, viewer: bool) -> bool {
        if viewer || display_id != "primary" {
            return matches!(pipeline, "video" | "audio" | "gamepad");
        }
        let name = format!("{pipeline}_on_start");
        match self.values.get(name.as_str()) {
            Some(Value::Str(s)) => s == "true",
            Some(Value::Bool(b)) => b.on,
            _ => false,
        }
    }

    /// The `allowed` list a client is told about for an enum, with the server's resolved
    /// value merged in when it sits off the curated stops but inside the value range, so
    /// every dashboard's control lands on the value the server runs. Numeric lists stay sorted.
    fn published_enum_allowed(&self, def: &SettingDef, value: &str) -> Vec<String> {
        let allowed = self.enum_allowed(def.name);
        if allowed.is_empty() || allowed.iter().any(|a| a == value) {
            return allowed;
        }
        let Some((lo, hi)) = def.value_range else {
            return allowed;
        };
        let Ok(numeric) = value.parse::<f64>() else {
            return allowed;
        };
        let Ok(numbers) = allowed
            .iter()
            .map(|a| a.parse::<f64>())
            .collect::<Result<Vec<_>, _>>()
        else {
            return allowed;
        };
        if !(lo <= numeric && numeric <= hi) {
            return allowed;
        }
        let mut merged: Vec<(f64, String)> = numbers.into_iter().zip(allowed).collect();
        merged.push((numeric, value.to_string()));
        merged.sort_by(|a, b| a.0.total_cmp(&b.0));
        merged.into_iter().map(|(_, item)| item).collect()
    }

    /// The client-facing settings snapshot shared by both transports: every setting that is
    /// neither server-local nor sensitive with its `value`, `locked` and `overridden` flags
    /// and its enum or range metadata, plus the clipboard gates derived from
    /// `enable_clipboard`, the start and on-demand booleans of the microphone and webcam
    /// policies, `encoder_backends` once the startup probe ran, and `apps_catalog`: the URL the page
    /// reads the apps catalog from, empty where this server serves it (`/api/apps/`).
    pub fn client_payload(&self) -> Map<String, Json> {
        let mut out = Map::new();
        for def in DEFINITIONS {
            if def.client_excluded || def.sensitive {
                continue;
            }
            let Some(value) = self.values.get(def.name) else {
                continue;
            };
            let mut entry = Map::new();
            match value {
                Value::Bool(b) => {
                    entry.insert("value".into(), json!(b.on));
                    entry.insert("locked".into(), json!(b.locked));
                }
                other => {
                    entry.insert("value".into(), other.to_json());
                }
            }
            let overridden = self.overridden.contains(def.name);
            entry.insert("overridden".into(), json!(overridden));
            // On Windows the density is the desktop's own, set or not (`display::dpi_fixed`).
            if OPERATOR_LOCKED_WHEN_OVERRIDDEN.contains(&def.name) && (overridden || cfg!(windows))
            {
                entry.insert("locked".into(), json!(true));
            }
            match def.kind {
                Kind::Range => {
                    if let Value::Range(lo, hi) = value {
                        entry.insert("min".into(), json!(lo));
                        entry.insert("max".into(), json!(hi));
                    }
                    if let Some(d) = self.default_value.get(def.name) {
                        entry.insert("default".into(), json!(d));
                    }
                }
                Kind::Enum => {
                    if self.allowed.contains_key(def.name) {
                        let v = match value {
                            Value::Str(s) => s.clone(),
                            other => other.to_json().to_string(),
                        };
                        entry.insert(
                            "allowed".into(),
                            json!(self.published_enum_allowed(def, &v)),
                        );
                    }
                }
                Kind::List => {
                    if let Some(a) = self.allowed.get(def.name) {
                        entry.insert("allowed".into(), json!(a));
                    }
                }
                _ => {}
            }
            out.insert(def.name.to_string(), Json::Object(entry));
        }
        let clip = self.str_value("enable_clipboard");
        out.insert(
            "clipboard_enabled".into(),
            json!({"value": clip != "false"}),
        );
        out.insert(
            "clipboard_in_enabled".into(),
            json!({"value": clip == "true" || clip == "in"}),
        );
        out.insert(
            "clipboard_out_enabled".into(),
            json!({"value": clip == "true" || clip == "out"}),
        );
        for pipeline in ["microphone", "webcam"] {
            let mode = self.str_value(&format!("{pipeline}_on_start")).to_string();
            if let Some(Json::Object(entry)) = out.get_mut(&format!("{pipeline}_on_start")) {
                entry.insert("value".into(), json!(mode == "true"));
            }
            out.insert(
                format!("{pipeline}_on_demand"),
                json!({"value": mode == "demand"}),
            );
        }
        if let Some(backends) = self.encoder_backends() {
            out.insert("encoder_backends".into(), json!({"value": backends}));
        }
        let catalog = match self.apps_catalog_source() {
            AppsCatalog::Remote(url) => url,
            AppsCatalog::Repo(_) | AppsCatalog::File(_) => String::new(),
        };
        out.insert("apps_catalog".into(), json!({"value": catalog}));
        out
    }

    /// Snapshot of effective settings for a diagnostics bundle, redacting every secret,
    /// password, token, TURN credential, and TURN/STUN address by default.
    pub fn diagnostics_settings(&self) -> serde_json::Map<String, Json> {
        let mut out = serde_json::Map::new();
        for def in table::DEFINITIONS {
            if is_redacted_diagnostic_setting(def) {
                let is_set = self.values.get(def.name).is_some_and(|v| match v {
                    Value::Str(s) => !s.is_empty(),
                    Value::Bool(b) => b.on,
                    Value::Int(n) => *n != 0,
                    Value::Float(f) => *f != 0.0,
                    Value::List(l) => !l.is_empty(),
                    Value::Range(_, _) => true,
                });
                out.insert(
                    def.name.into(),
                    if is_set {
                        json!("[redacted]")
                    } else {
                        Json::Null
                    },
                );
                continue;
            }
            if let Some(val) = self.values.get(def.name) {
                let json_val = match val {
                    Value::Str(s) => json!(crate::log::scrub_log_line(s)),
                    Value::List(l) => json!(
                        l.iter()
                            .map(|item| crate::log::scrub_log_line(item))
                            .collect::<Vec<_>>()
                    ),
                    other => other.to_json(),
                };
                out.insert(def.name.into(), json_val);
            }
        }
        out
    }

    /// Cached GPU / hardware-encoder probe summary for diagnostics (does not re-probe GPUs on
    /// request).
    pub fn diagnostics_gpu(&self) -> Json {
        let probe = self.hardware.as_ref().map(|h| {
            json!({
                "encoders": h.encoders,
                "fullcolor": h.fullcolor,
                "formats": h.formats,
                "constant_rate_streams": h.constant_rate_streams,
            })
        });
        json!({
            "gpu_present": crate::stats::gpu_present(),
            "encoder_backends": self.encoder_backends(),
            "hardware_probe": probe,
        })
    }

    /// Where the apps catalog is read, by precedence: a local repository, since the runner then
    /// installs only what it holds; else `apps_catalog`, a file where it names no http or https
    /// URL (a `file://` URL's path, on no host or `localhost`, percent-decoded; `~` expanded;
    /// made absolute), and none for a URL of another scheme or a file on another host.
    pub fn apps_catalog_source(&self) -> AppsCatalog {
        let repo = self.apps_repo_path();
        if !repo.is_empty() {
            return AppsCatalog::Repo(repo);
        }
        let catalog = self.apps_catalog().trim();
        let lowered = catalog.to_ascii_lowercase();
        if lowered.starts_with("http://") || lowered.starts_with("https://") {
            return AppsCatalog::Remote(catalog.to_string());
        }
        let path = if lowered.starts_with("file://") {
            let rest = &catalog["file://".len()..];
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
                percent_encoding::percent_decode_str(path)
                    .decode_utf8()
                    .map(|p| p.into_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else if catalog.contains("://") {
            String::new()
        } else {
            catalog.to_string()
        };
        if path.is_empty() {
            return AppsCatalog::File(String::new());
        }
        AppsCatalog::File(absolute_path(&path))
    }

    /// The proot-apps local repository as an absolute path, or empty for the remote one.
    pub fn apps_repo_path(&self) -> String {
        let folder = self.str_value("apps_repo_folder").trim();
        if folder.is_empty() {
            return String::new();
        }
        absolute_path(folder)
    }

    /// Clamp or validate one client-provided setting against the server's limits, the
    /// sanitizer shared by both transports: ranges clamp into the span (integral values stay
    /// ints), ints and floats into declared bounds, locked bools keep the server value, an
    /// enum outside `allowed` falls back to the server's own value, never to `allowed[0]`.
    /// A `None` client value resolves to the server value or default for the type; an
    /// unknown name yields `None`.
    pub fn sanitize_client_setting(
        &self,
        name: &str,
        client_value: Option<&Json>,
        target: &str,
    ) -> Option<Json> {
        let def = definition(name)?;
        let server = self.values.get(name)?;
        let Some(client) = client_value else {
            return Some(match (def.kind, server) {
                (Kind::Range, Value::Range(lo, hi)) => {
                    if lo == hi {
                        json!(lo)
                    } else {
                        self.default_value
                            .get(name)
                            .map(|d| json!(d))
                            .unwrap_or(Json::Null)
                    }
                }
                (Kind::Bool, Value::Bool(b)) => json!(b.on),
                (_, other) => other.to_json(),
            });
        };
        let as_text = |v: &Json| -> String {
            match v {
                Json::String(s) => s.clone(),
                Json::Bool(b) => {
                    if *b {
                        "True".into()
                    } else {
                        "False".into()
                    }
                }
                other => other.to_string(),
            }
        };
        let as_number = |v: &Json| -> Option<f64> {
            match v {
                Json::Number(n) => n.as_f64(),
                Json::String(s) => s.trim().parse().ok(),
                Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            }
        };
        let fallback = || -> Json {
            self.default_value
                .get(name)
                .map(|d| json!(d))
                .unwrap_or_else(|| match def.kind {
                    Kind::Int => def.default.parse::<i64>().map_or(Json::Null, |n| json!(n)),
                    Kind::Float => def.default.parse::<f64>().map_or(Json::Null, |n| json!(n)),
                    _ => json!(def.default),
                })
        };
        match (def.kind, server) {
            (Kind::Range, Value::Range(lo, hi)) => {
                let Some(n) = as_number(client).filter(|n| n.is_finite()) else {
                    return Some(fallback());
                };
                let numeric = Num::of(n);
                let sanitized = lo.max(numeric.min(*hi));
                if sanitized != numeric {
                    warn!(target: target, "Client value for '{name}' ({}) was clamped to {sanitized} (server range: {lo}-{hi}).", as_text(client));
                }
                Some(json!(sanitized))
            }
            (Kind::Enum, Value::Str(server_value)) => {
                let allowed = self.enum_allowed(name);
                let mut text = as_text(client);
                if name == "encoder" {
                    text = canonical_encoder(&text);
                }
                if allowed.contains(&text) {
                    return Some(json!(text));
                }
                let server_default = if server_value.is_empty() {
                    def.default.to_string()
                } else {
                    server_value.clone()
                };
                if text == server_default {
                    return Some(json!(server_default));
                }
                warn!(target: target, "Client value for '{name}' ('{text}') is not in the allowed list {allowed:?}. Using server default '{server_default}'.");
                Some(json!(server_default))
            }
            (Kind::Int | Kind::Float, _) => {
                let Some(n) = as_number(client).filter(|n| n.is_finite()) else {
                    return Some(fallback());
                };
                let sanitized = if def.kind == Kind::Int { n.trunc() } else { n };
                let lo = def.min.unwrap_or(INT_SETTING_DEFAULT_MIN);
                let hi = def.max.unwrap_or(INT_SETTING_DEFAULT_MAX);
                let clamped = sanitized.clamp(lo, hi);
                if clamped != sanitized {
                    warn!(target: target, "Client value for '{name}' ({}) was clamped to {} (bounds: {}-{}).", as_text(client), Num::of(clamped), Num::of(lo), Num::of(hi));
                }
                Some(if def.kind == Kind::Int {
                    json!(clamped as i64)
                } else {
                    json!(clamped)
                })
            }
            (Kind::Bool, Value::Bool(b)) => {
                let client_bool = matches!(as_text(client).to_lowercase().as_str(), "true" | "1");
                if b.locked {
                    if client_bool != b.on {
                        warn!(target: target, "Client tried to change locked setting '{name}' to '{client_bool}'. Request ignored, using server value '{}'.", b.on);
                    }
                    return Some(json!(b.on));
                }
                Some(json!(client_bool))
            }
            _ => Some(client.clone()),
        }
    }

    /// The `--help` text: every setting with its flags, environment names, and help.
    pub fn help_text(epilog: &str) -> String {
        let mut out = String::from(
            "usage: selkies [options]\n\nSelkies WebSocket Streaming Server\n\noptions:\n",
        );
        for def in DEFINITIONS {
            let mut flags = format!("--{}", def.name.replace('_', "-"));
            if def.name.contains('_') {
                flags.push_str(&format!(", --{}", def.name));
            }
            let mut env = format!("Env: SELKIES_{}", def.name.to_uppercase());
            if !def.env_vars.is_empty() {
                env.push_str(&format!(" (or {})", def.env_vars.join(", ")));
            }
            out.push_str(&format!("  {flags}\n      {} ({env})\n", def.help));
        }
        out.push('\n');
        out.push_str(epilog);
        out.push('\n');
        out
    }
}

/// Split `a-b` where both sides are numbers; a lone negative number is not a span.
fn split_span(token: &str) -> Option<(&str, &str)> {
    let bytes = token.as_bytes();
    for (i, &b) in bytes.iter().enumerate().skip(1) {
        if b == b'-' {
            let (a, rest) = token.split_at(i);
            let b_part = &rest[1..];
            if a.trim().parse::<f64>().is_ok() && b_part.trim().parse::<f64>().is_ok() {
                return Some((a.trim(), b_part.trim()));
            }
        }
    }
    None
}

/// A range setting's built-in span.
fn default_span(def: &SettingDef) -> Result<(Num, Num), String> {
    let (a, b) =
        split_span(def.default).ok_or_else(|| format!("default {:?} is no span", def.default))?;
    let (lo, hi) = (Num::parse(a)?, Num::parse(b)?);
    Ok((lo.min(hi), lo.max(hi)))
}

/// Where the apps catalog is read ([`Settings::apps_catalog_source`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppsCatalog {
    /// A proot-apps local repository's folder, absolute: its `metadata/` catalog, else the
    /// applications it holds.
    Repo(String),
    /// A catalog file on the server, absolute, its icons in `img/` beside it; empty for none.
    File(String),
    /// A catalog at an http or https URL, its icons under `img/` beside it.
    Remote(String),
}

impl Default for AppsCatalog {
    /// No catalog.
    fn default() -> AppsCatalog {
        AppsCatalog::File(String::new())
    }
}

/// A configured path with `~` expanded, made absolute and normalized.
fn absolute_path(path: &str) -> String {
    let expanded = crate::core::expand_user(path);
    std::path::absolute(&expanded)
        .map(|p| p.components().collect::<std::path::PathBuf>())
        .unwrap_or(expanded)
        .to_string_lossy()
        .into_owned()
}

static GLOBAL: OnceLock<RwLock<Settings>> = OnceLock::new();

/// Install the process's settings; a second call is ignored.
pub fn install(settings: Settings) {
    let _ = GLOBAL.set(RwLock::new(settings));
}

/// The process's settings for reading.
///
/// A thread that holds them may read them again, as a statement that asks for two settings or a
/// caller that keeps the guard across a helper does: the read is recursive, so it passes a writer
/// that waits for the first one to end, where a fair read would queue behind that writer and hang
/// both. A thread that holds [`settings_mut`] may not.
pub fn settings() -> RwLockReadGuard<'static, Settings> {
    GLOBAL.get().expect("settings installed").read_recursive()
}

/// The process's settings for reading when installed, or `None` in standalone HTTP tests where
/// no global settings table was initialized.
pub fn try_settings() -> Option<RwLockReadGuard<'static, Settings>> {
    GLOBAL.get().map(RwLock::read_recursive)
}

/// The process's settings for a change (a transport switch, a client's pick).
pub fn settings_mut() -> RwLockWriteGuard<'static, Settings> {
    GLOBAL.get().expect("settings installed").write()
}

/// Whether a setting carries secrets, credentials, TURN/STUN addresses, or operator-private
/// hooks that must be redacted in diagnostics exports.
fn is_redacted_diagnostic_setting(def: &SettingDef) -> bool {
    def.sensitive
        || matches!(
            def.name,
            "turn_host"
                | "turn_host_command"
                | "turn_port"
                | "turn_username"
                | "turn_password"
                | "turn_shared_secret"
                | "turn_rest_uri"
                | "turn_rest_username"
                | "turn_rest_api_key"
                | "cloudflare_turn_token_id"
                | "cloudflare_turn_api_token"
                | "rtc_config_json"
                | "stun_host"
                | "stun_port"
                | "basic_auth_user"
                | "basic_auth_password"
                | "basic_auth_viewonly_password"
                | "basic_auth_password_file"
                | "master_token"
                | "tokens_file"
                | "https_key"
                | "computer_use_token"
                | "audit_webhook_url"
                | "audit_webhook_token"
                | "pelorus_api_key"
                | "pelorus_endpoint"
                | "vnc_url"
                | "vnc_username"
                | "run_after_connect"
                | "run_after_disconnect"
        )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::http::testing::rerun_alone;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Settings {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let env_map: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Settings::parse(&args, &|k| env_map.get(k).cloned())
    }

    #[test]
    fn the_still_limit_preserves_the_lossless_boolean_prefix() {
        let s = parse(&["--video-l", "--video-png-still-max-mib=8"], &[]);
        assert!(s.video_lossless_still().on);
        assert_eq!(s.video_png_still_max_mib(), 8);
        assert!(s.unknown_args.is_empty());
    }

    #[test]
    fn the_still_limit_is_set_by_the_server_and_does_not_enable_refreshes() {
        let env = [("SELKIES_VIDEO_PNG_STILL_MAX_MIB", "8")];
        let defaults = parse(&[], &[]);
        assert_eq!(
            defaults.video_png_still_max_mib(),
            i64::from(pixelflux::still::DEFAULT_MAX_MIB)
        );
        let larger = parse(&[], &env);
        assert_eq!(larger.video_png_still_max_mib(), 8);
        assert!(!larger.video_lossless_still().on);
        let payload = larger.client_payload();
        assert!(!payload.contains_key("video_png_still_max_mib"));
        assert_eq!(payload["video_lossless_still"]["value"], json!(false));
        for (raw, expected) in [("0", 1), ("4", 4), ("6", 6), ("999", 8), ("bad", 4)] {
            let s = parse(&["--video-png-still-max-mib", raw], &env);
            assert_eq!(s.video_png_still_max_mib(), expected);
        }
    }

    /// A path of Unix would land at the root of whatever drive the server was started on, which every
    /// account may write.
    #[cfg(windows)]
    #[test]
    fn no_default_is_a_path_of_unix() {
        let env = |name: &str| (name == "LOCALAPPDATA").then(|| r"C:\Local".to_string());
        let s = Settings::parse(&[], &env);
        assert_eq!((s.https_cert(), s.https_key()), ("", ""));
        assert_eq!(s.rtc_config_json(), r"C:\Local\Selkies\rtc.json");
        for def in DEFINITIONS {
            let text = default_text(def, &env);
            assert!(!text.starts_with('/'), "{}: {text}", def.name);
        }
        let args = ["--https-cert=/c.pem".to_string()];
        assert_eq!(Settings::parse(&args, &env).https_cert(), "/c.pem");
        assert_eq!(Settings::parse(&[], &|_| None).rtc_config_json(), "");
    }

    /// The table's is a source of PulseAudio, which WASAPI takes for the ID of an endpoint it does not
    /// have, so a server nobody named a device to would record nothing.
    #[cfg(windows)]
    #[test]
    fn no_playback_device_is_named_by_default() {
        let named = |args: &[&str]| parse(args, &[]).audio_device_name().to_string();
        assert_eq!(named(&[]), "");
        assert_eq!(named(&["--audio-device-name="]), "");
        let endpoint = "{0.0.0.00000000}.{5a1cbd3c}";
        assert_eq!(named(&["--audio-device-name", endpoint]), endpoint);
    }

    /// A thread that holds the settings reads them again while a writer waits for the first read
    /// to end, as the encoder probe's answer does when it lands inside such a read at start.
    #[test]
    fn a_nested_read_passes_a_waiting_writer() {
        if rerun_alone("settings::tests::a_nested_read_passes_a_waiting_writer") {
            return;
        }
        install(parse(&[], &[]));
        let (done, nested) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let held = settings();
            std::thread::spawn(|| settings_mut().set_bool("debug", true));
            while GLOBAL.get().unwrap().try_read().is_some() {
                std::thread::yield_now();
            }
            assert!(
                !settings().debug().on,
                "the writer waits for the first read"
            );
            drop(held);
            while !settings().debug().on {
                std::thread::yield_now();
            }
            done.send(()).unwrap();
        });
        nested
            .recv_timeout(Duration::from_secs(10))
            .expect("the second read returns, and the write follows the first");
    }

    /// The session and window manager settings read their environment variables: the
    /// defaults leave everything on but the restart, and each can be turned off, a locked
    /// desktop mode and a locked maximize keeping their locks.
    #[test]
    fn the_session_settings_read_their_environment() {
        let s = parse(&[], &[]);
        assert!(s.session_switch().on && s.wm_maximize().on && s.wm_decorations().on);
        assert!(s.wm_menus().on && s.wm_keybinds().on && !s.app_restart().on);
        assert_eq!(s.wm_buttons(), "minimize,maximize,close");
        let s = parse(
            &[],
            &[
                ("SELKIES_DESKTOP", "false|locked"),
                ("SELKIES_SESSION_SWITCH", "false"),
                ("SELKIES_APP_RESTART", "true"),
                ("SELKIES_WM_MAXIMIZE", "false"),
                ("SELKIES_WM_DECORATIONS", "false"),
                ("SELKIES_WM_BUTTONS", "close"),
                ("SELKIES_WM_MENUS", "false"),
                ("SELKIES_WM_KEYBINDS", "false"),
            ],
        );
        let desktop = s.desktop();
        assert!(!desktop.on && desktop.locked);
        assert!(!s.session_switch().on && s.app_restart().on && !s.wm_maximize().on);
        assert!(!s.wm_decorations().on && !s.wm_menus().on && !s.wm_keybinds().on);
        assert_eq!(s.wm_buttons(), "close");
        let s = parse(&[], &[("SELKIES_WM_BUTTONS", "none")]);
        assert_eq!(s.wm_buttons(), "none");
        assert!(
            !s.wm_maximize().locked,
            "maximizing is not kept unless locked"
        );
        let kiosk = parse(&[], &[("SELKIES_WM_MAXIMIZE", "true|locked")]).wm_maximize();
        assert!(
            kiosk.on && kiosk.locked,
            "a kiosk keeps the windows maximized"
        );
    }

    #[test]
    fn defaults_resolve() {
        let s = parse(&[], &[]);
        assert_eq!(s.port(), 8080);
        assert_eq!(s.addr(), "localhost");
        assert!(!s.public().on);
        assert_eq!(s.framerate(), (Num::Int(8), Num::Int(240)));
        assert_eq!(s.range_default("framerate"), Some(Num::Int(60)));
        assert_eq!(s.mode(), "websockets");
        assert!(!s.was_provided("port"));
    }

    #[test]
    fn vigembus_is_used_only_where_it_is_named() {
        let driver = |value| parse(&[], value).gamepad_driver().to_string();
        let own = cfg!(feature = "gamepad-driver");
        let default = if own { "selkies" } else { "none" };
        assert_eq!(driver(&[]), default);
        assert_eq!(driver(&[("SELKIES_GAMEPAD_DRIVER", "auto")]), default);
        assert_eq!(
            driver(&[("SELKIES_GAMEPAD_DRIVER", "vigembus")]),
            "vigembus"
        );
    }

    #[test]
    fn the_audio_buffer_sets_the_packet_duration_up_to_10_ms() {
        let run = |env: &[(&str, &str)]| {
            let s = parse(&[], env);
            (s.audio_target_buffer_ms().to_string(), s.audio_packet_ms())
        };
        const BUFFER: &str = "SELKIES_AUDIO_TARGET_BUFFER_MS";
        const PACKET: &str = "SELKIES_AUDIO_FRAME_DURATION_MS";
        let case = |env: &[(&str, &str)], buffer: &str, packet: &str| {
            assert_eq!(run(env), (buffer.into(), packet.into()), "{env:?}");
        };
        case(&[], "10", "10");
        case(&[(BUFFER, "2.5")], "2.5", "2.5");
        case(&[(BUFFER, "160")], "160", "10");
        case(&[(BUFFER, "40,10")], "40", "10");
        case(&[(BUFFER, "30")], "10", "10");
        // The packet duration alone goes on as it did.
        case(&[(PACKET, "5")], "5", "5");
        case(&[(PACKET, "20")], "10", "20");
        // Together the buffer picks among the durations allowed.
        case(&[(BUFFER, "40"), (PACKET, "5")], "40", "5");
        case(&[(BUFFER, "2.5"), (PACKET, "10,5")], "2.5", "5");
        case(&[(BUFFER, "10"), (PACKET, "20,40")], "10", "20");
    }

    #[test]
    fn a_page_picks_only_packets_the_allowed_buffers_run_with() {
        let picked = |env: &[(&str, &str)], pick: &str| {
            parse(&[], env).audio_packet_picked(pick.to_string())
        };
        assert_eq!(picked(&[], "2.5"), "2.5");
        assert_eq!(
            picked(&[], "40"),
            "10",
            "no buffer runs with a 40 ms packet"
        );
        let fixed = [("SELKIES_AUDIO_TARGET_BUFFER_MS", "40")];
        assert_eq!(picked(&fixed, "2.5"), "10");
        let narrowed = [("SELKIES_AUDIO_TARGET_BUFFER_MS", "5,20")];
        assert_eq!(picked(&narrowed, "2.5"), "5");
        assert_eq!(picked(&narrowed, "10"), "10", "a 20 ms buffer's packet");
        let long = [("SELKIES_AUDIO_FRAME_DURATION_MS", "20")];
        assert_eq!(picked(&long, "20"), "20");
    }

    /// The dashboard hides the slider on a single allowed value and starts it at `value`.
    #[test]
    fn the_page_is_told_the_audio_buffers_it_may_pick() {
        let entry = |env: &[(&str, &str)]| {
            let payload = parse(&[], env).client_payload();
            let entry = &payload["audio_target_buffer_ms"];
            (entry["value"].clone(), entry["allowed"].clone())
        };
        assert_eq!(
            entry(&[]),
            (
                json!("10"),
                json!(["2.5", "5", "10", "20", "40", "80", "160"])
            )
        );
        let fixed = [("SELKIES_AUDIO_TARGET_BUFFER_MS", "40")];
        assert_eq!(entry(&fixed), (json!("40"), json!(["40"])));
    }

    /// A list starts at its first codec and offers them all; the dashboard hides the selector on a
    /// single one.
    #[test]
    fn the_page_is_told_the_audio_codecs_it_may_pick() {
        let told = |args: &[&str]| {
            let s = parse(args, &[]);
            let entry = s.client_payload()["audio_codec"].clone();
            assert_eq!(entry["value"], json!(s.audio_codec()), "{args:?}");
            (s.audio_codec().to_string(), entry["allowed"].clone())
        };
        let both = |first: &str| (first.to_string(), json!(["opus", "pcm"]));
        assert_eq!(told(&[]), both("opus"));
        assert_eq!(told(&["--audio-codec=opus,pcm"]), both("opus"));
        let (codec, mut offered) = told(&["--audio-codec=pcm,opus"]);
        offered
            .as_array_mut()
            .unwrap()
            .sort_by_key(|codec| codec.to_string());
        assert_eq!((codec, offered), both("pcm"));
        for only in ["opus", "pcm"] {
            let fixed = (only.to_string(), json!([only]));
            assert_eq!(told(&[&format!("--audio-codec={only}")]), fixed);
        }
    }

    #[test]
    fn precedence_cli_over_env_over_fallback() {
        let s = parse(
            &["--port", "9000"],
            &[("SELKIES_PORT", "9100"), ("CUSTOM_WS_PORT", "9200")],
        );
        assert_eq!(s.port(), 9000);
        let s = parse(&[], &[("SELKIES_PORT", "9100"), ("CUSTOM_WS_PORT", "9200")]);
        assert_eq!(s.port(), 9100);
        let s = parse(&[], &[("CUSTOM_WS_PORT", "9200")]);
        assert_eq!(s.port(), 9200);
        assert!(s.was_provided("port"));
    }

    #[test]
    fn bool_flag_bare_locked_and_underscore_spelling() {
        let s = parse(&["--public"], &[]);
        assert!(s.public().on);
        assert_eq!(s.addr(), "0.0.0.0,::");
        let s = parse(&["--enable_resize=false|locked"], &[]);
        assert_eq!(
            s.enable_resize(),
            BoolSetting {
                on: false,
                locked: true
            }
        );
        let s = parse(&[], &[("SELKIES_ENABLE_RESIZE", "TRUE")]);
        assert!(s.enable_resize().on);
    }

    #[test]
    fn empty_override_means_default_and_unknown_args_kept() {
        let s = parse(&["--bogus-flag", "1", "--port="], &[]);
        assert_eq!(s.port(), 8080);
        assert!(!s.was_provided("port"));
        assert_eq!(
            s.unknown_args,
            vec!["--bogus-flag".to_string(), "1".to_string()]
        );
    }

    #[test]
    fn range_syntax() {
        let s = parse(&["--framerate", "30"], &[]);
        assert_eq!(s.framerate(), (Num::Int(8), Num::Int(240)));
        assert_eq!(s.range_default("framerate"), Some(Num::Int(30)));
        let s = parse(&["--framerate", "300"], &[]);
        assert_eq!(s.framerate(), (Num::Int(8), Num::Int(300)));
        let s = parse(&["--framerate", "60,10-120"], &[]);
        assert_eq!(s.framerate(), (Num::Int(10), Num::Int(120)));
        let s = parse(&["--framerate", "500,10-120"], &[]);
        assert_eq!(s.range_default("framerate"), Some(Num::Int(120)));
        let s = parse(&["--framerate", "60-60"], &[]);
        assert_eq!(s.framerate(), (Num::Int(60), Num::Int(60)));
    }

    #[test]
    fn enum_narrowing_and_invalid_override() {
        let s = parse(&["--encoder", "JPEG,h264enc"], &[]);
        assert_eq!(s.encoder(), "jpeg");
        assert_eq!(s.enum_allowed("encoder"), vec!["jpeg", "h264enc"]);
        let s = parse(&["--encoder", "x264enc"], &[]);
        assert_eq!(s.encoder(), "h264enc");
        let s = parse(&["--encoder", "bogus"], &[]);
        assert_eq!(s.encoder(), "h264enc");
        assert!(!s.was_provided("encoder"));
        assert!(s.enum_allowed("encoder").len() > 2);
    }

    /// An operator or a stored client setting naming an encoder off the menu, such as
    /// `h264enc-striped`, gets the server's encoder.
    #[test]
    fn an_encoder_off_the_menu_falls_back_to_the_server_value() {
        let s = parse(&["--encoder", "h264enc-striped"], &[]);
        assert_eq!(s.encoder(), "h264enc");
        assert!(!s.was_provided("encoder"));
        assert_eq!(
            s.sanitize_client_setting("encoder", Some(&json!("h264enc-striped")), "ws"),
            Some(json!("h264enc"))
        );
    }

    #[test]
    fn numeric_enum_in_range_value_keeps_menu() {
        let s = parse(&["--audio-bitrate", "6000"], &[]);
        assert_eq!(s.audio_bitrate(), "6000");
        let payload = s.client_payload();
        let allowed = payload["audio_bitrate"]["allowed"].as_array().unwrap();
        assert!(allowed.iter().any(|v| v == "6000"));
        assert!(allowed.len() > 1);
    }

    #[test]
    fn list_none_disables() {
        let s = parse(&["--file-transfers", "none"], &[]);
        assert!(s.file_transfers().is_empty());
        assert!(s.was_provided("file_transfers"));
    }

    #[test]
    fn manual_resolution_follows_a_positive_width() {
        let s = parse(&["--manual-width", "0"], &[]);
        assert!(!s.manual_resolution().on);
        let s = parse(&["--manual-width", "1280"], &[]);
        assert_eq!(
            s.manual_resolution(),
            BoolSetting {
                on: true,
                locked: true
            }
        );
        assert_eq!(s.manual_height(), 768);
    }

    #[test]
    fn a_password_file_supplies_the_password_a_direct_one_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("password");
        #[cfg(windows)]
        drop(selkies_winsec::files::create_private(&file).unwrap());
        std::fs::write(&file, "from-file\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let read = parse(&["--basic-auth-password-file", &path], &[]);
        assert_eq!(read.basic_auth_password(), "from-file");
        assert!(read.was_provided("basic_auth_password"));
        let direct = parse(
            &["--basic-auth-password-file", &path],
            &[("SELKIES_BASIC_AUTH_PASSWORD", "direct")],
        );
        assert_eq!(direct.basic_auth_password(), "direct");
        let missing = parse(
            &["--basic-auth-password-file", "/nonexistent/password"],
            &[],
        );
        assert!(!missing.was_provided("basic_auth_password"));
        assert_eq!(missing.basic_auth_password(), "");
    }

    /// A server started by hand takes the password `selkies service password` keeps.
    #[cfg(windows)]
    #[test]
    fn the_password_that_is_kept_for_the_user_is_the_default() {
        let local = tempfile::tempdir().unwrap();
        let env = [("LOCALAPPDATA", local.path().to_str().unwrap())];
        assert!(!parse(&[], &env).was_provided("basic_auth_password"));
        let dir = local.path().join("Selkies");
        std::fs::create_dir(&dir).unwrap();
        let mut file = selkies_winsec::files::create_private(&dir.join("password.txt")).unwrap();
        std::io::Write::write_all(&mut file, b"kept").unwrap();
        drop(file);
        assert_eq!(parse(&[], &env).basic_auth_password(), "kept");
        let direct = parse(&["--basic-auth-password=given"], &env);
        assert_eq!(direct.basic_auth_password(), "given");
    }

    /// What a folder in Program Files passes on to a file made in it.
    #[cfg(windows)]
    #[test]
    fn a_password_file_every_account_may_read_leaves_the_password_unset() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("password");
        std::fs::write(&file, "from-file\n").unwrap();
        crate::http::testing::let_users_read(&file);
        let read = parse(
            &["--basic-auth-password-file", &file.to_string_lossy()],
            &[],
        );
        assert!(!read.was_provided("basic_auth_password"));
        assert_eq!(read.basic_auth_password(), "");
        crate::http::require_configured_credentials(&read).unwrap_err();
    }

    #[test]
    fn a_secret_is_refused_where_every_account_reads_the_arguments() {
        let refused = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            refuse_open_args(&args).err()
        };
        for args in [
            &["--port=1", "--basic-auth-password=hunter2"][..],
            &["--master_token", "hunter2"],
            // As the server takes them: a prefix no other setting has, and the last of several.
            &["--master-tok=hunter2"],
            &["--turn-sh=hunter2"],
            &["--vnc-url=wss://h/p?vncticket=hunter2"],
            &[
                "--vnc-url=wss://h/p?vncticket=hunter2",
                "--vnc-url=wss://h/p",
            ],
            &["--vnc-url", "ws://u:hunter2@h/p"],
            &["--turn-rest-uri=https://h/turn?key=hunter2"],
            &["--audit-webhook-url=https://h/services/hunter2"],
            &["--run-after-connect=curl https://h/x#hunter2"],
            &["--master-tokn=hunter2"],
            &["--port=1", "hunter2"],
        ] {
            let why = refused(args).unwrap_or_else(|| panic!("{args:?}"));
            assert!(!why.contains("hunter2"), "{why}");
        }
        let open = [
            "--basic-auth-password-file=C:\\p.txt",
            "--https-key=C:\\k",
            "--tokens-file=C:\\t",
            "--vnc-url=wss://host:5900/path",
            "--turn-host=turn.example",
            "--secure-desktop",
        ];
        assert_eq!(refused(&open), None);
    }

    /// A new setting that names a file joins [`SECRET_FILES`], or the ones here that hold none.
    #[test]
    fn a_setting_that_names_a_file_says_whether_a_secret_is_in_it() {
        let open = ["app_ready_file", "https_cert", "ui_presets_file"];
        for def in DEFINITIONS {
            let file = ["_file", "_json", "_key", "_cert"]
                .iter()
                .any(|end| def.name.ends_with(end));
            // A key given as it is, and the switches of the keyboard's, name no file.
            let value = def.kind != Kind::Str || def.name.ends_with("api_key");
            if file && !value && !open.contains(&def.name) {
                assert!(SECRET_FILES.contains(&def.name), "{}", def.name);
            }
        }
        for name in SECRET_FILES {
            assert!(is_redacted_diagnostic_setting(definition(name).unwrap()));
        }
    }

    #[test]
    fn a_mode_is_one_of_three() {
        for (mode, is) in [
            ("websockets", "websockets"),
            ("WebTransport", "webtransport"),
            (" webrtc ", "webrtc"),
            ("quic", "websockets"),
        ] {
            assert_eq!(parse(&[], &[("SELKIES_MODE", mode)]).mode(), is);
        }
        assert_eq!(parse(&[], &[]).mode(), "websockets");
    }

    #[test]
    fn post_processing_rules() {
        let s = parse(
            &[
                "--subfolder",
                "desk/",
                "--mode",
                "WebRTC",
                "--enable-rate-control=false",
                "--rate-control-mode",
                "cbr",
            ],
            &[],
        );
        assert_eq!(s.subfolder(), "/desk");
        assert_eq!(s.mode(), "webrtc");
        assert_eq!(s.rate_control_mode(), "crf");
        assert_eq!(s.enum_allowed("rate_control_mode"), vec!["crf"]);
        assert!(!s.enum_allowed("encoder").iter().any(|e| e == "jpeg"));
        let s = parse(&["--audio-enabled=false", "--microphone-enabled"], &[]);
        assert!(!s.microphone_enabled().on);
        let s = parse(&["--microphone-on-start", "1"], &[]);
        assert_eq!(s.microphone_on_start(), "true");
    }

    #[test]
    fn clipboard_accepts_boolean_spellings() {
        for (value, expected) in [
            ("0", "false"),
            ("1", "true"),
            ("0|locked", "false"),
            (" False ", "false"),
            ("out", "out"),
        ] {
            let s = parse(&[], &[("SELKIES_ENABLE_CLIPBOARD", value)]);
            assert_eq!(s.enable_clipboard(), expected, "value: {value:?}");
        }
    }

    #[test]
    fn sanitizer_clamps_and_respects_locks() {
        let s = parse(&["--enable-resize=true|locked"], &[]);
        assert_eq!(
            s.sanitize_client_setting("framerate", Some(&json!(1000)), "ws"),
            Some(json!(240))
        );
        assert_eq!(
            s.sanitize_client_setting("framerate", Some(&json!(59.94)), "ws"),
            Some(json!(59.94))
        );
        assert_eq!(
            s.sanitize_client_setting("enable_resize", Some(&json!(false)), "ws"),
            Some(json!(true))
        );
        assert_eq!(
            s.sanitize_client_setting("encoder", Some(&json!("bogus")), "ws"),
            Some(json!("h264enc"))
        );
        assert_eq!(
            s.sanitize_client_setting("framerate", None, "ws"),
            Some(json!(60))
        );
        assert_eq!(
            s.sanitize_client_setting("no_such_setting", None, "ws"),
            None
        );
    }

    #[test]
    fn payload_shape() {
        let s = parse(&[], &[]);
        let p = s.client_payload();
        assert!(p.get("port").is_none());
        assert_eq!(p["framerate"]["min"], json!(8));
        assert_eq!(p["framerate"]["default"], json!(60));
        assert_eq!(p["enable_resize"]["locked"], json!(false));
        assert_eq!(p["clipboard_enabled"]["value"], json!(true));
        assert_eq!(p["microphone_on_demand"]["value"], json!(false));
        assert!(p.get("encoder_backends").is_none());
    }

    /// The webcam's ceiling reaches the page, whose WebSockets uplink encodes at it, in the
    /// kbit/s the WebRTC offer carries, held to its bounds.
    #[test]
    fn the_webcam_ceiling_reaches_the_page() {
        let s = parse(&["--webcam-max-bitrate=1500"], &[]);
        assert_eq!(s.webcam_max_bitrate(), 1500);
        assert_eq!(
            s.client_payload()["webcam_max_bitrate"]["value"],
            json!(1500)
        );
        assert_eq!(
            parse(&["--webcam-max-bitrate=10"], &[]).webcam_max_bitrate(),
            50,
            "a ceiling below the floor is raised to it"
        );
    }

    /// Diagnostics settings redact all tokens, passwords, TURN credentials, and TURN/STUN
    /// addresses while preserving non-sensitive diagnostics settings.
    #[test]
    fn diagnostics_settings_redacts_secrets_and_turn_addresses() {
        let secrets = [
            "super-secret-master-tok",
            "basic-pass-999",
            "view-pass-888",
            "cu-secret-777",
            "turn-pass-666",
            "turn-shared-555",
            "turn-user-444",
            "turn.private.internal",
            "rest-api-key-333",
            "cf-token-222",
            "pelorus-key-111",
            "audit-tok-000",
        ];
        let s = parse(
            &[
                "--master-token=super-secret-master-tok",
                "--basic-auth-password=basic-pass-999",
                "--basic-auth-viewonly-password=view-pass-888",
                "--computer-use-token=cu-secret-777",
                "--turn-password=turn-pass-666",
                "--turn-shared-secret=turn-shared-555",
                "--turn-username=turn-user-444",
                "--turn-host=turn.private.internal",
                "--turn-rest-uri=https://turn-user-444:rest-api-key-333@turn.private.internal/turn",
                "--turn-rest-api-key=rest-api-key-333",
                "--cloudflare-turn-api-token=cf-token-222",
                "--pelorus-api-key=pelorus-key-111",
                "--audit-webhook-token=audit-tok-000",
                "--encoder=x264enc",
            ],
            &[],
        );
        let diag = Json::Object(s.diagnostics_settings());
        for (name, value) in diag.as_object().unwrap() {
            let value = value.to_string();
            assert!(
                !secrets.iter().any(|secret| value.contains(secret)),
                "{name} is not redacted"
            );
        }
        assert_eq!(diag["master_token"], json!("[redacted]"));
        assert_eq!(diag["turn_host"], json!("[redacted]"));
        assert_eq!(diag["turn_password"], json!("[redacted]"));
        assert_eq!(diag["encoder"], json!("h264enc"));
    }

    /// The catalog is read from the URL the setting names, from a file where it names a path,
    /// and from a local repository over either, and the page is told the URL only where it reads
    /// one itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_apps_catalog_follows_the_setting_and_a_local_repository() {
        let s = parse(&[], &[]);
        let AppsCatalog::Remote(url) = s.apps_catalog_source() else {
            panic!("the default is a remote catalog")
        };
        assert!(url.starts_with("https://raw.githubusercontent.com/linuxserver/proot-apps/"));
        assert_eq!(s.client_payload()["apps_catalog"]["value"], json!(url));
        let s = parse(&["--apps-catalog=HTTPS://example.com/m.yml"], &[]);
        assert_eq!(
            s.apps_catalog_source(),
            AppsCatalog::Remote("HTTPS://example.com/m.yml".into())
        );
        for written in [
            "/srv/apps/m.yml",
            "file:///srv/apps/m.yml",
            "FILE:///srv/apps/m.yml",
            "file://localhost/srv/apps/m.yml",
            "/srv/apps/./m.yml",
        ] {
            let s = parse(&[&format!("--apps-catalog={written}")], &[]);
            assert_eq!(
                s.apps_catalog_source(),
                AppsCatalog::File("/srv/apps/m.yml".into()),
                "{written}"
            );
            assert_eq!(s.client_payload()["apps_catalog"]["value"], json!(""));
        }
        for elsewhere in ["ftp://host/m.yml", "file://nas/srv/apps/m.yml"] {
            assert_eq!(
                parse(&[&format!("--apps-catalog={elsewhere}")], &[]).apps_catalog_source(),
                AppsCatalog::File(String::new()),
                "{elsewhere} names no catalog here"
            );
        }
        assert_eq!(
            parse(&["--apps-catalog=file:///srv/my%20apps/m.yml"], &[]).apps_catalog_source(),
            AppsCatalog::File("/srv/my apps/m.yml".into())
        );
        let s = parse(
            &["--apps-catalog=/srv/apps/m.yml"],
            &[("PA_REPO_FOLDER", "/mnt/apps")],
        );
        assert_eq!(
            s.apps_catalog_source(),
            AppsCatalog::Repo("/mnt/apps".into())
        );
    }

    /// A CBR session runs under Turbo whatever the page asked only where it runs on an engine
    /// whose constant rate needs every frame coded: not on an engine without the need, not
    /// where software encoding is forced, and not where the software encoder takes a 4:4:4
    /// the engine lacks.
    #[test]
    fn cbr_forces_turbo_only_on_an_engine_that_needs_every_frame() {
        let mut s = parse(&[], &[]);
        assert!(
            !s.cbr_streams("h264enc", false, false, false),
            "before the probe"
        );
        let probe = |streams: Vec<&'static str>| HardwareProbe {
            encoders: HashMap::from([("h264", "vaapi"), ("h265", "vaapi")]),
            fullcolor: Vec::new(),
            formats: HashMap::from([
                ("h264", vec!["420-8".to_string()]),
                ("h265", vec!["420-8".to_string()]),
            ]),
            constant_rate_streams: streams,
        };
        s.hardware = Some(probe(vec!["h264"]));
        assert!(s.cbr_streams("h264enc", false, false, false));
        assert!(
            !s.cbr_streams("h265enc", false, false, false),
            "another codec's engine"
        );
        assert!(
            !s.cbr_streams("h264enc", true, false, false),
            "software forced"
        );
        assert_eq!(
            s.cbr_streams("h264enc", false, true, false),
            !software_fullcolor().contains(&"h264"),
            "a 4:4:4 the software encoder takes"
        );
        assert!(
            s.encoder_backends().unwrap()["h264"].cbr_streams,
            "the payload the page reads"
        );
        s.hardware = Some(probe(Vec::new()));
        assert!(!s.cbr_streams("h264enc", false, false, false));
    }
}
