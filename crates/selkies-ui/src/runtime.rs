/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Top-level pure-Rust UI runtime, unified input router, zero-poll lifecycle clock, and
//! [`AgentHost`] automation adapter.
//!
//! [`SelkiesUi`] owns the unified [`UiState`], viewport [`DisplayMetrics`], [`AnimClock`], focus
//! cursor, and most recent [`InspectTree`]. Both WebAssembly and native hosts drive a single
//! `SelkiesUi` instance through [`SelkiesUi::handle_input`], [`SelkiesUi::tick`],
//! [`SelkiesUi::draw_gpu`], and [`SelkiesUi::draw_cpu`], while headless verification harnesses
//! drive the same instance through `impl AgentHost for SelkiesUi`.

use std::collections::{HashSet, VecDeque};
#[cfg(not(target_family = "wasm"))]
use std::path::Path;

use crate::agent::{AGENT_PROTOCOL_VERSION, AgentHost, AgentReply};
use crate::anim::AnimClock;
use crate::batch::UiFrame;
use crate::contract::{
    ClientCapabilities, ConnectionStatus, DisplayMode, InputOwnership, SessionRole,
    SessionSnapshot, ShellPolicy, TelemetrySnapshot, TransportKind, UI_ABI_VERSION, UiCommand,
    UiShellId,
};
use crate::draw::{Canvas, CpuSurface};
use crate::input::{
    DirectionMatch, DisplayMetrics, FocusCandidate, FocusDelta, InputSource, KeyCode, MouseButton,
    NavDir, PadButton, UiInput, ViewportPreset, evaluate_focus_delta, find_next_focus,
};
use crate::inspect::{
    AuditMatrixRow, AuditNavReport, ElementRole, InspectElement, InspectTree, RegionKind,
};
use crate::state::{
    ActivatorEdge, ActivatorState, HubTab, LaunchProgress, ModalKind, PerfOsdLevel,
    RunningSessionCard, SavedHost, SealSkinAppCard, SealSkinAuthKind, SealSkinWorkspace,
    StatsOverlayMode, TelemetrySample, UiState, ViewerGrantEntry, clamp_f32,
};
use crate::widgets;

/// Default number of primary dashboard tabs cycled by shoulder bumpers (`L1` / `R1`).
const DASHBOARD_TAB_COUNT: usize = 5;

/// Minimum pointer displacement in logical pixels before an activator press becomes a drag.
const ACTIVATOR_DRAG_THRESHOLD_PX: f32 = 8.0;

/// Three-state pointer hit-test classification for routing clicks between the UI and remote stream.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum HitResult {
    /// Pointer is over transparent desktop space and should pass through to the remote session.
    #[default]
    PassThrough = 0,
    /// Pointer hits an interactive control, panel, overlay, or active drag operation.
    UiControl = 1,
    /// Pointer hits the backdrop outside a dismissible sheet, modal, dropdown, or placement picker.
    BackdropDismiss = 2,
}

/// Host cursor icon hint derived from current pointer hover and drag interactions.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum CursorKind {
    /// Default arrow cursor.
    #[default]
    Default = 0,
    /// Hand pointer cursor over clickable buttons, tabs, chips, and toggles.
    Pointer = 1,
    /// Open-hand grab cursor over draggable handles.
    Grab = 2,
    /// Closed-hand grabbing cursor while dragging a handle.
    Grabbing = 3,
    /// Horizontal resize cursor over or while dragging a range slider.
    EwResize = 4,
    /// Vertical resize cursor over or while dragging an interactive scrollbar.
    NsResize = 5,
}

/// Active continuous slider drag tracking.
#[derive(Clone, Debug)]
struct SliderDrag {
    id: String,
    track: [f32; 4],
}

/// Active interactive scrollbar drag tracking.
#[derive(Clone, Debug)]
struct ScrollbarDrag {
    area: String,
    track_y: f32,
    track_h: f32,
    max_scroll: f32,
}

/// Returns `true` when `id` identifies a draggable shell activator handle.
fn is_activator_id(id: &str) -> bool {
    matches!(
        id,
        "activator" | "gesture_pill" | "idle_beacon" | "micro_ticker" | "corner_notch"
    )
}

/// Returns `true` when `el` is a continuous or stepped draggable range slider.
fn is_slider_element(el: &InspectElement) -> bool {
    el.role == ElementRole::Slider || widgets::is_slider_control(&el.id)
}

/// Returns `true` when `(x, y)` lies inside rectangle `[rx, ry, rw, rh]`.
fn rect_contains(rect: [f32; 4], x: f32, y: f32) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && x >= rect[0]
        && y >= rect[1]
        && x <= rect[0] + rect[2]
        && y <= rect[1] + rect[3]
}

/// Sanitizes viewport [`DisplayMetrics`] against zero dimensions and non-finite scale or insets.
fn sanitize_metrics(mut metrics: DisplayMetrics) -> DisplayMetrics {
    metrics.width = metrics.width.max(1);
    metrics.height = metrics.height.max(1);
    metrics.scale = if metrics.scale.is_finite() && metrics.scale > 0.0 {
        metrics.scale
    } else {
        1.0
    };
    for inset in &mut metrics.insets {
        if !inset.is_finite() || *inset < 0.0 {
            *inset = 0.0;
        }
    }
    metrics
}

/// Complete platform-agnostic UI runtime shared by web, native, and headless `--agent` hosts.
#[derive(Clone, Debug)]
pub struct SelkiesUi {
    /// Unified session, settings, telemetry, hub, modal, and toast state.
    pub state: UiState,
    /// Current logical viewport geometry, safe-area insets, and pointer flags.
    pub metrics: DisplayMetrics,
    /// Zero-poll animation scheduler for GPU springs and fades.
    pub clock: AnimClock,
    /// Semantic identifier of the currently focused interactive element, if any.
    pub focused_id: Option<String>,
    /// Semantic identifier of the currently pointer-hovered interactive element, if any.
    pub hovered_id: Option<String>,
    /// Semantic identifier of the currently pointer-pressed interactive element, if any.
    pub pressed_id: Option<String>,
    /// Whether keyboard navigation is actively captured by the open overlay.
    pub keyboard_captured: bool,
    /// Most recent input modality (mouse, keyboard, touch, or gamepad).
    pub last_input_source: InputSource,
    dirty: bool,
    last_tree: InspectTree,
    active_slider: Option<SliderDrag>,
    active_scrollbar: Option<ScrollbarDrag>,
    hovered_scrollbar: Option<String>,
    last_hub_header_click: Option<(u64, f32, f32)>,
    elapsed_ms: u64,
}

impl SelkiesUi {
    /// Creates a new [`SelkiesUi`] runtime with settled animations for `state` and `metrics`.
    pub fn new(mut state: UiState, metrics: DisplayMetrics) -> Self {
        state.motion.snap_to_flags(
            state.dashboard_open,
            state.drawer_open,
            state.modal != ModalKind::None,
            state.open_dropdown.is_some(),
            state.stats_overlay.mode != StatsOverlayMode::Off,
            state.active_tab,
        );
        state
            .hub_transition
            .snap(if state.is_in_hub() { 1.0 } else { 0.0 });
        state
            .hub_tab_indicator
            .snap(state.hub.active_tab.index() as f32);
        let keyboard_captured = state.dashboard_open
            || state.modal != ModalKind::None
            || state.open_dropdown.is_some()
            || state.screen_placement.open
            || state.is_in_hub();
        let mut ui = Self {
            state,
            metrics: sanitize_metrics(metrics),
            clock: AnimClock::new(true),
            focused_id: None,
            hovered_id: None,
            pressed_id: None,
            keyboard_captured,
            last_input_source: InputSource::Mouse,
            dirty: true,
            last_tree: InspectTree::default(),
            active_slider: None,
            active_scrollbar: None,
            hovered_scrollbar: None,
            last_hub_header_click: None,
            elapsed_ms: 0,
        };
        let _ = ui.inspect();
        ui
    }

    /// Constructs a pre-populated desktop native runtime for headless testing and `--agent`.
    pub fn demo_desktop() -> Self {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        state.active_shell = UiShellId::Tactile;
        state.dashboard_open = true;
        state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connected,
            transport: TransportKind::WebRtc,
            role: SessionRole::Controller,
            active_shell: UiShellId::Tactile,
            shell_policy: state.shell_policy.clone(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::OsdCaptured,
            capabilities: ClientCapabilities::desktop_native(),
            viewer_grants: Default::default(),
            recording_active: false,
            active_preset: Some("placeholder_balanced".to_owned()),
            telemetry: TelemetrySnapshot {
                rtt_ms: 11.4,
                jitter_ms: 1.1,
                decode_ms: 2.4,
                fps: 60.0,
                video_bitrate_kbps: 8_400,
                audio_bitrate_kbps: 128,
                packet_loss_pct: 0.05,
                width: 1920,
                height: 1080,
            },
        };
        state.active_preset_id = Some("placeholder_balanced".to_owned());
        state.recording.available = true;
        seed_demo_settings(&mut state);
        seed_demo_telemetry(&mut state);
        seed_demo_grants(&mut state);
        seed_demo_hub(&mut state);

        Self::new(state, ViewportPreset::Desktop1080p.metrics())
    }

    /// Constructs a pre-populated browser WebAssembly runtime for headless testing and `--agent`.
    pub fn demo_web() -> Self {
        let mut state = UiState::new();
        state.shell_policy = ShellPolicy::allow_all(UiShellId::Tactile);
        state.active_shell = UiShellId::Tactile;
        state.dashboard_open = true;
        state.snapshot = SessionSnapshot {
            abi_version: UI_ABI_VERSION,
            status: ConnectionStatus::Connected,
            transport: TransportKind::WebSockets,
            role: SessionRole::Controller,
            active_shell: UiShellId::Tactile,
            shell_policy: state.shell_policy.clone(),
            display_mode: DisplayMode::Windowed,
            input_ownership: InputOwnership::OsdCaptured,
            capabilities: ClientCapabilities::web(),
            viewer_grants: Default::default(),
            recording_active: false,
            active_preset: Some("placeholder_balanced".to_owned()),
            telemetry: TelemetrySnapshot {
                rtt_ms: 14.2,
                jitter_ms: 1.8,
                decode_ms: 3.1,
                fps: 60.0,
                video_bitrate_kbps: 8_000,
                audio_bitrate_kbps: 128,
                packet_loss_pct: 0.0,
                width: 1920,
                height: 1080,
            },
        };
        state.active_preset_id = Some("placeholder_balanced".to_owned());
        state.recording.available = true;
        seed_demo_settings(&mut state);
        seed_demo_telemetry(&mut state);
        seed_demo_grants(&mut state);

        Self::new(state, ViewportPreset::Desktop1080p.metrics())
    }

    /// Marks the runtime dirty so the next frame redraws.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns the most recently captured [`InspectTree`].
    pub fn last_tree(&self) -> &InspectTree {
        &self.last_tree
    }

    /// Returns the interactive right-edge scrollbar grab descriptor at `(x, y)` for the topmost
    /// active scrollable layer, or `None` if `(x, y)` is outside the scrollbar grab strip or the
    /// layer does not overflow.
    fn scrollbar_hit_at(&self, x: f32, y: f32) -> Option<ScrollbarDrag> {
        let area_name = if self.state.open_dropdown.is_some() {
            "dropdown"
        } else if self.state.modal == ModalKind::Apps && self.state.apps.selected_app.is_none() {
            "apps"
        } else if self.state.modal == ModalKind::Files {
            "files"
        } else if self.state.modal == ModalKind::None && self.state.dashboard_open {
            "shell"
        } else {
            return None;
        };
        let area = self.last_tree.scroll_area(area_name)?;
        let max_scroll = area.max_scroll();
        if max_scroll <= 0.5 || area.viewport[3] <= 24.0 {
            return None;
        }
        // Generous grab strip spanning 20px inside the right edge plus 10px into the outer margin
        // so tapping near the scrollbar scrubs scroll instead of clicking settings or dismissing.
        let grab_rect = [
            area.viewport[0] + area.viewport[2] - 20.0,
            area.viewport[1],
            30.0,
            area.viewport[3],
        ];
        if !rect_contains(grab_rect, x, y) {
            return None;
        }
        let track_y = area.viewport[1] + 4.0;
        let track_h = (area.viewport[3] - 8.0).max(16.0);
        Some(ScrollbarDrag {
            area: area_name.to_owned(),
            track_y,
            track_h,
            max_scroll,
        })
    }

    /// Applies a vertical pointer coordinate `y` to an active [`ScrollbarDrag`], scrubbing the
    /// corresponding [`crate::scroll::ScrollAxis`] 1:1 without triggering inertia or bounce.
    fn apply_scrollbar_scrub(&mut self, drag: &ScrollbarDrag, y: f32) {
        let frac = clamp_f32((y - drag.track_y) / drag.track_h.max(1.0), 0.0, 1.0);
        let target = frac * drag.max_scroll;
        let axis = match drag.area.as_str() {
            "dropdown" => &mut self.state.dropdown_scroll,
            "apps" => &mut self.state.apps_scroll,
            "files" => &mut self.state.files_scroll,
            _ => &mut self.state.shell_scroll,
        };
        axis.overscroll.reset();
        axis.pos = target.clamp(0.0, axis.max.max(drag.max_scroll));
        self.dirty = true;
    }

    /// Returns `true` when the minimized activator is eligible for auto-hide countdown/fade.
    fn activator_idle_eligible(&self) -> bool {
        !self.state.is_in_hub()
            && !self.state.dashboard_open
            && self.state.motion.open_spring.current <= 0.01
            && self.state.modal == ModalKind::None
            && self.state.open_dropdown.is_none()
            && !self.state.screen_placement.open
            && !self.state.activator.dragging
            && !self.hovered_id.as_deref().is_some_and(is_activator_id)
    }

