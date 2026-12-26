/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Client settings scoping, five-tier precedence resolution, policy gating, and debounced syncing.
//!
//! This module mirrors Selkies' real client settings contracts from
//! `web/selkies-web-core/lib/conditional-settings.ts`, `lib/screen-scaling.ts`,
//! `lib/stream-density.ts`, and `web/selkies-dashboard/src/utils.ts`:
//!
//! - [`PER_DISPLAY_SETTINGS`] lists the exact 23 keys scoped per display (`_display2`).
//! - [`screen_scoped_key`], [`display_scoped_key`], and [`storage_key`] build canonical storage
//!   keys combining namespace prefix, display suffix, and `@<long>x<short>` screen identity.
//! - [`resolve_setting`] evaluates the five-tier precedence ladder from highest to lowest:
//!   1. [`SettingPrecedence::Locked`] (operator locked on server; control not renderable)
//!   2. [`SettingPrecedence::ExplicitClient`] (valid stored client override; derived settings
//!      require an explicit-choice marker)
//!   3. [`SettingPrecedence::ServerOverride`] (operator CLI/environment override)
//!   4. [`SettingPrecedence::Conditional`] (derived default such as HiDPI or DPI formulas)
//!   5. [`SettingPrecedence::ServerDefault`] (baseline server or built-in fallback)
//! - [`SettingsStore`] tracks server policy flags, client overrides, renderability, and a 500 ms
//!   trailing debounce queue for outbound setting updates.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::contract::{SettingPrecedence, TransportKind};

/// Default trailing debounce interval in milliseconds before dirty settings flush to the host.
pub const DEFAULT_DEBOUNCE_MS: u64 = 500;

/// Supported `scaling_dpi` stops in 25% increments from 96 DPI up to 288 DPI.
pub const DPI_STOPS: [u32; 9] = [96, 120, 144, 168, 192, 216, 240, 264, 288];

/// Baseline vertical pixel height corresponding to 96 DPI (100% scale).
pub const DPI_UNITY_ROWS: u32 = 1080;

/// Exact 23 per-display setting keys from `web/selkies-dashboard/src/utils.ts`.
pub const PER_DISPLAY_SETTINGS: &[&str] = &[
    "framerate",
    "video_crf",
    "video_fullcolor",
    "video_10bit",
    "video_streaming_mode",
    "jpeg_quality",
    "paint_over_jpeg_quality",
    "use_cpu",
    "cpu_encode_threading",
    "video_paintover_crf",
    "video_paintover_burst_frames",
    "use_paint_over_quality",
    "video_lossless_still",
    "manual_resolution",
    "manual_width",
    "manual_height",
    "encoder",
    "scaleLocallyManual",
    "use_browser_cursors",
    "rate_control_mode",
    "video_bitrate",
    "force_aligned_resolution",
    "scaling_dpi",
];

/// Settings kept per local screen geometry (`@<long>x<short>`).
pub const PER_SCREEN_SETTINGS: &[&str] = &["scaling_dpi", "useCssScaling", "use_css_scaling"];

/// Derived settings that only promote a stored client value to [`SettingPrecedence::ExplicitClient`]
/// when accompanied by an explicit-choice marker.
pub const EXPLICIT_MARKER_SETTINGS: &[&str] = &[
    "useCssScaling",
    "use_css_scaling",
    "rate_control_mode",
    "use_paint_over_quality",
    "cpu_encode_threading",
];

/// Suffix attached to explicit-choice marker keys in client storage.
pub const EXPLICIT_CHOICE_SUFFIX: &str = "_explicit_choice";

/// Canonical list of conditional setting server keys from `conditional-settings.ts`.
pub const CONDITIONAL_SETTING_KEYS: &[&str] = &[
    "use_css_scaling",
    "rate_control_mode",
    "use_browser_cursors",
    "video_fullcolor",
    "video_10bit",
    "video_streaming_mode",
    "use_paint_over_quality",
    "video_lossless_still",
    "use_cpu",
    "cpu_encode_threading",
    "force_aligned_resolution",
    "raw_pointer_motion",
    "mac_cmd_as_ctrl",
    "mac_ctrl_click_as_right_click",
    "keyboard_keys_only",
    "ime_preedit",
    "mac_option_as_alt",
    "media_artwork",
    "media_keys",
];

/// Maps a server setting key to its client storage key.
///
/// Only `use_css_scaling` differs (stored as `useCssScaling`); every other key maps to itself.
pub fn storage_key_for_server_key(server_key: &str) -> &str {
    match server_key {
        "use_css_scaling" => "useCssScaling",
        other => other,
    }
}

/// Returns `true` when `key` is scoped per display (gains `_display2` on secondary displays).
pub fn is_per_display_setting(key: &str) -> bool {
    PER_DISPLAY_SETTINGS.contains(&key)
}

/// Returns `true` when `key` is scoped per local monitor dimensions (`@<long>x<short>`).
pub fn is_per_screen_setting(key: &str) -> bool {
    PER_SCREEN_SETTINGS.contains(&key)
}

/// Returns `true` when `key` requires an explicit-choice marker for client overrides.
pub fn requires_explicit_marker(key: &str) -> bool {
    EXPLICIT_MARKER_SETTINGS.contains(&key)
}

/// Scopes `base_key` to a physical screen geometry using `@<long>x<short>` (longer side first).
///
/// Portrait and landscape orientations of the same monitor resolve to the same key. Returns
/// `base_key` unchanged when either dimension is zero.
pub fn screen_scoped_key(base_key: &str, width: u32, height: u32) -> String {
    if width == 0 || height == 0 {
        return base_key.to_owned();
    }
    let long = width.max(height);
    let short = width.min(height);
    format!("{base_key}@{long}x{short}")
}

/// Scopes `base_key` to a display identifier (`_display2`, etc.).
///
/// Empty identifiers and `"primary"` return `base_key` unchanged.
pub fn display_scoped_key(base_key: &str, display_id: &str) -> String {
    let trimmed = display_id.trim();
    if trimmed.is_empty() || trimmed == "primary" {
        base_key.to_owned()
    } else {
        format!("{base_key}_{trimmed}")
    }
}

/// Builds the full client storage key from namespace `prefix`, setting `key`, `display_id`, and
/// optional monitor dimensions `screen_dims`.
///
/// Applies `_<display_id>` only for keys in [`PER_DISPLAY_SETTINGS`] on non-primary displays, and
/// appends `@<long>x<short>` only for keys in [`PER_SCREEN_SETTINGS`] when non-zero dimensions are
/// provided.
pub fn storage_key(
    prefix: &str,
    key: &str,
    display_id: &str,
    screen_dims: Option<(u32, u32)>,
) -> String {
    let storage_name = storage_key_for_server_key(key);
    let prefixed = if prefix.is_empty() {
        storage_name.to_owned()
    } else {
        format!("{prefix}_{storage_name}")
    };
    let with_display = if is_per_display_setting(key) || is_per_display_setting(storage_name) {
        display_scoped_key(&prefixed, display_id)
    } else {
        prefixed
    };
    if let Some((width, height)) = screen_dims
        && (is_per_screen_setting(key) || is_per_screen_setting(storage_name))
    {
        screen_scoped_key(&with_display, width, height)
    } else {
        with_display
    }
}

/// Snaps a target DPI value to the nearest stop in [`DPI_STOPS`] (`96..=288`).
pub fn snap_dpi(target: f64) -> u32 {
    if !target.is_finite() {
        return DPI_STOPS[0];
    }
    let mut best = DPI_STOPS[0];
    let mut best_dist = (f64::from(best) - target).abs();
    for &stop in &DPI_STOPS[1..] {
        let dist = (f64::from(stop) - target).abs();
        if dist < best_dist {
            best = stop;
            best_dist = dist;
        }
    }
    best
}