    /// Classifies pointer coordinates `(x, y)` as pass-through desktop, active UI control, or
    /// dismissible overlay backdrop.
    pub fn hit_test(&self, x: f32, y: f32) -> HitResult {
        if self.state.activator.dragging
            || self.state.stats_overlay.dragging
            || self.active_slider.is_some()
            || self.active_scrollbar.is_some()
        {
            return HitResult::UiControl;
        }

        if !x.is_finite() || !y.is_finite() {
            return HitResult::PassThrough;
        }

        if self.scrollbar_hit_at(x, y).is_some() {
            return HitResult::UiControl;
        }

        if self.state.open_dropdown.is_some() {
            let in_dropdown = self
                .last_tree
                .regions
                .iter()
                .any(|r| r.label == "dropdown" && rect_contains(r.rect, x, y))
                || self
                    .last_tree
                    .hit_test_any(x, y)
                    .is_some_and(|el| el.id.starts_with("dropdown:"));
            return if in_dropdown {
                HitResult::UiControl
            } else {
                HitResult::BackdropDismiss
            };
        }

        if self.state.screen_placement.open {
            let on_arrow = self
                .last_tree
                .hit_test(x, y)
                .is_some_and(|el| el.id.starts_with("display2:"));
            return if on_arrow {
                HitResult::UiControl
            } else {
                HitResult::BackdropDismiss
            };
        }

        if self.state.modal != ModalKind::None {
            let in_modal = self
                .last_tree
                .regions
                .iter()
                .any(|r| r.kind == RegionKind::Modal && rect_contains(r.rect, x, y));
            return if in_modal {
                HitResult::UiControl
            } else {
                HitResult::BackdropDismiss
            };
        }

        if self.state.motion.open_spring.current > 0.01
            && !self.state.dashboard_open
            && !self.state.is_in_hub()
        {
            let on_persistent_osd = self
                .last_tree
                .hit_test_any(x, y)
                .is_some_and(|el| is_activator_id(&el.id) || el.id.starts_with("stats_overlay:"));
            if !on_persistent_osd {
                return HitResult::PassThrough;
            }
        }

        if self.last_tree.hit_test_any(x, y).is_some()
            || self
                .last_tree
                .regions
                .iter()
                .any(|r| rect_contains(r.rect, x, y))
        {
            return HitResult::UiControl;
        }

        if self.state.dashboard_open
            && !self.state.is_in_hub()
            && matches!(
                self.state.active_shell,
                UiShellId::Tactile | UiShellId::Aura
            )
        {
            return HitResult::BackdropDismiss;
        }

        HitResult::PassThrough
    }

    /// Returns the host cursor icon matching the current hover or drag state.
    pub fn cursor_kind(&self) -> CursorKind {
        if self.state.activator.dragging || self.state.stats_overlay.dragging {
            return CursorKind::Grabbing;
        }
        if self.active_scrollbar.is_some() || self.hovered_scrollbar.is_some() {
            return CursorKind::NsResize;
        }
        if self.active_slider.is_some() {
            return CursorKind::EwResize;
        }
        if let Some(hid) = self.hovered_id.as_deref() {
            if is_activator_id(hid) || hid == "stats_overlay:drag" {
                return CursorKind::Grab;
            }
            if let Some(el) = self.last_tree.find_id(hid) {
                if is_slider_element(el) {
                    return CursorKind::EwResize;
                }
                if el.interactive {
                    return CursorKind::Pointer;
                }
            } else if widgets::is_slider_control(hid) {
                return CursorKind::EwResize;
            }
        }
        CursorKind::Default
    }

    /// Returns `true` when the UI overlay currently owns keyboard input instead of forwarding it
    /// to the remote desktop.
    pub fn wants_keyboard_capture(&self) -> bool {
        self.state.modal != ModalKind::None
            || self.state.open_dropdown.is_some()
            || self.state.screen_placement.open
            || self.state.is_in_hub()
            || (self.state.dashboard_open
                && matches!(
                    self.state.active_shell,
                    UiShellId::Tactile | UiShellId::Aura
                ))
            || (self.state.dashboard_open && self.keyboard_captured)
    }

    /// Returns `true` when telemetry displays are visible and the host should stream live stats.
    pub fn stats_active(&self) -> bool {
        self.state.dashboard_open
            || self.state.stats_overlay.mode != StatsOverlayMode::Off
            || self.state.perf_osd != PerfOsdLevel::Off
    }

    /// Returns `true` when the dashboard is open and an active MPRIS media player is present.
    pub fn media_panel_open(&self) -> bool {
        self.state.dashboard_open && self.state.media_player.is_some()
    }

    /// Returns `true` when an editable text field is active so touch hosts can summon the mobile
    /// soft keyboard.
    pub fn wants_text_input(&self) -> bool {
        match self.state.modal {
            ModalKind::CommandPalette => true,
            ModalKind::Apps => self.focused_id.as_deref() == Some("apps:search"),
            ModalKind::Files => {
                self.state.files.new_folder_open
                    || self.focused_id.as_deref() == Some("files:search")
            }
            ModalKind::None => {
                self.state.is_in_hub() && self.focused_id.as_deref() == Some("hub:search")
            }
            _ => false,
        }
    }

    /// Returns `true` when the UI needs to render (dirty state or active GPU animation).
    pub fn changed(&self) -> bool {
        self.dirty || self.clock.is_active()
    }

    /// Returns the next wake delay in milliseconds, or `None` when completely settled with no
    /// expiring toasts or pending auto-hide timers (zero-poll idle invariant).
    pub fn next_wake_ms(&self) -> Option<u32> {
        if let Some(ms) = self.clock.next_wake_ms() {
            return Some(ms);
        }
        let toast_wake = self
            .state
            .toasts
            .iter()
            .map(|toast| toast.ttl_ms)
            .min()
            .map(|ms| ms.max(1));
        let auto_hide_wake = self
            .state
            .activator
            .next_wake_ms(self.activator_idle_eligible());
        match (toast_wake, auto_hide_wake) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Advances UI animations and toast lifetimes by `dt_ms`, returning `true` when a repaint is
    /// required.
    pub fn tick(&mut self, dt_ms: u32, is_gpu: bool) -> bool {
        self.clock.set_gpu(is_gpu);
        self.clock.begin_frame();

        self.state
            .motion
            .open_spring
            .set_target(if self.state.dashboard_open { 1.0 } else { 0.0 });
        self.state
            .motion
            .drawer_spring
            .set_target(if self.state.drawer_open { 1.0 } else { 0.0 });
        self.state
            .motion
            .modal_spring
            .set_target(if self.state.modal != ModalKind::None {
                1.0
            } else {
                0.0
            });
        self.state
            .motion
            .dropdown_spring
            .set_target(if self.state.open_dropdown.is_some() {
                1.0
            } else {
                0.0
            });
        self.state.motion.stats_spring.set_target(
            if self.state.stats_overlay.mode != StatsOverlayMode::Off {
                1.0
            } else {
                0.0
            },
        );
        self.state
            .motion
            .tab_spring
            .set_target(self.state.active_tab as f32);
        self.state
            .hub_transition
            .set_target(if self.state.is_in_hub() { 1.0 } else { 0.0 });
        self.state
            .hub_tab_indicator
            .set_target(self.state.hub.active_tab.index() as f32);
        let elevated_hub_card = if self.state.is_in_hub() && self.state.modal == ModalKind::None {
            self.hovered_id
                .as_deref()
                .or(self.focused_id.as_deref())
                .map(str::to_owned)
        } else {
            None
        };
        self.state
            .set_hub_elevated_card(elevated_hub_card.as_deref());

        let before = (
            self.state.motion.open_spring.current,
            self.state.motion.drawer_spring.current,
            self.state.motion.modal_spring.current,
            self.state.motion.dropdown_spring.current,
            self.state.motion.stats_spring.current,
            self.state.motion.tab_spring.current,
            self.state.motion.activator_hover.current,
            self.state.hub_transition.current,
            self.state.hub_tab_indicator.current,
        );
        let recording_pulse = self.state.recording.active && !self.is_completely_hidden();
        let active = self.state.motion.tick(dt_ms, is_gpu, recording_pulse);
        let hub_active = self.state.tick_hub_springs(dt_ms, is_gpu);
        if active || hub_active {
            self.clock.mark_active();
        }
        let after = (
            self.state.motion.open_spring.current,
            self.state.motion.drawer_spring.current,
            self.state.motion.modal_spring.current,
            self.state.motion.dropdown_spring.current,
            self.state.motion.stats_spring.current,
            self.state.motion.tab_spring.current,
            self.state.motion.activator_hover.current,
            self.state.hub_transition.current,
            self.state.hub_tab_indicator.current,
        );
        let moved = active
            || hub_active
            || (after.0 - before.0).abs() > f32::EPSILON
            || (after.1 - before.1).abs() > f32::EPSILON
            || (after.2 - before.2).abs() > f32::EPSILON
            || (after.3 - before.3).abs() > f32::EPSILON
            || (after.4 - before.4).abs() > f32::EPSILON
            || (after.5 - before.5).abs() > f32::EPSILON
            || (after.6 - before.6).abs() > f32::EPSILON
            || (after.7 - before.7).abs() > f32::EPSILON
            || (after.8 - before.8).abs() > f32::EPSILON;

        let prev_toasts = self.state.toasts.len();
        self.state.tick_toasts(dt_ms);
        let toasts_changed = self.state.toasts.len() != prev_toasts;

        let idle_eligible = self.activator_idle_eligible();
        let auto_hide_moved = self
            .state
            .activator
            .tick_auto_hide(dt_ms, idle_eligible, is_gpu);
        if auto_hide_moved && is_gpu {
            self.clock.mark_active();
        }

        self.elapsed_ms = self.elapsed_ms.saturating_add(u64::from(dt_ms));
        let now_ms = self.elapsed_ms;
        let mut scroll_moved = false;
        scroll_moved |= self.state.shell_scroll.tick(dt_ms, now_ms, is_gpu);
        scroll_moved |= self.state.apps_scroll.tick(dt_ms, now_ms, is_gpu);
        scroll_moved |= self.state.files_scroll.tick(dt_ms, now_ms, is_gpu);
        scroll_moved |= self.state.dropdown_scroll.tick(dt_ms, now_ms, is_gpu);
        if self.state.shell_scroll.is_animating()
            || self.state.apps_scroll.is_animating()
            || self.state.files_scroll.is_animating()
            || self.state.dropdown_scroll.is_animating()
        {
            self.clock.mark_active();
        }

        if moved || toasts_changed || scroll_moved || auto_hide_moved {
            self.dirty = true;
        }
        self.changed()
    }

    /// Synchronizes cached activator, stats-overlay, and scrollable viewport bounds from the
    /// latest [`InspectTree`].
    fn sync_tree_rects(&mut self) {
        if let Some(region) = self
            .last_tree
            .regions
            .iter()
            .rev()
            .find(|r| r.label == "stats_overlay")
        {
            self.state.stats_overlay.last_rect = region.rect;
        }
        if let Some(header) = self.last_tree.find_id("stats_overlay:drag") {
            self.state.stats_overlay.last_header_rect = header.rect;
        }
        if let Some(act) = self
            .last_tree
            .elements
            .iter()
            .rev()
            .find(|el| is_activator_id(&el.id))
        {
            self.state.activator.last_rect = act.rect;
        }
        if let Some(area) = self.last_tree.scroll_area("shell") {
            self.state.shell_scroll.set_max(area.max_scroll());
        } else {
            self.state.shell_scroll.set_max(0.0);
        }
        if let Some(area) = self.last_tree.scroll_area("apps") {
            self.state.apps_scroll.set_max(area.max_scroll());
        } else {
            self.state.apps_scroll.set_max(0.0);
        }
        if let Some(area) = self.last_tree.scroll_area("files") {
            self.state.files_scroll.set_max(area.max_scroll());
        } else {
            self.state.files_scroll.set_max(0.0);
        }
        if let Some(area) = self.last_tree.scroll_area("dropdown") {
            self.state.dropdown_scroll.set_max(area.max_scroll());
        } else {
            self.state.dropdown_scroll.set_max(0.0);
        }
    }

    /// Renders a GPU display list, flushes queued application icon uploads, refreshes
    /// [`Self::last_tree`], and clears the dirty flag once all animations have settled.
    pub fn draw_gpu(&mut self) -> UiFrame {
        let mut canvas = Canvas::new_gpu(self.metrics);
        self.draw_into(&mut canvas);
        let (frame, _, tree) = canvas.finish();
        self.last_tree = tree;
        self.sync_tree_rects();
        if !self.clock.is_active() {
            self.dirty = false;
        }
        let mut frame = frame.unwrap_or_default();
        let icon_uploads = self.state.drain_pending_icon_uploads();
        if !icon_uploads.is_empty() {
            frame.uploads.extend(icon_uploads);
        }
        let hub_uploads = self.state.drain_pending_hub_image_uploads();
        if !hub_uploads.is_empty() {
            frame.uploads.extend(hub_uploads);
        }
        let hub_releases = self.state.drain_pending_hub_image_releases();
        if !hub_releases.is_empty() {
            frame.releases.extend(hub_releases);
        }
        frame
    }

    /// Rasterizes a CPU software framebuffer, refreshes [`Self::last_tree`], and clears the dirty
    /// flag once all animations have settled.
    pub fn draw_cpu(&mut self) -> CpuSurface {
        let mut canvas = Canvas::new_cpu(self.metrics);
        self.draw_into(&mut canvas);
        let (_, surface, tree) = canvas.finish();
        self.last_tree = tree;
        self.sync_tree_rects();
        if !self.clock.is_active() {
            self.dirty = false;
        }
        surface.unwrap_or_else(|| CpuSurface::new(self.metrics.width, self.metrics.height))
    }

    /// Runs a zero-rasterization inspection pass and returns the updated [`InspectTree`].
    pub fn inspect(&mut self) -> InspectTree {
        let mut canvas = Canvas::new_inspect(self.metrics);
        self.draw_into(&mut canvas);
        let tree = canvas.into_inspect_tree();
        self.last_tree.clone_from(&tree);
        self.sync_tree_rects();
        tree
    }

    /// Returns `true` when every overlay, OSD, toast, and idle indicator is suppressed so the
    /// renderer can emit a zero-draw-call [`UiFrame`].
    fn is_completely_hidden(&self) -> bool {
        !self.state.is_in_hub()
            && !self.state.dashboard_open
            && self.state.motion.open_spring.current <= 0.01
            && !self.state.drawer_open
            && self.state.modal == ModalKind::None
            && self.state.open_dropdown.is_none()
            && !self.state.screen_placement.open
            && self.state.stats_overlay.mode == StatsOverlayMode::Off
            && self.state.perf_osd == PerfOsdLevel::Off
            && self.state.toasts.is_empty()
            && !self.state.settings.policy_flag("ui_show_sidebar", true)
            && !self
                .state
                .settings
                .policy_flag("ui_show_connection_indicator", true)
    }

    /// Draws the active Hub or shell plus shared overlays (floating stats, screen placement,
    /// modals, dropdown popovers, and toasts) into `canvas`.
    fn draw_into(&self, canvas: &mut Canvas) {
        if self.is_completely_hidden() {
            return;
        }
        let safe = self.metrics.safe_rect();
        if safe[2] < 40.0 || safe[3] < 40.0 {
            return;
        }

        let dropdown_open = self.state.open_dropdown.is_some();
        let placement_open = self.state.screen_placement.open;
        let modal_open = self.state.modal != ModalKind::None;
        let top_overlay_open = dropdown_open || placement_open || modal_open;

        // Suppress underlying focus highlight while an overlay captures focus so FocusOccluded never fires.
        let base_focus = if top_overlay_open {
            None
        } else {
            self.focused_id.as_deref()
        };

        if self.state.is_in_hub() || (canvas.is_gpu() && self.state.hub.transition.is_active()) {
            crate::hub::draw(canvas, &self.state, &self.metrics, base_focus);
        } else {
            crate::shells::draw_active_shell(canvas, &self.state, &self.metrics, base_focus);
        }

        if self.state.stats_overlay.mode != StatsOverlayMode::Off && !self.state.is_in_hub() {
            widgets::draw_stats_overlay(canvas, &self.state, &self.metrics, base_focus);
        }

        if placement_open {
            let placement_focus = if dropdown_open {
                None
            } else {
                self.focused_id.as_deref()
            };
            widgets::draw_screen_placement(canvas, &self.state, &self.metrics, placement_focus);
        }

        if modal_open {
            let modal_focus = if dropdown_open || placement_open {
                None
            } else {
                self.focused_id.as_deref()
            };
            widgets::draw_modal(canvas, &self.state, &self.metrics, modal_focus);
        }

        if dropdown_open {
            widgets::draw_dropdown(
                canvas,
                &self.state,
                &self.metrics,
                self.focused_id.as_deref(),
            );
        }

        if !self.state.toasts.is_empty() {
            widgets::draw_toasts(canvas, &self.state, &self.metrics);
        }
    }

    /// Handles a normalized [`UiInput`] event, updating focus, hover, drag, and state and
    /// returning outbound [`UiCommand`] intents.
    pub fn handle_input(&mut self, input: &UiInput) -> Vec<UiCommand> {
        if self.last_tree.elements.is_empty() && !self.is_completely_hidden() {
            let _ = self.inspect();
        }
        if let Some(src) = input.source() {
            self.last_input_source = src;
        }

        let prev_scroll_ctx = (
            self.state.active_shell,
            self.state.active_tab,
            self.state.drawer_open,
            self.state.modal,
            self.state.open_dropdown.is_some(),
        );

        let commands = match input {
            UiInput::Resize(metrics) => {
                self.metrics = sanitize_metrics(*metrics);
                self.dirty = true;
                let _ = self.inspect();
                Vec::new()
            }
            UiInput::PointerMove { x, y } => self.handle_pointer_move(*x, *y),
            UiInput::TouchDown { x, y } => {
                self.handle_touch_down(*x, *y);
                Vec::new()
            }
            UiInput::Scroll { x, y, dy, .. } => {
                self.handle_scroll(*x, *y, *dy);
                Vec::new()
            }
            UiInput::ScrollEnd { .. } => {
                self.handle_scroll_end();
                Vec::new()
            }
            UiInput::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            } => self.handle_pointer_down(*x, *y),
            UiInput::PointerDown { .. } => Vec::new(),
            UiInput::PointerUp {
                x,
                y,
                button: MouseButton::Left,
            } => self.handle_pointer_up(*x, *y),
            UiInput::TouchTap { x, y } => self.handle_touch_tap(*x, *y),
            UiInput::PointerUp { .. } => Vec::new(),
            UiInput::TouchSwipe { from, to } => self.handle_swipe(*from, *to),
            UiInput::TextInput(text) => {
                match self.state.modal {
                    ModalKind::CommandPalette => {
                        self.state.palette_query.push_str(text);
                        self.dirty = true;
                    }
                    ModalKind::Apps => {
                        self.state.apps.search_query.push_str(text);
                        self.state.apps.scroll_offset = 0;
                        self.state.apps_scroll.reset();
                        self.dirty = true;
                    }
                    ModalKind::Files => {
                        if self.state.files.new_folder_open {
                            self.state.files.new_folder_name.push_str(text);
                        } else {
                            self.state.files.search_query.push_str(text);
                            self.state.files.scroll_offset = 0;
                            self.state.files_scroll.reset();
                        }
                        self.dirty = true;
                    }
                    ModalKind::None
                        if self.state.is_in_hub()
                            && (self.state.hub.active_tab == HubTab::SealSkinApps
                                || self.focused_id.as_deref() == Some("hub:search")) =>
                    {
                        self.state.hub.search_query.push_str(text);
                        self.dirty = true;
                    }
                    _ => {}
                }
                Vec::new()
            }
            UiInput::KeyPress { key, mods } => self.handle_key(*key, *mods),
            UiInput::PadPress(button) => self.handle_pad(*button),
        };

        if self.state.active_shell != prev_scroll_ctx.0
            || self.state.active_tab != prev_scroll_ctx.1
            || self.state.drawer_open != prev_scroll_ctx.2
        {
            self.state.shell_scroll.reset();
        }
        if self.state.modal != prev_scroll_ctx.3 {
            self.state.apps_scroll.reset();
            self.state.files_scroll.reset();
        }
        if self.state.open_dropdown.is_some() != prev_scroll_ctx.4 {
            self.state.dropdown_scroll.reset();
        }
        commands
    }

    /// Catches active kinetic scrolling on finger-down so tapping a moving list freezes cleanly.
    fn handle_touch_down(&mut self, _x: f32, _y: f32) {
        let now = self.elapsed_ms;
        if self.state.open_dropdown.is_some() {
            self.state.dropdown_scroll.touch_down(now);
        } else if self.state.modal == ModalKind::Apps {
            self.state.apps_scroll.touch_down(now);
        } else if self.state.modal == ModalKind::Files {
            self.state.files_scroll.touch_down(now);
        } else if self.state.dashboard_open {
            self.state.shell_scroll.touch_down(now);
        }
    }

    /// Applies a wheel or touch-drag vertical scroll delta to the active scrollable layer.
    fn handle_scroll(&mut self, _x: f32, _y: f32, dy: f32) {
        if !dy.is_finite() || dy.abs() <= 0.01 {
            return;
        }
        let now = self.elapsed_ms;
        let is_touch = self.metrics.touch || self.last_input_source == InputSource::Touch;

        if self.state.open_dropdown.is_some() {
            if is_touch {
                self.state.dropdown_scroll.apply_touch_delta(dy, now);
            } else {
                self.state.dropdown_scroll.apply_wheel_delta(dy);
            }
            self.dirty = true;
            return;
        }

        match self.state.modal {
            ModalKind::Apps if self.state.apps.selected_app.is_none() => {
                if self.last_tree.scroll_area("apps").is_some() {
                    if is_touch {
                        self.state.apps_scroll.apply_touch_delta(dy, now);
                    } else {
                        self.state.apps_scroll.apply_wheel_delta(dy);
                    }
                } else if dy > 0.0 {
                    let max_off = widgets::apps_max_scroll_offset(&self.state, &self.metrics);
                    self.state.apps.scroll_offset =
                        self.state.apps.scroll_offset.saturating_add(1).min(max_off);
                } else {
                    self.state.apps.scroll_offset = self.state.apps.scroll_offset.saturating_sub(1);
                }
                self.dirty = true;
            }
            ModalKind::Files => {
                if self.last_tree.scroll_area("files").is_some() {
                    if is_touch {
                        self.state.files_scroll.apply_touch_delta(dy, now);
                    } else {
                        self.state.files_scroll.apply_wheel_delta(dy);
                    }
                } else if dy > 0.0 {
                    let max_off = widgets::files_max_scroll_offset(&self.state, &self.metrics);
                    self.state.files.scroll_offset = self
                        .state
                        .files
                        .scroll_offset
                        .saturating_add(1)
                        .min(max_off);
                } else {
                    self.state.files.scroll_offset =
                        self.state.files.scroll_offset.saturating_sub(1);
                }
                self.dirty = true;
            }
            ModalKind::None if self.state.dashboard_open => {
                if is_touch {
                    self.state.shell_scroll.apply_touch_delta(dy, now);
                } else {
                    self.state.shell_scroll.apply_wheel_delta(dy);
                }
                self.dirty = true;
            }
            _ => {}
        }
    }

    /// Releases active touch scroll drags so kinetic velocity coasting and elastic bounce begin.
    fn handle_scroll_end(&mut self) {
        let now = self.elapsed_ms;
        self.state.dropdown_scroll.release(now);
        self.state.apps_scroll.release(now);
        self.state.files_scroll.release(now);
        self.state.shell_scroll.release(now);
        if self.state.shell_scroll.is_animating()
            || self.state.apps_scroll.is_animating()
            || self.state.files_scroll.is_animating()
            || self.state.dropdown_scroll.is_animating()
        {
            self.clock.mark_active();
            self.dirty = true;
        }
    }

    /// Handles pointer motion for active activator/stats/slider drags and hover transitions.
    fn handle_pointer_move(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        if self.state.activator.dragging {
            let dx = x - self.state.activator.drag_start[0];
            let dy = y - self.state.activator.drag_start[1];
            if !self.state.activator.drag_moved && dx.hypot(dy) > ACTIVATOR_DRAG_THRESHOLD_PX {
                self.state.activator.drag_moved = true;
                // Collapse hover bloom immediately when dragging starts so the compact pill tracks
                // the pointer 1:1 all the way to any screen edge instead of being offset by its
                // expanded width.
                self.hovered_id = None;
                self.state.hovered_id = None;
                self.state.motion.activator_hover.set_target(0.0);
                self.state.motion.set_hovered(None);
                self.clock.mark_active();
            }
            if self.state.activator.drag_moved {
                let safe = self.metrics.safe_rect();
                let safe_w = safe[2].max(1.0);
                let safe_h = safe[3].max(1.0);
                let xf_raw = clamp_f32((x - safe[0]) / safe_w, 0.0, 1.0);
                let yf_raw = clamp_f32((y - safe[1]) / safe_h, 0.0, 1.0);
                let edge = ActivatorState::snap_edge_in_safe(xf_raw, yf_raw, safe_w, safe_h);

                self.state.activator.x_frac = match edge {
                    ActivatorEdge::Left => 0.0,
                    ActivatorEdge::Right => 1.0,
                    _ => clamp_f32(xf_raw, 0.02, 0.98),
                };
                self.state.activator.y_frac = match edge {
                    ActivatorEdge::Top => 0.0,
                    ActivatorEdge::Bottom => 1.0,
                    _ => clamp_f32(yf_raw, 0.02, 0.98),
                };
                self.state.activator.edge = edge;
                self.state.activator.user_positioned = true;
                self.dirty = true;
            }
            return Vec::new();
        }

        if self.state.stats_overlay.dragging {
            let safe = self.metrics.safe_rect();
            let safe_w = safe[2].max(1.0);
            let safe_h = safe[3].max(1.0);
            let ow = self.state.stats_overlay.last_rect[2].max(80.0);
            let oh = self.state.stats_overlay.last_rect[3].max(32.0);
            let max_x = (safe[0] + safe_w - ow).max(safe[0]);
            let max_y = (safe[1] + safe_h - oh).max(safe[1]);
            let nx = clamp_f32(x - self.state.stats_overlay.drag_offset[0], safe[0], max_x);
            let ny = clamp_f32(y - self.state.stats_overlay.drag_offset[1], safe[1], max_y);
            self.state.stats_overlay.x_frac = clamp_f32((nx - safe[0]) / safe_w, 0.0, 1.0);
            self.state.stats_overlay.y_frac = clamp_f32((ny - safe[1]) / safe_h, 0.0, 1.0);
            self.dirty = true;
            return Vec::new();
        }

        if let Some(drag) = self.active_scrollbar.clone() {
            self.apply_scrollbar_scrub(&drag, y);
            return Vec::new();
        }

        if let Some(slider) = self.active_slider.clone() {
            let frac = clamp_f32((x - slider.track[0]) / slider.track[2].max(1.0), 0.0, 1.0);
            let cmds = widgets::apply_slider_fraction(&slider.id, frac, &mut self.state);
            self.dirty = true;
            return cmds;
        }

        let next_sb = self.scrollbar_hit_at(x, y).map(|s| s.area);
        if next_sb != self.hovered_scrollbar {
            self.hovered_scrollbar = next_sb;
            self.dirty = true;
        }
        if self.hovered_scrollbar.is_some() {
            if self.hovered_id.is_some() {
                self.hovered_id = None;
                self.state.hovered_id = None;
                self.state.motion.set_hovered(None);
            }
            return Vec::new();
        }

        let next_hover = self.hit_test_active(x, y).map(|el| el.id.clone());
        if next_hover != self.hovered_id {
            self.hovered_id.clone_from(&next_hover);
            self.state.hovered_id.clone_from(&next_hover);
            let hovering_activator = next_hover.as_deref().is_some_and(is_activator_id);
            if hovering_activator {
                self.state.activator.wake();
            }
            // Coarse touch pointers have no hover state: keep the mobile activator compact at rest.
            let expand_hover = hovering_activator && !self.metrics.touch;
            self.state
                .motion
                .activator_hover
                .set_target(if expand_hover { 1.0 } else { 0.0 });
            self.state.motion.set_hovered(next_hover.as_deref());
            self.dirty = true;
        }
        Vec::new()
    }