/// Derives default desktop DPI from a local display device pixel ratio:
/// `(dpr * 4.0).round() * 24.0`, snapped and clamped to `[96..=288]`.
pub fn auto_scaling_dpi(dpr: f64) -> u32 {
    let safe_dpr = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };
    snap_dpi((safe_dpr * 4.0).round() * 24.0)
}

/// Derives default desktop DPI for a manual resolution: `96 * min(width, height) / 1080`,
/// snapped and clamped to `[96..=288]`.
///
/// Falls back to [`auto_scaling_dpi`] when either dimension is zero.
pub fn resolution_scaling_dpi(width: u32, height: u32, fallback_dpr: f64) -> u32 {
    let rows = width.min(height);
    if rows == 0 {
        return auto_scaling_dpi(fallback_dpr);
    }
    snap_dpi(96.0 * f64::from(rows) / f64::from(DPI_UNITY_ROWS))
}

/// Server-published state and constraints for a single setting.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerSettingState {
    /// Current or default value reported by the server.
    pub value: Value,
    /// When `true`, the operator locked this setting and the client cannot change it.
    #[serde(default)]
    pub locked: bool,
    /// When `true`, the operator explicitly overrode the built-in server default.
    #[serde(default)]
    pub overridden: bool,
    /// Permitted enumerated values, when restricted by server policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<Value>>,
    /// Inclusive minimum numeric bound, when ranged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Inclusive maximum numeric bound, when ranged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

impl ServerSettingState {
    /// Returns `true` when the setting is unlocked and offers more than one selectable value.
    pub fn is_renderable(&self) -> bool {
        if self.locked {
            return false;
        }
        if let Some(allowed) = &self.allowed
            && allowed.len() <= 1
        {
            return false;
        }
        if let (Some(min), Some(max)) = (self.min, self.max)
            && min >= max
        {
            return false;
        }
        true
    }

    /// Returns `true` when `candidate` satisfies this setting's `allowed`, `min`, and `max` bounds.
    pub fn accepts(&self, candidate: &Value) -> bool {
        if candidate.is_null() {
            return false;
        }
        if let Some(allowed) = &self.allowed
            && !allowed.iter().any(|entry| entry == candidate)
        {
            return false;
        }
        if let Some(num) = candidate.as_f64() {
            if let Some(min) = self.min
                && num < min
            {
                return false;
            }
            if let Some(max) = self.max
                && num > max
            {
                return false;
            }
        }
        true
    }
}

/// Environment and session inputs consulted by conditional setting derivation rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConditionalContext {
    /// Whether a manual or preset resolution is active.
    pub manual_resolution: bool,
    /// Active or requested display width in pixels.
    pub width: u32,
    /// Active or requested display height in pixels.
    pub height: u32,
    /// Local display device pixel ratio.
    pub dpr: f64,
    /// Active encoder rate-control mode (for example `"cbr"` or `"vbr"`).
    pub rate_control: String,
    /// Whether the client is running on a macOS desktop.
    pub is_macos: bool,
    /// Active streaming transport protocol.
    pub transport: TransportKind,
}

impl Default for ConditionalContext {
    fn default() -> Self {
        Self {
            manual_resolution: false,
            width: 1920,
            height: 1080,
            dpr: 1.0,
            rate_control: "cbr".to_owned(),
            is_macos: false,
            transport: TransportKind::WebSockets,
        }
    }
}

/// Outcome of resolving one setting through Selkies' five-tier precedence ladder.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedSetting {
    /// Effective value in server domain terms.
    pub value: Value,
    /// Precedence tier that selected `value`.
    pub precedence: SettingPrecedence,
    /// Whether a UI control for this setting should be shown as interactive.
    pub renderable: bool,
}

/// Built-in fallback value used when neither server nor conditional rules supply one.
pub fn builtin_fallback(key: &str) -> Value {
    match key {
        "use_css_scaling"
        | "useCssScaling"
        | "use_browser_cursors"
        | "video_fullcolor"
        | "video_10bit"
        | "video_streaming_mode"
        | "video_lossless_still"
        | "use_cpu"
        | "force_aligned_resolution"
        | "mac_ctrl_click_as_right_click"
        | "keyboard_keys_only"
        | "mac_option_as_alt"
        | "media_keys" => Value::Bool(false),
        "use_paint_over_quality"
        | "cpu_encode_threading"
        | "raw_pointer_motion"
        | "mac_cmd_as_ctrl"
        | "media_artwork" => Value::Bool(true),
        "rate_control_mode" => json!("cbr"),
        "ime_preedit" => json!("remote"),
        "scaling_dpi" => json!(96),
        "grab_shortcut" => json!(crate::state::DEFAULT_GRAB_SHORTCUT),
        _ => Value::Null,
    }
}

fn conditional_default(key: &str, ctx: &ConditionalContext) -> Option<Value> {
    match key {
        "use_css_scaling" | "useCssScaling" => {
            if ctx.manual_resolution {
                Some(Value::Bool(true))
            } else {
                None
            }
        }
        "scaling_dpi" => {
            let dpi = if ctx.manual_resolution && ctx.width > 0 && ctx.height > 0 {
                resolution_scaling_dpi(ctx.width, ctx.height, ctx.dpr)
            } else {
                auto_scaling_dpi(ctx.dpr)
            };
            Some(json!(dpi))
        }
        "raw_pointer_motion" => {
            if ctx.is_macos {
                Some(Value::Bool(false))
            } else {
                None
            }
        }
        "use_paint_over_quality" => {
            if ctx.rate_control.is_empty() {
                None
            } else {
                Some(Value::Bool(!ctx.rate_control.eq_ignore_ascii_case("cbr")))
            }
        }
        _ => None,
    }
}

fn is_valid_candidate(key: &str, value: &Value, server: Option<&ServerSettingState>) -> bool {
    if value.is_null() {
        return false;
    }
    if key == "ime_preedit" && !matches!(value.as_str(), Some("remote" | "page")) {
        return false;
    }
    server.is_none_or(|state| state.accepts(value))
}

/// Resolves a single setting through Selkies' exact five-tier precedence ladder:
///
/// 1. [`SettingPrecedence::Locked`] when `server.locked` is `true` (`renderable` is always `false`).
/// 2. [`SettingPrecedence::ExplicitClient`] when `client_value` is valid (and, for derived settings
///    in [`EXPLICIT_MARKER_SETTINGS`], `client_explicit` is `true`).
/// 3. [`SettingPrecedence::ServerOverride`] when `server.overridden` is `true` and valid.
/// 4. [`SettingPrecedence::Conditional`] when a context-derived default applies and is valid.
/// 5. [`SettingPrecedence::ServerDefault`] falling back to `server.value` or [`builtin_fallback`].
pub fn resolve_setting(
    key: &str,
    server: Option<&ServerSettingState>,
    client_value: Option<&Value>,
    client_explicit: bool,
    ctx: &ConditionalContext,
) -> ResolvedSetting {
    let renderable = server.is_none_or(ServerSettingState::is_renderable);

    if let Some(state) = server
        && state.locked
    {
        return ResolvedSetting {
            value: state.value.clone(),
            precedence: SettingPrecedence::Locked,
            renderable: false,
        };
    }

    if let Some(stored) = client_value
        && (!requires_explicit_marker(key) || client_explicit)
        && is_valid_candidate(key, stored, server)
    {
        return ResolvedSetting {
            value: stored.clone(),
            precedence: SettingPrecedence::ExplicitClient,
            renderable,
        };
    }

    if let Some(state) = server
        && state.overridden
        && is_valid_candidate(key, &state.value, Some(state))
    {
        return ResolvedSetting {
            value: state.value.clone(),
            precedence: SettingPrecedence::ServerOverride,
            renderable,
        };
    }

    if let Some(derived) = conditional_default(key, ctx)
        && is_valid_candidate(key, &derived, server)
    {
        return ResolvedSetting {
            value: derived,
            precedence: SettingPrecedence::Conditional,
            renderable,
        };
    }

    let fallback = server
        .map(|state| state.value.clone())
        .unwrap_or_else(|| builtin_fallback(key));
    ResolvedSetting {
        value: fallback,
        precedence: SettingPrecedence::ServerDefault,
        renderable,
    }
}