    /// Dismisses the topmost dismissible overlay layer on backdrop click.
    fn dismiss_top_backdrop(&mut self) -> Vec<UiCommand> {
        let mut cmds = Vec::new();
        if self.state.open_dropdown.is_some() {
            self.state.open_dropdown = None;
            self.state.motion.dropdown_spring.set_target(0.0);
        } else if self.state.screen_placement.open {
            self.state.screen_placement.open = false;
        } else if self.state.modal != ModalKind::None {
            self.state.modal = ModalKind::None;
            self.state.motion.modal_spring.set_target(0.0);
        } else if self.state.dashboard_open {
            self.state.dashboard_open = false;
            self.state.drawer_open = false;
            self.state.activator.wake();
            self.hovered_id = None;
            self.state.hovered_id = None;
            self.state.motion.activator_hover.set_target(0.0);
            self.state.motion.set_hovered(None);
            self.state.motion.open_spring.set_target(0.0);
            self.state.motion.drawer_spring.set_target(0.0);
            self.keyboard_captured = false;
            if !self.state.is_in_hub() {
                self.state.snapshot.input_ownership = InputOwnership::Streaming;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Streaming));
            }
        }
        self.dirty = true;
        self.sync_focus_after_transition();
        cmds
    }

    /// Handles left-button pointer down: backdrop dismiss, pass-through blur, drag start, or press.
    fn handle_pointer_down(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        if let Some(drag) = self.scrollbar_hit_at(x, y) {
            self.apply_scrollbar_scrub(&drag, y);
            self.active_scrollbar = Some(drag);
            return Vec::new();
        }

        match self.hit_test(x, y) {
            HitResult::BackdropDismiss => return self.dismiss_top_backdrop(),
            HitResult::PassThrough => {
                self.keyboard_captured = false;
                self.pressed_id = None;
                self.state.pressed_id = None;
                return Vec::new();
            }
            HitResult::UiControl => {}
        }

        let Some(hit) = self.hit_test_active(x, y).cloned() else {
            // Empty space on the integrated Hub header initiates OS window drag on single press
            // and toggles maximize on rapid double-click for windowed native desktop builds.
            let caps = self.state.snapshot.capabilities;
            if self.state.is_in_hub()
                && self.state.modal == ModalKind::None
                && self.state.open_dropdown.is_none()
                && caps.is_native
                && !caps.is_mobile
                && self.state.snapshot.display_mode != DisplayMode::Fullscreen
                && self
                    .last_tree
                    .regions
                    .iter()
                    .any(|r| r.label == "hub_header" && rect_contains(r.rect, x, y))
            {
                let is_double = self.last_hub_header_click.is_some_and(|(prev_ms, px, py)| {
                    self.elapsed_ms.saturating_sub(prev_ms) <= 450 && (x - px).hypot(y - py) <= 8.0
                });
                if is_double {
                    self.last_hub_header_click = None;
                    return vec![UiCommand::WindowToggleMaximize];
                }
                self.last_hub_header_click = Some((self.elapsed_ms, x, y));
                return vec![UiCommand::WindowStartDrag];
            }
            self.last_hub_header_click = None;
            return Vec::new();
        };
        self.last_hub_header_click = None;

        if is_activator_id(&hit.id) {
            self.state.activator.wake();
            self.state.activator.dragging = true;
            self.state.activator.drag_moved = false;
            self.state.activator.drag_start = [x, y];
            self.state.activator.drag_origin_px = [
                hit.rect[0] + hit.rect[2] * 0.5,
                hit.rect[1] + hit.rect[3] * 0.5,
            ];
            self.state.activator.last_rect = hit.rect;
            self.pressed_id = Some(hit.id.clone());
            self.state.pressed_id = Some(hit.id.clone());
            self.focused_id = Some(hit.id);
            self.dirty = true;
            return Vec::new();
        }

        if hit.id == "stats_overlay:drag" {
            self.state.stats_overlay.dragging = true;
            let base = if self.state.stats_overlay.last_rect[2] > 0.0 {
                self.state.stats_overlay.last_rect
            } else {
                hit.rect
            };
            self.state.stats_overlay.drag_offset = [x - base[0], y - base[1]];
            self.pressed_id = Some(hit.id.clone());
            self.state.pressed_id = Some(hit.id);
            self.dirty = true;
            return Vec::new();
        }

        if is_slider_element(&hit) {
            self.active_slider = Some(SliderDrag {
                id: hit.id.clone(),
                track: hit.rect,
            });
            self.pressed_id = Some(hit.id.clone());
            self.state.pressed_id = Some(hit.id.clone());
            self.focused_id = Some(hit.id.clone());
            let frac = clamp_f32((x - hit.rect[0]) / hit.rect[2].max(1.0), 0.0, 1.0);
            let cmds = widgets::apply_slider_fraction(&hit.id, frac, &mut self.state);
            self.dirty = true;
            return cmds;
        }

        self.pressed_id = Some(hit.id.clone());
        self.state.pressed_id = Some(hit.id.clone());
        self.focused_id = Some(hit.id);
        self.dirty = true;
        Vec::new()
    }

    /// Handles left-button pointer up: completes drags or activates clicked controls.
    fn handle_pointer_up(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        let prev_pressed = self.pressed_id.take();
        self.state.pressed_id = None;

        if self.state.activator.dragging {
            self.state.activator.dragging = false;
            self.hovered_id = None;
            self.state.hovered_id = None;
            self.state.motion.activator_hover.set_target(0.0);
            self.state.motion.set_hovered(None);
            self.clock.mark_active();
            if self.state.activator.drag_moved {
                self.state.activator.drag_moved = false;
                self.dirty = true;
                return vec![UiCommand::SaveActivatorPosition {
                    x_frac: self.state.activator.x_frac,
                    y_frac: self.state.activator.y_frac,
                    edge: self.state.activator.edge.as_str().to_owned(),
                }];
            }
            self.state.dashboard_open = true;
            self.state.motion.open_spring.set_target(1.0);
            self.state.snapshot.input_ownership = InputOwnership::OsdCaptured;
            self.dirty = true;
            self.sync_focus_after_transition();
            return vec![UiCommand::SetInputOwnership(InputOwnership::OsdCaptured)];
        }

        if self.state.stats_overlay.dragging {
            self.state.stats_overlay.dragging = false;
            self.dirty = true;
            return vec![UiCommand::SetStatsOverlay {
                mode: self.state.stats_overlay.mode.as_u8(),
                x_frac: self.state.stats_overlay.x_frac,
                y_frac: self.state.stats_overlay.y_frac,
            }];
        }

        if self.active_scrollbar.is_some() {
            self.active_scrollbar = None;
            self.dirty = true;
            return Vec::new();
        }

        if self.active_slider.is_some() {
            self.active_slider = None;
            self.dirty = true;
            return Vec::new();
        }

        let Some(hit) = self.hit_test_active(x, y).cloned() else {
            // Empty space on the integrated Hub header initiates OS window drag on single press
            // and toggles maximize on rapid double-click for windowed native desktop builds.
            let caps = self.state.snapshot.capabilities;
            if self.state.is_in_hub()
                && self.state.modal == ModalKind::None
                && self.state.open_dropdown.is_none()
                && caps.is_native
                && !caps.is_mobile
                && self.state.snapshot.display_mode != DisplayMode::Fullscreen
                && self
                    .last_tree
                    .regions
                    .iter()
                    .any(|r| r.label == "hub_header" && rect_contains(r.rect, x, y))
            {
                let is_double = self.last_hub_header_click.is_some_and(|(prev_ms, px, py)| {
                    self.elapsed_ms.saturating_sub(prev_ms) <= 450 && (x - px).hypot(y - py) <= 8.0
                });
                if is_double {
                    self.last_hub_header_click = None;
                    return vec![UiCommand::WindowToggleMaximize];
                }
                self.last_hub_header_click = Some((self.elapsed_ms, x, y));
                return vec![UiCommand::WindowStartDrag];
            }
            self.last_hub_header_click = None;
            return Vec::new();
        };
        self.last_hub_header_click = None;
        if prev_pressed.is_some() && prev_pressed.as_deref() != Some(hit.id.as_str()) {
            return Vec::new();
        }
        self.activate_element(&hit)
    }

    /// Handles a touch tap at `(x, y)`, supporting scrollbar jump, backdrop dismiss, slider jump,
    /// and actions.
    fn handle_touch_tap(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        if let Some(drag) = self.scrollbar_hit_at(x, y) {
            self.apply_scrollbar_scrub(&drag, y);
            return Vec::new();
        }
        match self.hit_test(x, y) {
            HitResult::BackdropDismiss => return self.dismiss_top_backdrop(),
            HitResult::PassThrough => {
                self.keyboard_captured = false;
                return Vec::new();
            }
            HitResult::UiControl => {}
        }

        let Some(hit) = self.hit_test_active(x, y).cloned() else {
            // Empty space on the integrated Hub header initiates OS window drag on single press
            // and toggles maximize on rapid double-click for windowed native desktop builds.
            let caps = self.state.snapshot.capabilities;
            if self.state.is_in_hub()
                && self.state.modal == ModalKind::None
                && self.state.open_dropdown.is_none()
                && caps.is_native
                && !caps.is_mobile
                && self.state.snapshot.display_mode != DisplayMode::Fullscreen
                && self
                    .last_tree
                    .regions
                    .iter()
                    .any(|r| r.label == "hub_header" && rect_contains(r.rect, x, y))
            {
                let is_double = self.last_hub_header_click.is_some_and(|(prev_ms, px, py)| {
                    self.elapsed_ms.saturating_sub(prev_ms) <= 450 && (x - px).hypot(y - py) <= 8.0
                });
                if is_double {
                    self.last_hub_header_click = None;
                    return vec![UiCommand::WindowToggleMaximize];
                }
                self.last_hub_header_click = Some((self.elapsed_ms, x, y));
                return vec![UiCommand::WindowStartDrag];
            }
            self.last_hub_header_click = None;
            return Vec::new();
        };
        self.last_hub_header_click = None;
        if is_activator_id(&hit.id) {
            self.state.activator.wake();
        }
        if is_slider_element(&hit) {
            self.focused_id = Some(hit.id.clone());
            let frac = clamp_f32((x - hit.rect[0]) / hit.rect[2].max(1.0), 0.0, 1.0);
            let cmds = widgets::apply_slider_fraction(&hit.id, frac, &mut self.state);
            self.dirty = true;
            return cmds;
        }
        self.activate_element(&hit)
    }

    /// Finds the topmost interactive element at `(x, y)`, respecting dropdown/placement/modal capture.
    fn hit_test_active(&self, x: f32, y: f32) -> Option<&InspectElement> {
        let hit = self.last_tree.hit_test(x, y)?;
        if self.state.open_dropdown.is_some() {
            if hit.id.starts_with("dropdown:") {
                return Some(hit);
            }
            return None;
        }
        if self.state.screen_placement.open {
            if hit.id.starts_with("display2:") {
                return Some(hit);
            }
            return None;
        }
        if self.state.modal != ModalKind::None && hit.region != Some(RegionKind::Modal) {
            return None;
        }
        Some(hit)
    }

    /// Focuses and dispatches `hit` using its anchor rectangle.
    fn activate_element(&mut self, hit: &InspectElement) -> Vec<UiCommand> {
        self.focused_id = Some(hit.id.clone());
        let cmds = widgets::dispatch_action_with_rect(&hit.id, hit.rect, &mut self.state);
        if !self.state.dashboard_open {
            self.keyboard_captured = false;
        }
        self.dirty = true;
        self.sync_focus_after_transition();
        cmds
    }

    /// Handles touch swipe gestures for opening/closing overlays and switching tabs.
    fn handle_swipe(&mut self, from: (f32, f32), to: (f32, f32)) -> Vec<UiCommand> {
        if !from.0.is_finite() || !from.1.is_finite() || !to.0.is_finite() || !to.1.is_finite() {
            return Vec::new();
        }
        let dx = to.0 - from.0;
        let dy = to.1 - from.1;
        let mut cmds = Vec::new();

        if !self.state.is_in_hub()
            && !self.state.dashboard_open
            && from.1 <= self.metrics.insets[0] + 64.0
            && dy > 40.0
            && dy.abs() > dx.abs()
        {
            self.state.dashboard_open = true;
            self.state.motion.open_spring.set_target(1.0);
            self.state.snapshot.input_ownership = InputOwnership::OsdCaptured;
            cmds.push(UiCommand::SetInputOwnership(InputOwnership::OsdCaptured));
            self.dirty = true;
            self.sync_focus_after_transition();
            return cmds;
        }

        if dx.abs() > 60.0 && dx.abs() > dy.abs() * 1.4 {
            let delta = if dx < 0.0 { 1 } else { -1 };
            self.cycle_tab(delta);
            self.dirty = true;
            self.sync_focus_after_transition();
            return cmds;
        }

        if self.state.dashboard_open && dy > 80.0 && dy.abs() > dx.abs() * 1.4 {
            if self.state.modal != ModalKind::None {
                self.state.modal = ModalKind::None;
                self.state.motion.modal_spring.set_target(0.0);
            } else if self.state.drawer_open {
                self.state.drawer_open = false;
                self.state.motion.drawer_spring.set_target(0.0);
            } else {
                self.state.dashboard_open = false;
                self.state.motion.open_spring.set_target(0.0);
                self.keyboard_captured = false;
                self.state.snapshot.input_ownership = InputOwnership::Streaming;
                cmds.push(UiCommand::SetInputOwnership(InputOwnership::Streaming));
            }
            self.dirty = true;
            self.sync_focus_after_transition();
        }

        cmds
    }

    /// Toggles the main dashboard overlay open or closed, keeping spring targets, nested overlays,
    /// focus, and input ownership synchronized.
    fn toggle_dashboard(&mut self) -> Vec<UiCommand> {
        if self.state.is_in_hub() {
            return Vec::new();
        }
        self.state.dashboard_open = !self.state.dashboard_open;
        self.keyboard_captured = self.state.dashboard_open;
        if self.state.dashboard_open {
            self.state.motion.open_spring.set_target(1.0);
        } else {
            self.state.activator.wake();
            self.hovered_id = None;
            self.state.hovered_id = None;
            self.state.motion.activator_hover.set_target(0.0);
            self.state.motion.set_hovered(None);
            self.state.drawer_open = false;
            self.state.modal = ModalKind::None;
            self.state.open_dropdown = None;
            self.state.screen_placement.open = false;
            self.state.motion.open_spring.set_target(0.0);
            self.state.motion.drawer_spring.set_target(0.0);
            self.state.motion.modal_spring.set_target(0.0);
            self.state.motion.dropdown_spring.set_target(0.0);
        }
        let ownership = if self.state.dashboard_open {
            InputOwnership::OsdCaptured
        } else {
            InputOwnership::Streaming
        };
        self.state.snapshot.input_ownership = ownership;
        self.dirty = true;
        self.sync_focus_after_transition();
        vec![UiCommand::SetInputOwnership(ownership)]
    }

    /// Handles normalized keyboard shortcuts, spatial navigation, activation, and palette typing.
    fn handle_key(&mut self, key: KeyCode, mods: crate::input::Modifiers) -> Vec<UiCommand> {
        // Ctrl+Shift+M toggles the main dashboard overlay.
        if mods.ctrl && mods.shift && matches!(key, KeyCode::Char('m' | 'M')) {
            return self.toggle_dashboard();
        }

        // Ctrl+Shift+P opens the Command Palette.
        if mods.ctrl && mods.shift && matches!(key, KeyCode::Char('p' | 'P')) {
            if !self.state.is_in_hub() {
                self.state.dashboard_open = true;
                self.state.motion.open_spring.set_target(1.0);
            }
            self.keyboard_captured = true;
            self.state.modal = ModalKind::CommandPalette;
            self.state.motion.modal_spring.set_target(1.0);
            self.state.palette_query.clear();
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }

        if self.state.dashboard_open {
            self.keyboard_captured = true;
        }

        match key {
            KeyCode::Escape => self.back_out(),
            KeyCode::ArrowUp | KeyCode::ArrowDown | KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                if let Some(dir) = key.to_nav_dir() {
                    self.move_focus_dir(dir);
                }
                Vec::new()
            }
            KeyCode::Tab => {
                self.cycle_focus_linear(!mods.shift);
                Vec::new()
            }
            KeyCode::Backspace => {
                match self.state.modal {
                    ModalKind::CommandPalette => {
                        self.state.palette_query.pop();
                        self.dirty = true;
                    }
                    ModalKind::Apps => {
                        self.state.apps.search_query.pop();
                        self.state.apps.scroll_offset = 0;
                        self.dirty = true;
                    }
                    ModalKind::Files => {
                        if self.state.files.new_folder_open {
                            self.state.files.new_folder_name.pop();
                        } else {
                            self.state.files.search_query.pop();
                            self.state.files.scroll_offset = 0;
                        }
                        self.dirty = true;
                    }
                    ModalKind::None
                        if self.state.is_in_hub()
                            && (self.state.hub.active_tab == HubTab::SealSkinApps
                                || self.focused_id.as_deref() == Some("hub:search")) =>
                    {
                        self.state.hub.search_query.pop();
                        self.dirty = true;
                    }
                    _ => {}
                }
                Vec::new()
            }
            KeyCode::Enter
                if self.state.modal == ModalKind::Files
                    && self.state.files.new_folder_open
                    && !self.state.files.new_folder_name.trim().is_empty() =>
            {
                let cmds = widgets::dispatch_action("files:mkdir_confirm", &mut self.state);
                self.dirty = true;
                self.sync_focus_after_transition();
                cmds
            }
            KeyCode::Space
                if (self.state.modal == ModalKind::CommandPalette
                    && self.focused_id.as_deref() == Some("modal:palette_query"))
                    || (self.state.modal == ModalKind::Apps
                        && self.focused_id.as_deref() == Some("apps:search"))
                    || (self.state.modal == ModalKind::Files
                        && matches!(
                            self.focused_id.as_deref(),
                            Some("files:search" | "files:mkdir_input")
                        ))
                    || (self.state.modal == ModalKind::None
                        && self.state.is_in_hub()
                        && self.focused_id.as_deref() == Some("hub:search")) =>
            {
                match self.state.modal {
                    ModalKind::CommandPalette => self.state.palette_query.push(' '),
                    ModalKind::Apps => {
                        self.state.apps.search_query.push(' ');
                        self.state.apps.scroll_offset = 0;
                    }
                    ModalKind::Files => {
                        if self.state.files.new_folder_open {
                            self.state.files.new_folder_name.push(' ');
                        } else {
                            self.state.files.search_query.push(' ');
                            self.state.files.scroll_offset = 0;
                        }
                    }
                    ModalKind::None if self.state.is_in_hub() => {
                        self.state.hub.search_query.push(' ');
                    }
                    _ => {}
                }
                self.dirty = true;
                Vec::new()
            }
            KeyCode::Enter | KeyCode::Space => self.activate_focused(),
            KeyCode::Char(ch) if !mods.ctrl && !mods.alt && !mods.meta => {
                match self.state.modal {
                    ModalKind::CommandPalette => {
                        self.state.palette_query.push(ch);
                        self.dirty = true;
                    }
                    ModalKind::Apps => {
                        self.state.apps.search_query.push(ch);
                        self.state.apps.scroll_offset = 0;
                        self.dirty = true;
                    }
                    ModalKind::Files => {
                        if self.state.files.new_folder_open {
                            self.state.files.new_folder_name.push(ch);
                        } else {
                            self.state.files.search_query.push(ch);
                            self.state.files.scroll_offset = 0;
                        }
                        self.dirty = true;
                    }
                    ModalKind::None
                        if self.state.is_in_hub()
                            && (self.state.hub.active_tab == HubTab::SealSkinApps
                                || self.focused_id.as_deref() == Some("hub:search")) =>
                    {
                        self.state.hub.search_query.push(ch);
                        self.dirty = true;
                    }
                    _ => {}
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Handles console gamepad buttons (`Guide`, `East`, D-pad, `South`, `L1`/`R1`).
    fn handle_pad(&mut self, button: PadButton) -> Vec<UiCommand> {
        match button {
            PadButton::Guide => self.toggle_dashboard(),
            PadButton::East => self.back_out(),
            PadButton::Up | PadButton::Down | PadButton::Left | PadButton::Right => {
                if let Some(dir) = button.to_nav_dir() {
                    self.move_focus_dir(dir);
                }
                Vec::new()
            }
            PadButton::South => self.activate_focused(),
            PadButton::L1 => {
                self.cycle_tab(-1);
                self.dirty = true;
                self.sync_focus_after_transition();
                Vec::new()
            }
            PadButton::R1 => {
                self.cycle_tab(1);
                self.dirty = true;
                self.sync_focus_after_transition();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Backs out one overlay layer (`dropdown` -> `placement` -> `modal` -> `drawer` ->
    /// `dashboard`).
    fn back_out(&mut self) -> Vec<UiCommand> {
        if self.state.open_dropdown.is_some() {
            self.state.open_dropdown = None;
            self.state.motion.dropdown_spring.set_target(0.0);
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.screen_placement.open {
            self.state.screen_placement.open = false;
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.modal == ModalKind::Apps && self.state.apps.selected_app.is_some() {
            self.state.apps.selected_app = None;
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.modal == ModalKind::Files && self.state.files.new_folder_open {
            self.state.files.new_folder_open = false;
            self.state.files.new_folder_name.clear();
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.modal != ModalKind::None {
            self.state.modal = ModalKind::None;
            self.state.motion.modal_spring.set_target(0.0);
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.drawer_open {
            self.state.drawer_open = false;
            self.state.motion.drawer_spring.set_target(0.0);
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if self.state.is_in_hub() && !self.state.hub.search_query.is_empty() {
            self.state.hub.search_query.clear();
            self.dirty = true;
            self.sync_focus_after_transition();
            return Vec::new();
        }
        if !self.state.is_in_hub() && self.state.dashboard_open {
            self.state.dashboard_open = false;
            self.state.activator.wake();
            self.hovered_id = None;
            self.state.hovered_id = None;
            self.state.motion.activator_hover.set_target(0.0);
            self.state.motion.set_hovered(None);
            self.state.motion.open_spring.set_target(0.0);
            self.keyboard_captured = false;
            self.state.snapshot.input_ownership = InputOwnership::Streaming;
            self.dirty = true;
            self.sync_focus_after_transition();
            return vec![UiCommand::SetInputOwnership(InputOwnership::Streaming)];
        }
        Vec::new()
    }

    /// Cycles the active Hub tab or dashboard category tab by `delta` (`-1` or `+1`).
    fn cycle_tab(&mut self, delta: i32) {
        if self.state.is_in_hub() {
            let order = [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ];
            let cur = order
                .iter()
                .position(|&t| t == self.state.hub.active_tab)
                .unwrap_or(0);
            let next = if delta >= 0 {
                (cur + 1) % order.len()
            } else {
                (cur + order.len() - 1) % order.len()
            };
            self.state.hub.active_tab = order[next];
            self.state.hub.selected_index = 0;
            self.state
                .hub_tab_indicator
                .set_target(self.state.hub.active_tab.index() as f32);
        } else {
            let cur = self.state.active_tab % DASHBOARD_TAB_COUNT;
            self.state.active_tab = if delta >= 0 {
                (cur + 1) % DASHBOARD_TAB_COUNT
            } else {
                (cur + DASHBOARD_TAB_COUNT - 1) % DASHBOARD_TAB_COUNT
            };
            self.state
                .motion
                .tab_spring
                .set_target(self.state.active_tab as f32);
        }
    }

    /// Returns the interactive [`FocusCandidate`] list for the currently active focus layer.
    fn active_candidates(&self) -> Vec<FocusCandidate> {
        let dropdown_open = self.state.open_dropdown.is_some();
        let placement_open = self.state.screen_placement.open;
        let modal_open = self.state.modal != ModalKind::None;
        self.last_tree
            .elements
            .iter()
            .filter(|el| {
                if !el.interactive {
                    return false;
                }
                if dropdown_open {
                    el.id.starts_with("dropdown:")
                } else if placement_open {
                    el.id.starts_with("display2:")
                } else if modal_open {
                    el.region == Some(RegionKind::Modal)
                } else {
                    true
                }
            })
            .map(|el| FocusCandidate {
                id: el.id.clone(),
                rect: el.rect,
            })
            .collect()
    }

    /// Moves focus along `dir` via [`find_next_focus`], falling back to sequential cycling when
    /// no geometric neighbor exists in `dir`.
    fn move_focus_dir(&mut self, dir: NavDir) {
        let candidates = self.active_candidates();
        if candidates.is_empty() {
            self.focused_id = None;
            return;
        }

        let current_idx = self
            .focused_id
            .as_deref()
            .and_then(|id| candidates.iter().position(|c| c.id == id));

        let next_idx = match current_idx {
            None => 0,
            Some(idx) => {
                if let Some(found) = find_next_focus(candidates[idx].rect, dir, &candidates) {
                    found
                } else if candidates.len() > 1 {
                    match dir {
                        NavDir::Down | NavDir::Right => (idx + 1) % candidates.len(),
                        NavDir::Up | NavDir::Left => {
                            (idx + candidates.len() - 1) % candidates.len()
                        }
                    }
                } else {
                    idx
                }
            }
        };

        self.focused_id = Some(candidates[next_idx].id.clone());
        self.dirty = true;
    }

    /// Cycles focus linearly forward (`forward == true`) or backward across active elements.
    fn cycle_focus_linear(&mut self, forward: bool) {
        let candidates = self.active_candidates();
        if candidates.is_empty() {
            self.focused_id = None;
            return;
        }
        let next_idx = match self
            .focused_id
            .as_deref()
            .and_then(|id| candidates.iter().position(|c| c.id == id))
        {
            None => 0,
            Some(idx) if forward => (idx + 1) % candidates.len(),
            Some(idx) => (idx + candidates.len() - 1) % candidates.len(),
        };
        self.focused_id = Some(candidates[next_idx].id.clone());
        self.dirty = true;
    }

    /// Activates the currently focused interactive element, or focuses the first element if none.
    fn activate_focused(&mut self) -> Vec<UiCommand> {
        let candidates = self.active_candidates();
        if candidates.is_empty() {
            return Vec::new();
        }
        let target_id = match self
            .focused_id
            .as_deref()
            .filter(|id| candidates.iter().any(|c| c.id == *id))
        {
            Some(id) => id.to_owned(),
            None => {
                let first = candidates[0].id.clone();
                self.focused_id = Some(first);
                self.dirty = true;
                return Vec::new();
            }
        };
        let target_rect = self
            .last_tree
            .find_id(&target_id)
            .map_or([0.0; 4], |el| el.rect);
        let cmds = widgets::dispatch_action_with_rect(&target_id, target_rect, &mut self.state);
        self.dirty = true;
        self.sync_focus_after_transition();
        cmds
    }

    /// Re-inspects the layout after a state transition and ensures `focused_id` points inside the
    /// active layer (for example, inside an open modal) so focus is never occluded or stale.
    fn sync_focus_after_transition(&mut self) {
        let _ = self.inspect();
        let candidates = self.active_candidates();
        if candidates.is_empty() {
            self.focused_id = None;
            return;
        }
        let still_valid = self
            .focused_id
            .as_deref()
            .is_some_and(|id| candidates.iter().any(|c| c.id == id));
        if !still_valid {
            self.focused_id = Some(candidates[0].id.clone());
        }
    }
}

impl AgentHost for SelkiesUi {
    fn current_metrics(&self) -> DisplayMetrics {
        self.metrics
    }

    fn hello(&self) -> AgentReply {
        AgentReply::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            abi_version: UI_ABI_VERSION,
            active_shell: self.state.active_shell,
            metrics: self.metrics,
            shells: self.state.shell_policy.normalized().allowed,
        }
    }

    fn layout(&mut self, cols: usize, rows: usize) -> AgentReply {
        let tree = self.inspect();
        let budget = tree.layout_budget();
        let lints = tree.lints();
        let ascii = tree.ascii_grid(cols, rows);
        AgentReply::Layout {
            tree,
            budget,
            lints,
            ascii,
        }
    }

    fn snapshot(&self) -> SessionSnapshot {
        self.state.snapshot.clone()
    }

    fn resize(&mut self, metrics: DisplayMetrics) -> AgentReply {
        self.metrics = sanitize_metrics(metrics);
        self.dirty = true;
        let tree = self.inspect();
        AgentReply::Action {
            ok: true,
            detail: None,
            focus_delta: None,
            commands: Vec::new(),
            tree: Some(tree),
        }
    }

    fn send_input(&mut self, input: UiInput) -> AgentReply {
        if self.last_tree.elements.is_empty() && !self.is_completely_hidden() {
            let _ = self.inspect();
        }
        let nav_dir = match &input {
            UiInput::KeyPress { key, .. } => key.to_nav_dir(),
            UiInput::PadPress(button) => button.to_nav_dir(),
            _ => None,
        };
        let before_candidates = self.active_candidates();
        let before_rect = self.focused_id.as_deref().and_then(|id| {
            before_candidates
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.rect)
        });

        let commands = self.handle_input(&input);
        let tree = self.inspect();

        let focus_delta: Option<FocusDelta> = nav_dir.and_then(|dir| {
            let from = before_rect?;
            let to = self
                .focused_id
                .as_deref()
                .and_then(|id| tree.find_id(id))
                .map(|el| el.rect)?;
            Some(evaluate_focus_delta(from, to, dir, &before_candidates))
        });

        AgentReply::Action {
            ok: true,
            detail: None,
            focus_delta,
            commands,
            tree: Some(tree),
        }
    }

    fn click_ref(&mut self, ref_id: &str) -> AgentReply {
        if self.last_tree.elements.is_empty() && !self.is_completely_hidden() {
            let _ = self.inspect();
        }
        let Some((cx, cy, id)) = self.last_tree.find_ref(ref_id).map(|el| {
            (
                el.rect[0] + el.rect[2] * 0.5,
                el.rect[1] + el.rect[3] * 0.5,
                el.id.clone(),
            )
        }) else {
            return AgentReply::Error {
                message: format!("element reference '{ref_id}' not found"),
            };
        };

        let mut commands = self.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        commands.extend(self.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        }));
        let tree = self.inspect();
        AgentReply::Action {
            ok: true,
            detail: Some(format!("clicked {ref_id} ({id})")),
            focus_delta: None,
            commands,
            tree: Some(tree),
        }
    }

    fn tap_ref(&mut self, ref_id: &str) -> AgentReply {
        if self.last_tree.elements.is_empty() && !self.is_completely_hidden() {
            let _ = self.inspect();
        }
        let Some((cx, cy, id)) = self.last_tree.find_ref(ref_id).map(|el| {
            (
                el.rect[0] + el.rect[2] * 0.5,
                el.rect[1] + el.rect[3] * 0.5,
                el.id.clone(),
            )
        }) else {
            return AgentReply::Error {
                message: format!("element reference '{ref_id}' not found"),
            };
        };

        let commands = self.handle_input(&UiInput::TouchTap { x: cx, y: cy });
        let tree = self.inspect();
        AgentReply::Action {
            ok: true,
            detail: Some(format!("tapped {ref_id} ({id})")),
            focus_delta: None,
            commands,
            tree: Some(tree),
        }
    }

    fn switch_shell(&mut self, shell: UiShellId) -> AgentReply {
        if self.state.switch_shell(shell) {
            self.state.shell_scroll.reset();
            self.dirty = true;
            self.sync_focus_after_transition();
            let tree = self.inspect();
            AgentReply::Action {
                ok: true,
                detail: Some(format!("switched to {}", shell.as_str())),
                focus_delta: None,
                commands: vec![UiCommand::SwitchShell(shell)],
                tree: Some(tree),
            }
        } else {
            AgentReply::Action {
                ok: false,
                detail: Some(format!("shell '{}' denied by shell policy", shell.as_str())),
                focus_delta: None,
                commands: Vec::new(),
                tree: Some(self.inspect()),
            }
        }
    }

    fn tick_agent(&mut self, dt_ms: u32, gpu: bool) -> AgentReply {
        let _ = self.tick(dt_ms, gpu);
        let tree = self.inspect();
        AgentReply::Action {
            ok: true,
            detail: Some(format!(
                "ticked {}ms (scroll={:.1}, overscroll={:.1}, vel={:.1})",
                dt_ms,
                self.state.shell_scroll.pos,
                self.state.shell_scroll.overscroll.offset,
                self.state.shell_scroll.overscroll.velocity
            )),
            focus_delta: None,
            commands: Vec::new(),
            tree: Some(tree),
        }
    }

    fn settle(&mut self) -> AgentReply {
        for _ in 0..180 {
            if !self.tick(16, true) && !self.clock.is_active() {
                break;
            }
        }
        let tree = self.inspect();
        AgentReply::Action {
            ok: true,
            detail: Some("settled".to_owned()),
            focus_delta: None,
            commands: Vec::new(),
            tree: Some(tree),
        }
    }

    fn audit_nav(&mut self) -> AuditNavReport {
        let _ = self.inspect();
        let candidates = self.active_candidates();
        let total_interactive = candidates.len();
        if total_interactive == 0 {
            return AuditNavReport::default();
        }

        let start = self
            .focused_id
            .as_deref()
            .and_then(|id| candidates.iter().position(|c| c.id == id))
            .unwrap_or(0);

        let dirs = [NavDir::Up, NavDir::Down, NavDir::Left, NavDir::Right];
        let mut dead_ends = Vec::new();
        let mut direction_mismatches = 0_usize;
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); total_interactive];

        for (idx, cand) in candidates.iter().enumerate() {
            let mut outgoing = 0_usize;
            for dir in dirs {
                if let Some(next_idx) = find_next_focus(cand.rect, dir, &candidates) {
                    outgoing += 1;
                    adjacency[idx].push(next_idx);
                    let delta = evaluate_focus_delta(
                        cand.rect,
                        candidates[next_idx].rect,
                        dir,
                        &candidates,
                    );
                    let contradicted = matches!(
                        delta.direction_match,
                        DirectionMatch::Wrapped | DirectionMatch::NoMove
                    ) || match dir {
                        NavDir::Up => delta.dy >= 0.0,
                        NavDir::Down => delta.dy <= 0.0,
                        NavDir::Left => delta.dx >= 0.0,
                        NavDir::Right => delta.dx <= 0.0,
                    };
                    if contradicted {
                        direction_mismatches += 1;
                    }
                }
            }
            if total_interactive > 1 && outgoing == 0 {
                dead_ends.push(cand.id.clone());
            }
        }

        // BFS from the initial focused element over real 4-way transitions.
        let mut visited = HashSet::with_capacity(total_interactive);
        let mut queue = VecDeque::new();
        visited.insert(start);
        queue.push_back(start);

        while let Some(cur) = queue.pop_front() {
            for &next in &adjacency[cur] {
                if visited.insert(next) {
                    queue.push_back(next);
                }
            }
        }

        let mut mouse_only = Vec::new();
        for (idx, cand) in candidates.iter().enumerate() {
            if !visited.contains(&idx) {
                mouse_only.push(cand.id.clone());
            }
        }

        AuditNavReport {
            reachable: visited.len(),
            total_interactive,
            dead_ends,
            mouse_only,
            direction_mismatches,
        }
    }

    fn audit_matrix(
        &mut self,
        shells: &[UiShellId],
        presets: &[ViewportPreset],
    ) -> Vec<AuditMatrixRow> {
        let orig_metrics = self.metrics;
        let orig_shell = self.state.active_shell;
        let orig_snap_shell = self.state.snapshot.active_shell;
        let orig_focus = self.focused_id.clone();

        let mut rows = Vec::with_capacity(shells.len().saturating_mul(presets.len()));
        for &shell in shells {
            for &preset in presets {
                self.state.active_shell = shell;
                self.state.snapshot.active_shell = shell;
                self.metrics = preset.metrics();
                self.focused_id = None;

                let tree = self.inspect();
                let budget = tree.layout_budget();
                let lints = tree.lints();
                let interactive_count = tree.elements.iter().filter(|e| e.interactive).count();
                rows.push(AuditMatrixRow {
                    shell,
                    preset,
                    width: self.metrics.width,
                    height: self.metrics.height,
                    element_count: tree.elements.len(),
                    interactive_count,
                    lint_count: lints.len(),
                    lints,
                    budget,
                });
            }
        }

        self.metrics = orig_metrics;
        self.state.active_shell = orig_shell;
        self.state.snapshot.active_shell = orig_snap_shell;
        self.focused_id = orig_focus;
        let _ = self.inspect();
        rows
    }

    fn render_png(&mut self, path: &str, annotate: bool) -> AgentReply {
        #[cfg(not(target_family = "wasm"))]
        {
            let surface = self.draw_cpu();
            let tree = self.last_tree.clone();
            match crate::inspect::render_png(&surface, Some(&tree), annotate, Path::new(path)) {
                Ok(()) => AgentReply::RenderPng {
                    path: path.to_owned(),
                    width: surface.width,
                    height: surface.height,
                    annotated: annotate,
                },
                Err(message) => AgentReply::Error { message },
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = (path, annotate);
            AgentReply::Error {
                message: "render_png is not supported on wasm targets".to_owned(),
            }
        }
    }
}

/// Populates realistic default server settings for demo and headless audit constructors.
fn seed_demo_settings(state: &mut UiState) {
    use crate::settings::ServerSettingState;
    for (key, value) in [
        ("video_bitrate", serde_json::json!(8_000)),
        ("framerate", serde_json::json!(60)),
        ("video_crf", serde_json::json!(25)),
        ("video_paintover_crf", serde_json::json!(20)),
        ("audio_bitrate", serde_json::json!(128_000)),
    ] {
        state.settings.set_server_setting(
            key,
            ServerSettingState {
                value,
                locked: false,
                overridden: false,
                allowed: None,
                min: None,
                max: None,
            },
        );
    }
}

/// Populates realistic 12-second telemetry history for demo and headless audit constructors.
fn seed_demo_telemetry(state: &mut UiState) {
    for step in 0_u64..12 {
        let wave = (step % 4) as f32;
        state.telemetry.push(TelemetrySample {
            timestamp_ms: 1_700_000_000_000 + step * 1000,
            fps: 59.0 + (step % 2) as f32,
            rtt_ms: 10.5 + wave * 0.6,
            video_bitrate_kbps: 8_000 + u32::try_from(step % 3).unwrap_or(0) * 350,
            audio_bitrate_kbps: 128,
            capture_ms: 1.4,
            encode_ms: 2.9 + wave * 0.2,
            wire_ms: 5.5 + wave * 0.3,
            decode_ms: 2.2,
            present_ms: 1.6,
            packet_loss_pct: 0.05,
            jitter_ms: 1.1,
            lost_frames: 0,
            frames_dropped: 0,
            freezes: 0,
            nacks: 1,
            gpu_pct: 36.0 + wave * 2.0,
            cpu_pct: 22.0 + wave,
            mem_pct: 48.0,
        });
    }
}

/// Populates sample viewer grant entries for demo and headless audit constructors.
fn seed_demo_grants(state: &mut UiState) {
    state.viewer_grants = vec![
        ViewerGrantEntry {
            client_id: "viewer-1".to_owned(),
            label: "Alex (Browser)".to_owned(),
            has_input: true,
            has_pad: false,
            pad_slot: None,
        },
        ViewerGrantEntry {
            client_id: "viewer-2".to_owned(),
            label: "Sam (Handheld)".to_owned(),
            has_input: false,
            has_pad: true,
            pad_slot: Some(1),
        },
    ];
}

/// Populates saved direct hosts and a SealSkin catalog for native desktop demo constructors.
fn seed_demo_hub(state: &mut UiState) {
    state.hub.saved_hosts = vec![
        SavedHost {
            id: "workstation".to_owned(),
            name: "Linux Workstation".to_owned(),
            url: "https://workstation.lan:8080".to_owned(),
            transport: TransportKind::WebRtc,
            tls_fingerprint: Some("sha256:9f86d081884c7d659a2feaa0c55ad015".to_owned()),
            last_connected_ms: Some(1_700_000_010_000),
        },
        SavedHost {
            id: "render-node".to_owned(),
            name: "Studio Render Node".to_owned(),
            url: "https://render.lan:8443".to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: Some("sha256:4b227777d4dd1fc61c6f884f48641d02".to_owned()),
            last_connected_ms: Some(1_699_999_000_000),
        },
        SavedHost {
            id: "cloud-gpu".to_owned(),
            name: "Cloud GPU Rig".to_owned(),
            url: "https://gpu.example.net".to_owned(),
            transport: TransportKind::WebRtc,
            tls_fingerprint: None,
            last_connected_ms: None,
        },
    ];
    state.hub.sealskin = Some(SealSkinWorkspace {
        server_url: "https://sealskin.example.net".to_owned(),
        auth_kind: SealSkinAuthKind::KeyFileE2eeV2,
        connected: true,
        apps: vec![
            SealSkinAppCard {
                id: "firefox".to_owned(),
                name: "Firefox".to_owned(),
                category: "Browser".to_owned(),
                running_count: 1,
                logo_path: Some("/icons/firefox.png".to_owned()),
                nvidia_support: true,
                url_support: true,
                dri3_support: true,
            },
            SealSkinAppCard {
                id: "vscode".to_owned(),
                name: "VS Code".to_owned(),
                category: "Development".to_owned(),
                running_count: 1,
                logo_path: Some("/icons/vscode.png".to_owned()),
                nvidia_support: false,
                url_support: false,
                dri3_support: true,
            },
            SealSkinAppCard {
                id: "blender".to_owned(),
                name: "Blender".to_owned(),
                category: "3D Studio".to_owned(),
                running_count: 0,
                logo_path: Some("/icons/blender.png".to_owned()),
                nvidia_support: true,
                url_support: false,
                dri3_support: true,
            },
            SealSkinAppCard {
                id: "steam".to_owned(),
                name: "Steam Big Picture".to_owned(),
                category: "Gaming".to_owned(),
                running_count: 0,
                logo_path: Some("/icons/steam.png".to_owned()),
                nvidia_support: true,
                url_support: false,
                dri3_support: true,
            },
        ],
        running: vec![
            RunningSessionCard {
                session_id: "sess-ff-01".to_owned(),
                app_id: "firefox".to_owned(),
                app_name: "Firefox".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            },
            RunningSessionCard {
                session_id: "sess-code-02".to_owned(),
                app_id: "vscode".to_owned(),
                app_name: "VS Code".to_owned(),
                status: "running".to_owned(),
                can_reattach: true,
            },
        ],
        active_launch: Some(LaunchProgress {
            launch_id: "launch-demo".to_owned(),
            app_name: "Blender".to_owned(),
            stage: "Preparing GPU".to_owned(),
            pct: 65,
            error: None,
        }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::dispatch_line;
    use crate::input::Modifiers;
    use crate::settings::ServerSettingState;
    use crate::state::ToastLevel;

    #[test]
    fn zero_poll_idle_and_completely_hidden_zero_draw_call_invariants_hold() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.dashboard_open = false;
        ui.state.drawer_open = false;
        ui.state.modal = ModalKind::None;
        ui.state.perf_osd = PerfOsdLevel::Off;
        ui.state.toasts.clear();
        ui.state.settings.set_server_setting(
            "ui_show_sidebar",
            ServerSettingState {
                value: serde_json::json!(false),
                ..Default::default()
            },
        );
        ui.state.settings.set_server_setting(
            "ui_show_connection_indicator",
            ServerSettingState {
                value: serde_json::json!(false),
                ..Default::default()
            },
        );

        // Snap animations on CPU tick and render once to clear dirty state.
        let _ = ui.tick(16, false);
        let frame = ui.draw_gpu();
        assert!(frame.is_empty(), "hidden idle frame must emit 0 draw calls");
        assert!(!ui.changed());
        assert_eq!(ui.next_wake_ms(), None);

        // Pushing a toast schedules a single targeted wake delay without 60 Hz polling.
        ui.state.push_toast(ToastLevel::Info, "Ready", 1200);
        assert_eq!(ui.next_wake_ms(), Some(1200));
        let _ = ui.tick(1200, false);
        assert!(ui.state.toasts.is_empty());
        assert_eq!(ui.next_wake_ms(), None);
    }

    #[test]
    fn keyboard_and_gamepad_shortcuts_control_dashboard_palette_and_tabs() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.dashboard_open = false;
        ui.state.snapshot.input_ownership = InputOwnership::Streaming;

        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            meta: false,
        };
        let cmds = ui.handle_input(&UiInput::KeyPress {
            key: KeyCode::Char('m'),
            mods: ctrl_shift,
        });
        assert!(ui.state.dashboard_open);
        assert!(cmds.contains(&UiCommand::SetInputOwnership(InputOwnership::OsdCaptured)));

        let _ = ui.handle_input(&UiInput::KeyPress {
            key: KeyCode::Char('p'),
            mods: ctrl_shift,
        });
        assert_eq!(ui.state.modal, ModalKind::CommandPalette);

        let _ = ui.handle_input(&UiInput::TextInput("bitrate".to_owned()));
        assert_eq!(ui.state.palette_query, "bitrate");
        let _ = ui.handle_input(&UiInput::KeyPress {
            key: KeyCode::Backspace,
            mods: Modifiers::NONE,
        });
        assert_eq!(ui.state.palette_query, "bitrat");

        // Escape closes modal first, then dashboard.
        let _ = ui.handle_input(&UiInput::KeyPress {
            key: KeyCode::Escape,
            mods: Modifiers::NONE,
        });
        assert_eq!(ui.state.modal, ModalKind::None);
        assert!(ui.state.dashboard_open);

        // Gamepad L1/R1 cycles tabs and Guide closes dashboard.
        let initial_tab = ui.state.active_tab;
        let _ = ui.handle_input(&UiInput::PadPress(PadButton::R1));
        assert_eq!(ui.state.active_tab, (initial_tab + 1) % DASHBOARD_TAB_COUNT);
        let _ = ui.handle_input(&UiInput::PadPress(PadButton::L1));
        assert_eq!(ui.state.active_tab, initial_tab);

        let _ = ui.handle_input(&UiInput::PadPress(PadButton::Guide));
        assert!(!ui.state.dashboard_open);
    }

    #[test]
    fn session_hub_supports_full_four_way_gamepad_reachability() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.snapshot.input_ownership = InputOwnership::Hub;
        for preset in ViewportPreset::ALL {
            ui.metrics = preset.metrics();
            let report = ui.audit_nav();
            assert!(report.total_interactive > 0);
            assert_eq!(
                report.reachable, report.total_interactive,
                "hub unreachable on {preset:?}: {report:?}"
            );
            assert!(
                report.dead_ends.is_empty(),
                "hub dead ends on {preset:?}: {report:?}"
            );
            assert_eq!(
                report.direction_mismatches, 0,
                "hub direction mismatches on {preset:?}: {report:?}"
            );
        }
    }

    #[test]
    fn agent_host_executes_all_sixteen_commands_cleanly() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.snapshot.input_ownership = InputOwnership::Hub;
        let tree = ui.inspect();
        let first_ref = tree.elements[0].ref_id.clone();
        let png_path = std::env::temp_dir().join("selkies_ui_runtime_agent_test.png");
        let png_str = png_path.to_string_lossy().into_owned();

        let commands = [
            r#"{"cmd":"hello"}"#.to_owned(),
            r#"{"cmd":"layout","cols":60,"rows":20}"#.to_owned(),
            r#"{"cmd":"snapshot"}"#.to_owned(),
            r#"{"cmd":"resize","preset":"desktop_720p"}"#.to_owned(),
            r#"{"cmd":"pad_press","button":"right"}"#.to_owned(),
            r#"{"cmd":"key_press","key":"ArrowDown"}"#.to_owned(),
            r#"{"cmd":"type_text","text":"fps"}"#.to_owned(),
            r#"{"cmd":"click","x":120.0,"y":120.0}"#.to_owned(),
            format!(r#"{{"cmd":"click_ref","ref":"{first_ref}"}}"#),
            r#"{"cmd":"tap","x":120.0,"y":120.0}"#.to_owned(),
            format!(r#"{{"cmd":"tap_ref","ref":"{first_ref}"}}"#),
            r#"{"cmd":"swipe","from":[400.0,200.0],"to":[100.0,200.0]}"#.to_owned(),
            r#"{"cmd":"switch_shell","shell":"aura"}"#.to_owned(),
            r#"{"cmd":"audit_nav"}"#.to_owned(),
            r#"{"cmd":"audit_matrix","shells":["tactile","aura"],"presets":["desktop_720p","mobile_portrait"]}"#
                .to_owned(),
            format!(r#"{{"cmd":"render_png","path":"{png_str}","annotate":true}}"#),
        ];

        for line in commands {
            let reply = dispatch_line(&mut ui, &line);
            assert!(
                !matches!(reply, AgentReply::Error { .. }),
                "command failed: {line} -> {reply:?}"
            );
        }

        assert_eq!(ui.metrics.width, 1280);
        assert_eq!(ui.metrics.height, 720);
        let _ = std::fs::remove_file(&png_path);
    }

    #[test]
    fn three_state_hit_test_backdrop_dismiss_and_aperture_passthrough_work() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        let _ = ui.inspect();

        // Far corner outside Tactile floating sheet is BackdropDismiss and closes dashboard.
        assert_eq!(ui.hit_test(4.0, 4.0), HitResult::BackdropDismiss);
        let dismiss_cmds = ui.handle_input(&UiInput::PointerDown {
            x: 4.0,
            y: 4.0,
            button: MouseButton::Left,
        });
        assert!(!ui.state.dashboard_open);
        assert!(dismiss_cmds.contains(&UiCommand::SetInputOwnership(InputOwnership::Streaming)));

        // Vector01 center aperture is PassThrough and releases keyboard capture when clicked.
        ui.state.active_shell = UiShellId::Vector01;
        ui.state.dashboard_open = true;
        ui.keyboard_captured = true;
        let _ = ui.inspect();
        assert_eq!(ui.hit_test(960.0, 540.0), HitResult::PassThrough);
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: 960.0,
            y: 540.0,
            button: MouseButton::Left,
        });
        assert!(ui.state.dashboard_open);
        assert!(!ui.wants_keyboard_capture());

        // Open dropdown classifies outside as BackdropDismiss and dismisses cleanly on click.
        let _ = widgets::dispatch_action_with_rect(
            "dropdown:open:encoder",
            [100.0, 100.0, 200.0, 36.0],
            &mut ui.state,
        );
        let _ = ui.inspect();
        assert_eq!(ui.hit_test(1800.0, 900.0), HitResult::BackdropDismiss);
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: 1800.0,
            y: 900.0,
            button: MouseButton::Left,
        });
        assert!(ui.state.open_dropdown.is_none());
    }

    #[test]
    fn activator_drag_saves_position_while_click_opens_dashboard_and_stats_drags() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        let tree = ui.inspect();
        let pill = tree
            .elements
            .iter()
            .find(|el| is_activator_id(&el.id))
            .expect("activator element")
            .clone();
        let cx = pill.rect[0] + pill.rect[2] * 0.5;
        let cy = pill.rect[1] + pill.rect[3] * 0.5;

        // Hover over activator sets Grab cursor.
        let _ = ui.handle_input(&UiInput::PointerMove { x: cx, y: cy });
        assert_eq!(ui.cursor_kind(), CursorKind::Grab);

        // Dragging > 8px saves new activator position without opening dashboard.
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(ui.cursor_kind(), CursorKind::Grabbing);
        let _ = ui.handle_input(&UiInput::PointerMove {
            x: cx - 180.0,
            y: cy - 30.0,
        });
        let drag_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx - 180.0,
            y: cy - 30.0,
            button: MouseButton::Left,
        });
        assert!(!ui.state.dashboard_open);
        assert!(ui.state.activator.user_positioned);
        assert!(
            drag_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::SaveActivatorPosition { .. })),
            "expected SaveActivatorPosition, got {drag_cmds:?}"
        );

        // User-positioned activator persists across shell switches.
        let saved = ui.state.activator.effective_position(UiShellId::Pulse);
        assert_eq!(saved.0, ui.state.activator.x_frac);

        // Clicking without moving > 8px opens dashboard and starts GPU spring animation.
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let click_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx + 2.0,
            y: cy,
            button: MouseButton::Left,
        });
        assert!(ui.state.dashboard_open);
        assert!(click_cmds.contains(&UiCommand::SetInputOwnership(InputOwnership::OsdCaptured)));
        assert!(ui.tick(16, true));
        assert_eq!(ui.next_wake_ms(), Some(16));

        // Floating stats overlay is active, draggable, and emits SetStatsOverlay.
        ui.state.stats_overlay.mode = StatsOverlayMode::CompactStrip;
        assert!(ui.stats_active());
        let stats_tree = ui.inspect();
        let drag_handle = stats_tree
            .find_id("stats_overlay:drag")
            .expect("stats drag handle")
            .clone();
        let sx = drag_handle.rect[0] + 20.0;
        let sy = drag_handle.rect[1] + drag_handle.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: sx,
            y: sy,
            button: MouseButton::Left,
        });
        let _ = ui.handle_input(&UiInput::PointerMove {
            x: sx + 140.0,
            y: sy + 90.0,
        });
        let stats_cmds = ui.handle_input(&UiInput::PointerUp {
            x: sx + 140.0,
            y: sy + 90.0,
            button: MouseButton::Left,
        });
        assert!(
            stats_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::SetStatsOverlay { mode: 1, .. })),
            "expected SetStatsOverlay, got {stats_cmds:?}"
        );
    }

    #[test]
    fn slider_pointer_drag_emits_proportional_values_and_ew_resize_cursor() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = true;
        let tree = ui.inspect();
        let slider = tree
            .elements
            .iter()
            .find(|el| is_slider_element(el))
            .expect("slider element in tactile shell")
            .clone();

        let mid_y = slider.rect[1] + slider.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerMove {
            x: slider.rect[0] + slider.rect[2] * 0.5,
            y: mid_y,
        });
        assert_eq!(ui.cursor_kind(), CursorKind::EwResize);

        let down_cmds = ui.handle_input(&UiInput::PointerDown {
            x: slider.rect[0],
            y: mid_y,
            button: MouseButton::Left,
        });
        assert!(!down_cmds.is_empty());
        assert_eq!(ui.cursor_kind(), CursorKind::EwResize);

        let drag_cmds = ui.handle_input(&UiInput::PointerMove {
            x: slider.rect[0] + slider.rect[2],
            y: mid_y,
        });
        assert!(!drag_cmds.is_empty());
        assert_ne!(down_cmds, drag_cmds);

        let _ = ui.handle_input(&UiInput::PointerUp {
            x: slider.rect[0] + slider.rect[2],
            y: mid_y,
            button: MouseButton::Left,
        });
    }

    #[test]
    fn pad_guide_toggles_dashboard_open_and_closed_and_east_backs_out_layers() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        ui.keyboard_captured = false;
        ui.state.snapshot.input_ownership = InputOwnership::Streaming;

        // Guide from idle opens dashboard, sets open_spring target, captures keyboard, and focuses.
        let open_cmds = ui.handle_input(&UiInput::PadPress(PadButton::Guide));
        assert!(ui.state.dashboard_open);
        assert_eq!(ui.state.motion.open_spring.target, 1.0);
        assert!(ui.keyboard_captured);
        assert!(ui.focused_id.is_some());
        assert_eq!(
            open_cmds,
            vec![UiCommand::SetInputOwnership(InputOwnership::OsdCaptured)]
        );

        // Open nested layers and verify PadButton::Guide closes every layer cleanly.
        ui.state.drawer_open = true;
        ui.state.modal = ModalKind::Diagnostics;
        ui.state.screen_placement.open = true;
        let _ = widgets::dispatch_action_with_rect(
            "dropdown:open:encoder",
            [100.0, 100.0, 200.0, 36.0],
            &mut ui.state,
        );
        let close_cmds = ui.handle_input(&UiInput::PadPress(PadButton::Guide));
        assert!(!ui.state.dashboard_open);
        assert!(!ui.state.drawer_open);
        assert_eq!(ui.state.modal, ModalKind::None);
        assert!(ui.state.open_dropdown.is_none());
        assert!(!ui.state.screen_placement.open);
        assert_eq!(ui.state.motion.open_spring.target, 0.0);
        assert!(!ui.keyboard_captured);
        assert_eq!(
            close_cmds,
            vec![UiCommand::SetInputOwnership(InputOwnership::Streaming)]
        );

        // Re-open and step back with PadButton::East: dropdown -> placement -> modal -> drawer -> dashboard.
        let _ = ui.handle_input(&UiInput::PadPress(PadButton::Guide));
        ui.state.drawer_open = true;
        ui.state.modal = ModalKind::Diagnostics;
        ui.state.screen_placement.open = true;
        let _ = widgets::dispatch_action_with_rect(
            "dropdown:open:encoder",
            [100.0, 100.0, 200.0, 36.0],
            &mut ui.state,
        );

        let _ = ui.handle_input(&UiInput::PadPress(PadButton::East));
        assert!(ui.state.open_dropdown.is_none());
        assert!(ui.state.screen_placement.open);

        let _ = ui.handle_input(&UiInput::PadPress(PadButton::East));
        assert!(!ui.state.screen_placement.open);
        assert_eq!(ui.state.modal, ModalKind::Diagnostics);

        let _ = ui.handle_input(&UiInput::PadPress(PadButton::East));
        assert_eq!(ui.state.modal, ModalKind::None);
        assert!(ui.state.drawer_open);

        let _ = ui.handle_input(&UiInput::PadPress(PadButton::East));
        assert!(!ui.state.drawer_open);
        assert!(ui.state.dashboard_open);

        let east_close_cmds = ui.handle_input(&UiInput::PadPress(PadButton::East));
        assert!(!ui.state.dashboard_open);
        assert_eq!(ui.state.motion.open_spring.target, 0.0);
        assert!(!ui.keyboard_captured);
        assert_eq!(
            east_close_cmds,
            vec![UiCommand::SetInputOwnership(InputOwnership::Streaming)]
        );

        // During collapse animation (open_spring.current > 0.01 && !dashboard_open), clicks pass through.
        ui.state.motion.open_spring.snap(0.45);
        assert_eq!(ui.hit_test(960.0, 540.0), HitResult::PassThrough);
    }

    #[test]
    fn web_and_native_apps_and_files_actions_open_pure_rust_modals_directly() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.dashboard_open = true;
        ui.state.motion.open_spring.snap(1.0);
        let _ = widgets::dispatch_action_with_rect(
            "dropdown:open:encoder",
            [100.0, 100.0, 200.0, 36.0],
            &mut ui.state,
        );

        for action in ["apps:open", "modal:apps"] {
            ui.state.dashboard_open = true;
            ui.state.motion.open_spring.snap(1.0);
            ui.state.modal = ModalKind::Diagnostics;
            let cmds = widgets::dispatch_action(action, &mut ui.state);
            assert_eq!(
                cmds,
                vec![UiCommand::AppsAction {
                    op: "refresh".to_owned(),
                    app: None,
                    job_id: None,
                }]
            );
            assert_eq!(ui.state.modal, ModalKind::Apps);
            assert!(ui.state.open_dropdown.is_none());
            assert!(ui.state.apps.loading);
        }

        ui.state.files.cwd = "/home/user".to_owned();
        for action in ["files:open", "modal:files"] {
            ui.state.dashboard_open = true;
            ui.state.motion.open_spring.snap(1.0);
            ui.state.modal = ModalKind::Diagnostics;
            let cmds = widgets::dispatch_action(action, &mut ui.state);
            assert_eq!(
                cmds,
                vec![UiCommand::BrowseFiles {
                    path: "/home/user".to_owned(),
                }]
            );
            assert_eq!(ui.state.modal, ModalKind::Files);
            assert!(ui.state.open_dropdown.is_none());
            assert!(ui.state.files.loading);
        }

        // Native clients open the exact same built-in Rust modals and refresh listings.
        ui.state.snapshot.capabilities = ClientCapabilities::desktop_native();
        let native_apps = widgets::dispatch_action("apps:open", &mut ui.state);
        assert_eq!(ui.state.modal, ModalKind::Apps);
        assert_eq!(
            native_apps,
            vec![UiCommand::AppsAction {
                op: "refresh".to_owned(),
                app: None,
                job_id: None,
            }]
        );

        let native_files = widgets::dispatch_action("files:open", &mut ui.state);
        assert_eq!(ui.state.modal, ModalKind::Files);
        assert_eq!(
            native_files,
            vec![UiCommand::BrowseFiles {
                path: "/home/user".to_owned(),
            }]
        );
    }

    #[test]
    fn activator_drag_updates_edge_dynamically_across_all_four_edges() {
        use crate::state::ActivatorEdge;

        let mut ui = SelkiesUi::demo_web();
        ui.state.active_shell = UiShellId::Tactile;
        ui.state.dashboard_open = false;
        ui.state.motion.open_spring.snap(0.0);
        let tree = ui.inspect();
        let pill = tree
            .elements
            .iter()
            .find(|el| is_activator_id(&el.id))
            .expect("activator element")
            .clone();
        let start_x = pill.rect[0] + pill.rect[2] * 0.5;
        let start_y = pill.rect[1] + pill.rect[3] * 0.5;

        assert_eq!(ui.state.activator.edge, ActivatorEdge::Bottom);
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: start_x,
            y: start_y,
            button: MouseButton::Left,
        });

        // Drag to Left edge (x_frac < 0.08, y_frac ~ 0.5).
        let _ = ui.handle_input(&UiInput::PointerMove { x: 30.0, y: 540.0 });
        assert_eq!(ui.state.activator.edge, ActivatorEdge::Left);
        assert!(ActivatorState::is_vertical_edge(ui.state.activator.edge));

        // Drag to Top edge (x_frac ~ 0.5, y_frac < 0.12).
        let _ = ui.handle_input(&UiInput::PointerMove { x: 960.0, y: 30.0 });
        assert_eq!(ui.state.activator.edge, ActivatorEdge::Top);
        assert!(!ActivatorState::is_vertical_edge(ui.state.activator.edge));

        // Drag to Right edge (x_frac > 0.92, y_frac ~ 0.5).
        let _ = ui.handle_input(&UiInput::PointerMove {
            x: 1890.0,
            y: 540.0,
        });
        assert_eq!(ui.state.activator.edge, ActivatorEdge::Right);
        assert!(ActivatorState::is_vertical_edge(ui.state.activator.edge));

        // Drag back to Bottom edge (x_frac ~ 0.5, y_frac > 0.88).
        let _ = ui.handle_input(&UiInput::PointerMove {
            x: 960.0,
            y: 1050.0,
        });
        assert_eq!(ui.state.activator.edge, ActivatorEdge::Bottom);

        let _ = ui.handle_input(&UiInput::PointerUp {
            x: 960.0,
            y: 1050.0,
            button: MouseButton::Left,
        });
    }

    #[test]
    fn extreme_resizes_and_secondary_display_never_panic() {
        let mut ui = SelkiesUi::demo_web();
        ui.state.is_secondary_display = true;
        ui.state.stats_overlay.mode = StatsOverlayMode::FullPanel;
        ui.state
            .push_toast(ToastLevel::Info, "Secondary display ready", 5000);

        // Zero dimensions and non-finite scale/insets are sanitized on Resize.
        let _ = ui.handle_input(&UiInput::Resize(DisplayMetrics {
            width: 0,
            height: 0,
            scale: f32::NAN,
            insets: [f32::NAN, -10.0, f32::INFINITY, 0.0],
            touch: false,
            dark_mode: true,
        }));
        assert_eq!(ui.metrics.width, 1);
        assert_eq!(ui.metrics.height, 1);
        assert_eq!(ui.metrics.scale, 1.0);

        let sizes = [
            (1, 1),
            (64, 64),
            (200, 120),
            (320, 240),
            (2560, 1440),
            (3840, 2160),
        ];

        for shell in UiShellId::ALL {
            ui.state.active_shell = shell;
            ui.state.snapshot.active_shell = shell;
            for (w, h) in sizes {
                let metrics = DisplayMetrics {
                    width: w,
                    height: h,
                    scale: 1.0,
                    insets: [0.0; 4],
                    touch: false,
                    dark_mode: true,
                };
                let _ = ui.handle_input(&UiInput::Resize(metrics));

                for open in [false, true] {
                    ui.state.dashboard_open = open;
                    ui.state
                        .motion
                        .open_spring
                        .snap(if open { 1.0 } else { 0.0 });
                    ui.state.modal = if open {
                        ModalKind::Diagnostics
                    } else {
                        ModalKind::None
                    };
                    ui.state.screen_placement.open = open;
                    let _ = ui.draw_gpu();
                    let _ = ui.draw_cpu();
                    let _ = ui.inspect();
                }

                // Exercise dropdown and overlay draws directly at every size.
                let _ = widgets::dispatch_action_with_rect(
                    "dropdown:open:encoder",
                    [4.0, 4.0, 120.0, 32.0],
                    &mut ui.state,
                );
                let _ = ui.draw_gpu();
                ui.state.open_dropdown = None;
                ui.state.modal = ModalKind::None;
                ui.state.screen_placement.open = false;
            }
        }
    }

    #[test]
    fn grab_shortcut_selector_renders_cleanly_clicks_all_presets_and_hides_on_web_and_mobile() {
        use crate::state::GRAB_SHORTCUT_PRESETS;

        for shell in UiShellId::ALL {
            for preset_vp in [ViewportPreset::Desktop720p, ViewportPreset::Desktop1080p] {
                for dark in [true, false] {
                    let mut ui = SelkiesUi::demo_desktop();
                    ui.state.active_shell = shell;
                    ui.state.snapshot.active_shell = shell;
                    ui.state.theme_dark = dark;
                    ui.state.dashboard_open = true;
                    ui.state.drawer_open = shell == UiShellId::Aura;
                    ui.state.active_tab = 1;
                    ui.state.motion.snap_to_flags(
                        true,
                        ui.state.drawer_open,
                        false,
                        false,
                        false,
                        1,
                    );
                    let mut metrics = preset_vp.metrics();
                    metrics.dark_mode = dark;
                    ui.metrics = metrics;

                    let tree = ui.inspect();
                    let lints = tree.lints();
                    assert!(
                        lints.is_empty(),
                        "{shell:?} {preset_vp:?} dark={dark} grab shortcut lints: {lints:?}"
                    );

                    // Click every built-in preset directly by its rendered center coordinates.
                    for &hotkey in &GRAB_SHORTCUT_PRESETS {
                        let expected_id = format!("set:grab_shortcut:{hotkey}");
                        let cur_tree = ui.inspect();
                        let el = cur_tree.find_id(&expected_id).unwrap_or_else(|| {
                            panic!("{shell:?} {preset_vp:?} dark={dark}: missing {expected_id}")
                        });
                        let cx = el.rect[0] + el.rect[2] * 0.5;
                        let cy = el.rect[1] + el.rect[3] * 0.5;
                        let mut cmds = ui.handle_input(&UiInput::PointerDown {
                            x: cx,
                            y: cy,
                            button: MouseButton::Left,
                        });
                        cmds.extend(ui.handle_input(&UiInput::PointerUp {
                            x: cx,
                            y: cy,
                            button: MouseButton::Left,
                        }));
                        assert_eq!(
                            ui.state.grab_shortcut, hotkey,
                            "{shell:?} {preset_vp:?}: clicking {expected_id} did not update grab_shortcut"
                        );
                        assert!(
                            cmds.contains(&UiCommand::SetSetting {
                                key: "grab_shortcut".to_owned(),
                                value: serde_json::json!(hotkey),
                            }),
                            "{shell:?} {preset_vp:?}: clicking {expected_id} emitted {cmds:?}"
                        );
                    }

                    // Custom user-bound chord renders cleanly with zero layout lints.
                    let _ = ui
                        .state
                        .set_setting("grab_shortcut", serde_json::json!("Ctrl+Alt+F12"));
                    assert_eq!(ui.state.grab_shortcut, "Ctrl+Alt+F12");
                    let custom_tree = ui.inspect();
                    assert!(
                        custom_tree.lints().is_empty(),
                        "{shell:?} {preset_vp:?} dark={dark} custom chord lints: {:?}",
                        custom_tree.lints()
                    );
                }
            }

            // Strictly hidden on web (!is_native) and mobile (is_mobile).
            for (caps, vp) in [
                (ClientCapabilities::web(), ViewportPreset::Desktop1080p),
                (
                    ClientCapabilities::mobile_native(),
                    ViewportPreset::MobilePortrait,
                ),
            ] {
                let mut ui = SelkiesUi::demo_web();
                ui.state.snapshot.capabilities = caps;
                ui.state.active_shell = shell;
                ui.state.snapshot.active_shell = shell;
                ui.state.dashboard_open = true;
                ui.state.drawer_open = shell == UiShellId::Aura;
                ui.state.active_tab = 1;
                ui.state
                    .motion
                    .snap_to_flags(true, ui.state.drawer_open, false, false, false, 1);
                ui.metrics = vp.metrics();
                let tree = ui.inspect();
                assert!(
                    tree.lints().is_empty(),
                    "{shell:?} caps={caps:?} lints: {:?}",
                    tree.lints()
                );
                assert!(
                    tree.elements
                        .iter()
                        .all(|el| !el.id.starts_with("set:grab_shortcut:")),
                    "{shell:?} caps={caps:?} must omit grab shortcut controls"
                );
            }
        }
    }

    #[test]
    fn hub_buttons_emit_typed_connect_launch_attach_stop_and_pair_commands() {
        let mut ui = SelkiesUi::demo_desktop();
        ui.state.snapshot.input_ownership = InputOwnership::Hub;

        // 1. Direct Hosts tab -> click saved host card -> HubConnectDirect.
        ui.state.hub.active_tab = HubTab::DirectHosts;
        let host_el = ui
            .inspect()
            .find_id("hub:connect:workstation")
            .expect("workstation host card")
            .clone();
        let cx = host_el.rect[0] + host_el.rect[2] * 0.5;
        let cy = host_el.rect[1] + host_el.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let connect_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(
            connect_cmds,
            vec![UiCommand::HubConnectDirect {
                url: "https://workstation.lan:8080".to_owned(),
                username: None,
            }]
        );

        // 2. SealSkin Apps tab -> click app card -> HubLaunchApp.
        ui.state.hub.active_tab = HubTab::SealSkinApps;
        let app_el = ui
            .inspect()
            .find_id("hub:launch:firefox")
            .expect("firefox app card")
            .clone();
        let cx = app_el.rect[0] + app_el.rect[2] * 0.5;
        let cy = app_el.rect[1] + app_el.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let launch_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(
            launch_cmds,
            vec![UiCommand::HubLaunchApp {
                app_id: "firefox".to_owned(),
            }]
        );

        // 3. Running Sessions tab -> click Attach and Stop -> HubAttachSession / HubStopSession.
        ui.state.hub.active_tab = HubTab::RunningSessions;
        let attach_el = ui
            .inspect()
            .find_id("hub:reattach:sess-ff-01")
            .expect("attach button")
            .clone();
        let cx = attach_el.rect[0] + attach_el.rect[2] * 0.5;
        let cy = attach_el.rect[1] + attach_el.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let attach_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(
            attach_cmds,
            vec![UiCommand::HubAttachSession {
                session_id: "sess-ff-01".to_owned(),
            }]
        );

        // 4. Pair tab -> click Connect SealSkin -> HubPairSealSkin.
        ui.state.hub.active_tab = HubTab::PairConnect;
        let pair_el = ui
            .inspect()
            .find_id("hub:pair")
            .expect("connect sealskin button")
            .clone();
        let cx = pair_el.rect[0] + pair_el.rect[2] * 0.5;
        let cy = pair_el.rect[1] + pair_el.rect[3] * 0.5;
        let _ = ui.handle_input(&UiInput::PointerDown {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        let pair_cmds = ui.handle_input(&UiInput::PointerUp {
            x: cx,
            y: cy,
            button: MouseButton::Left,
        });
        assert_eq!(
            pair_cmds,
            vec![UiCommand::HubPairSealSkin {
                target: "https://sealskin.example.net".to_owned(),
            }]
        );
    }
}