/// Client-side store for server policy flags, client overrides, resolution, and debounced syncing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsStore {
    server: BTreeMap<String, ServerSettingState>,
    client: BTreeMap<String, Value>,
    explicit_markers: BTreeSet<String>,
    pending_dirty: BTreeMap<String, Value>,
    last_dirty_ms: Option<u64>,
    debounce_ms: u64,
}

impl Default for SettingsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsStore {
    /// Creates an empty store with the standard 500 ms trailing debounce interval.
    pub fn new() -> Self {
        Self {
            server: BTreeMap::new(),
            client: BTreeMap::new(),
            explicit_markers: BTreeSet::new(),
            pending_dirty: BTreeMap::new(),
            last_dirty_ms: None,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
        }
    }

    /// Inserts or replaces a single server setting or policy flag.
    pub fn set_server_setting(&mut self, key: impl Into<String>, state: ServerSettingState) {
        self.server.insert(key.into(), state);
    }

    /// Replaces the entire server settings table from a fresh `server_settings` payload.
    pub fn apply_server_settings(&mut self, settings: BTreeMap<String, ServerSettingState>) {
        self.server = settings;
    }

    /// Returns the server state for `key`, if advertised.
    pub fn server_setting(&self, key: &str) -> Option<&ServerSettingState> {
        self.server.get(key)
    }

    /// Reads a boolean policy flag (such as `ui_sidebar_show_video_settings`, `enable_resize`,
    /// `enable_collab`, `enable_clipboard`, `enable_audio`, `enable_mic`, `enable_webcam`,
    /// `enable_gamepad`, `enable_recording`, or `pelorus`), returning `default` when absent.
    pub fn policy_flag(&self, key: &str, default: bool) -> bool {
        self.server
            .get(key)
            .and_then(|state| state.value.as_bool())
            .unwrap_or(default)
    }

    /// Stores a client-side override for `key`, recording an explicit-choice marker when `explicit`
    /// is `true`.
    pub fn set_client_override(&mut self, key: impl Into<String>, value: Value, explicit: bool) {
        let key = key.into();
        if explicit {
            self.explicit_markers.insert(key.clone());
        } else {
            self.explicit_markers.remove(&key);
        }
        self.client.insert(key, value);
    }

    /// Removes any stored client override and explicit-choice marker for `key`.
    pub fn clear_client_override(&mut self, key: &str) {
        self.client.remove(key);
        self.explicit_markers.remove(key);
    }

    /// Resolves `key` through [`resolve_setting`] using this store's server and client state.
    pub fn resolve(&self, key: &str, ctx: &ConditionalContext) -> ResolvedSetting {
        let storage_key = storage_key_for_server_key(key);
        let server = self.server.get(key);
        let client_value = self
            .client
            .get(key)
            .or_else(|| self.client.get(storage_key));
        let explicit =
            self.explicit_markers.contains(key) || self.explicit_markers.contains(storage_key);
        resolve_setting(key, server, client_value, explicit, ctx)
    }

    /// Returns whether the control or section identified by `key` should be rendered as usable.
    ///
    /// Combines per-setting lock/range/allowed checks with Selkies' server policy flags
    /// (`ui_sidebar_show_*`, `enable_resize`, `enable_collab`, `enable_clipboard`,
    /// `clipboard_enabled`, `enable_audio`, `enable_mic`, `enable_webcam`, `enable_gamepad`,
    /// `enable_recording`, `pelorus`, and `vm_controls`).
    pub fn is_renderable(&self, key: &str) -> bool {
        let shown = |flag: &str| self.policy_flag(flag, true);
        let setting_ok = |setting_key: &str| {
            self.server
                .get(setting_key)
                .is_none_or(ServerSettingState::is_renderable)
        };

        match key {
            "ui_sidebar_show_video_settings"
            | "ui_sidebar_show_audio_settings"
            | "ui_sidebar_show_screen_settings"
            | "ui_sidebar_show_stats"
            | "ui_sidebar_show_files"
            | "ui_sidebar_show_apps"
            | "ui_sidebar_show_fullscreen"
            | "ui_sidebar_show_gaming_mode"
            | "ui_sidebar_show_trackpad"
            | "ui_sidebar_show_keyboard_button"
            | "ui_sidebar_show_soft_buttons"
            | "ui_show_core_buttons"
            | "ui_sidebar_show_shortcuts"
            | "ui_sidebar_show_gamepads"
            | "ui_show_sidebar"
            | "ui_show_connection_indicator"
            | "enable_resize"
            | "enable_collab"
            | "enable_clipboard"
            | "enable_audio"
            | "enable_mic"
            | "enable_webcam"
            | "enable_gamepad"
            | "enable_recording"
            | "enable_sharing" => shown(key),
            "pelorus" | "vm_controls" | "second_screen" | "enable_dual_mode" => {
                self.policy_flag(key, false)
            }
            "clipboard" => {
                shown("ui_sidebar_show_clipboard")
                    && shown("clipboard_enabled")
                    && shown("enable_clipboard")
            }
            "clipboard_send" => {
                shown("clipboard_enabled")
                    && shown("enable_clipboard")
                    && shown("clipboard_in_enabled")
                    && setting_ok("clipboard_send")
            }
            "clipboard_receive" => {
                shown("clipboard_enabled")
                    && shown("enable_clipboard")
                    && shown("clipboard_out_enabled")
                    && setting_ok("clipboard_receive")
            }
            "enable_binary_clipboard" | "clipboard_seamless" => {
                shown("clipboard_enabled") && shown("enable_clipboard") && setting_ok(key)
            }
            "audio_enabled" => shown("enable_audio") && setting_ok("audio_enabled"),
            "microphone_enabled" => shown("enable_mic") && setting_ok("microphone_enabled"),
            "webcam_enabled" => {
                shown("enable_webcam")
                    && shown("ui_sidebar_show_webcam")
                    && setting_ok("webcam_enabled")
            }
            "webcam_encoder" => {
                self.is_renderable("webcam_enabled") && setting_ok("webcam_encoder")
            }
            "gamepad_enabled" => shown("enable_gamepad") && setting_ok("gamepad_enabled"),
            "manual_resolution" | "manual_width" | "manual_height" => {
                shown("enable_resize") && setting_ok(key)
            }
            "useCssScaling" | "use_css_scaling" | "hidpi" => {
                shown("enable_resize") && setting_ok("use_css_scaling")
            }
            "sharing" => shown("ui_sidebar_show_sharing") && shown("enable_sharing"),
            "media_player" => shown("media_player"),
            "media_artwork" | "media_keys" => shown("media_player") && setting_ok(key),
            other => setting_ok(other),
        }
    }

    /// Queues a client setting update under the 500 ms trailing debounce window.
    ///
    /// Subsequent edits within the window overwrite the queued value for `key` and reset the
    /// trailing timer to `now_ms`.
    pub fn mark_dirty(&mut self, key: impl Into<String>, value: Value, now_ms: u64) {
        self.pending_dirty.insert(key.into(), value);
        self.last_dirty_ms = Some(now_ms);
    }

    /// Returns `true` when at least one dirty setting is waiting to flush.
    pub fn has_pending_dirty(&self) -> bool {
        !self.pending_dirty.is_empty()
    }

    /// Flushes all queued dirty settings once at least 500 ms have elapsed since the latest edit.
    pub fn flush_due(&mut self, now_ms: u64) -> Option<BTreeMap<String, Value>> {
        let last_ms = self.last_dirty_ms?;
        if self.pending_dirty.is_empty() || now_ms.saturating_sub(last_ms) < self.debounce_ms {
            return None;
        }
        self.last_dirty_ms = None;
        Some(std::mem::take(&mut self.pending_dirty))
    }

    /// Immediately drains all queued dirty settings regardless of the debounce timer.
    pub fn flush_now(&mut self) -> Option<BTreeMap<String, Value>> {
        if self.pending_dirty.is_empty() {
            return None;
        }
        self.last_dirty_ms = None;
        Some(std::mem::take(&mut self.pending_dirty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_display_settings_matches_exact_twenty_three_keys() {
        assert_eq!(PER_DISPLAY_SETTINGS.len(), 23);
        assert!(is_per_display_setting("framerate"));
        assert!(is_per_display_setting("scaling_dpi"));
        assert!(is_per_display_setting("jpeg_quality"));
        assert!(!is_per_display_setting("audio_bitrate"));
    }

    #[test]
    fn storage_key_scoping_handles_display_and_screen_dimensions() {
        assert_eq!(
            screen_scoped_key("app_scaling_dpi", 1080, 1920),
            "app_scaling_dpi@1920x1080"
        );
        assert_eq!(
            screen_scoped_key("app_scaling_dpi", 1920, 1080),
            "app_scaling_dpi@1920x1080"
        );
        assert_eq!(
            screen_scoped_key("app_scaling_dpi", 0, 1080),
            "app_scaling_dpi"
        );

        assert_eq!(
            display_scoped_key("app_framerate", "primary"),
            "app_framerate"
        );
        assert_eq!(display_scoped_key("app_framerate", ""), "app_framerate");
        assert_eq!(
            display_scoped_key("app_framerate", "display2"),
            "app_framerate_display2"
        );

        assert_eq!(
            storage_key("selkies", "scaling_dpi", "display2", Some((1440, 2560))),
            "selkies_scaling_dpi_display2@2560x1440"
        );
        assert_eq!(
            storage_key("selkies", "use_css_scaling", "primary", Some((3840, 2160))),
            "selkies_useCssScaling@3840x2160"
        );
        assert_eq!(
            storage_key("selkies", "audio_bitrate", "display2", Some((1920, 1080))),
            "selkies_audio_bitrate"
        );
    }

    #[test]
    fn five_tier_precedence_resolves_in_exact_order() {
        let ctx = ConditionalContext {
            manual_resolution: true,
            width: 3840,
            height: 2160,
            dpr: 1.5,
            rate_control: "cbr".to_owned(),
            is_macos: true,
            transport: TransportKind::WebSockets,
        };

        // Tier 1: Locked beats everything and sets renderable = false.
        let locked_server = ServerSettingState {
            value: json!(false),
            locked: true,
            overridden: true,
            ..Default::default()
        };
        let r1 = resolve_setting(
            "use_css_scaling",
            Some(&locked_server),
            Some(&json!(true)),
            true,
            &ctx,
        );
        assert_eq!(r1.precedence, SettingPrecedence::Locked);
        assert_eq!(r1.value, json!(false));
        assert!(!r1.renderable);

        // Tier 2: ExplicitClient requires explicit marker for derived keys.
        let overridden_server = ServerSettingState {
            value: json!(false),
            locked: false,
            overridden: true,
            ..Default::default()
        };
        let without_marker = resolve_setting(
            "use_css_scaling",
            Some(&overridden_server),
            Some(&json!(true)),
            false,
            &ctx,
        );
        assert_eq!(without_marker.precedence, SettingPrecedence::ServerOverride);
        assert_eq!(without_marker.value, json!(false));

        let with_marker = resolve_setting(
            "use_css_scaling",
            Some(&overridden_server),
            Some(&json!(true)),
            true,
            &ctx,
        );
        assert_eq!(with_marker.precedence, SettingPrecedence::ExplicitClient);
        assert_eq!(with_marker.value, json!(true));
        assert!(with_marker.renderable);

        // Tier 3: ServerOverride beats Conditional.
        let r3 = resolve_setting("scaling_dpi", Some(&overridden_server), None, false, &ctx);
        assert_eq!(r3.precedence, SettingPrecedence::ServerOverride);

        // Tier 4: Conditional beats ServerDefault (exact DPI formulas).
        let default_dpi_server = ServerSettingState {
            value: json!(96),
            ..Default::default()
        };
        let r4_manual =
            resolve_setting("scaling_dpi", Some(&default_dpi_server), None, false, &ctx);
        assert_eq!(r4_manual.precedence, SettingPrecedence::Conditional);
        assert_eq!(r4_manual.value, json!(192));

        let auto_ctx = ConditionalContext {
            manual_resolution: false,
            dpr: 1.5,
            ..ctx.clone()
        };
        let r4_auto = resolve_setting(
            "scaling_dpi",
            Some(&default_dpi_server),
            None,
            false,
            &auto_ctx,
        );
        assert_eq!(r4_auto.precedence, SettingPrecedence::Conditional);
        assert_eq!(r4_auto.value, json!(144));

        // Tier 5: ServerDefault when no conditional applies.
        let default_bitrate = ServerSettingState {
            value: json!(8000),
            min: Some(500.0),
            max: Some(50000.0),
            ..Default::default()
        };
        let r5 = resolve_setting("video_bitrate", Some(&default_bitrate), None, false, &ctx);
        assert_eq!(r5.precedence, SettingPrecedence::ServerDefault);
        assert_eq!(r5.value, json!(8000));
        assert!(r5.renderable);

        // Invalid client value falls through to ServerDefault.
        let invalid = resolve_setting(
            "video_bitrate",
            Some(&default_bitrate),
            Some(&json!(999999)),
            true,
            &ctx,
        );
        assert_eq!(invalid.precedence, SettingPrecedence::ServerDefault);
        assert_eq!(invalid.value, json!(8000));
    }

    #[test]
    fn dpi_formulas_clamp_and_snap_to_stops() {
        assert_eq!(auto_scaling_dpi(0.5), 96);
        assert_eq!(auto_scaling_dpi(1.0), 96);
        assert_eq!(auto_scaling_dpi(1.25), 120);
        assert_eq!(auto_scaling_dpi(1.5), 144);
        assert_eq!(auto_scaling_dpi(2.0), 192);
        assert_eq!(auto_scaling_dpi(4.0), 288);

        assert_eq!(resolution_scaling_dpi(1920, 1080, 2.0), 96);
        assert_eq!(resolution_scaling_dpi(1080, 1920, 2.0), 96);
        assert_eq!(resolution_scaling_dpi(2560, 1440, 1.0), 120);
        assert_eq!(resolution_scaling_dpi(3840, 2160, 1.0), 192);
        assert_eq!(resolution_scaling_dpi(7680, 4320, 1.0), 288);
    }

    #[test]
    fn settings_store_policy_flags_and_trailing_debounce() {
        let mut store = SettingsStore::new();
        store.set_server_setting(
            "enable_recording",
            ServerSettingState {
                value: json!(false),
                ..Default::default()
            },
        );
        store.set_server_setting(
            "encoder",
            ServerSettingState {
                value: json!("h264enc"),
                allowed: Some(vec![json!("h264enc")]),
                ..Default::default()
            },
        );
        assert!(!store.is_renderable("enable_recording"));
        assert!(!store.is_renderable("encoder"));
        assert!(store.is_renderable("framerate"));

        store.mark_dirty("video_bitrate", json!(6000), 1000);
        assert!(store.flush_due(1499).is_none());
        store.mark_dirty("video_bitrate", json!(8000), 1300);
        assert!(store.flush_due(1799).is_none());
        let flushed = store
            .flush_due(1800)
            .expect("500 ms trailing window elapsed");
        assert_eq!(flushed.get("video_bitrate"), Some(&json!(8000)));
        assert!(!store.has_pending_dirty());
    }
}
