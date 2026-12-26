/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Typed NDJSON `--agent` command and reply protocol for headless UI auditing and automation.
//!
//! External test drivers and automated UI auditors converse with a headless Selkies runtime over
//! newline-delimited JSON lines. [`AgentCommand`] enumerates every supported command, [`AgentReply`]
//! enumerates every structured reply, and [`AgentHost`] defines the runtime interface implemented
//! by the UI host runtime to service those commands deterministically.

use serde::{Deserialize, Serialize};

use crate::contract::{SessionSnapshot, UiCommand, UiShellId};
use crate::input::{
    DisplayMetrics, FocusDelta, KeyCode, Modifiers, MouseButton, PadButton, UiInput, ViewportPreset,
};
use crate::inspect::{AuditMatrixRow, AuditNavReport, InspectTree, LayoutBudget, LayoutLint};

/// Current NDJSON agent protocol version advertised in [`AgentReply::Hello`].
pub const AGENT_PROTOCOL_VERSION: u32 = 1;

/// Default ASCII layout map column width when `layout` omits `cols`.
pub const DEFAULT_ASCII_COLS: usize = 80;

/// Default ASCII layout map row height when `layout` omits `rows`.
pub const DEFAULT_ASCII_ROWS: usize = 24;

/// Single NDJSON command sent by an automated UI driver to a headless [`AgentHost`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum AgentCommand {
    /// Requests protocol version, active shell, viewport metrics, and available shells.
    Hello,
    /// Captures the current [`InspectTree`], [`LayoutBudget`], lints, and ASCII spatial grid.
    Layout {
        /// Optional ASCII grid column count (defaults to [`DEFAULT_ASCII_COLS`]).
        #[serde(default)]
        cols: Option<usize>,
        /// Optional ASCII grid row count (defaults to [`DEFAULT_ASCII_ROWS`]).
        #[serde(default)]
        rows: Option<usize>,
    },
    /// Returns the latest [`SessionSnapshot`] bound to the UI runtime.
    Snapshot,
    /// Updates viewport metrics either from a named [`ViewportPreset`] or explicit field overrides.
    Resize {
        /// Optional preset applied as the starting metrics before individual field overrides.
        #[serde(default)]
        preset: Option<ViewportPreset>,
        /// Optional logical width override in pixels.
        #[serde(default)]
        width: Option<u32>,
        /// Optional logical height override in pixels.
        #[serde(default)]
        height: Option<u32>,
        /// Optional backing pixel density scale override.
        #[serde(default)]
        scale: Option<f32>,
        /// Optional safe-area insets `[top, right, bottom, left]`.
        #[serde(default)]
        insets: Option<[f32; 4]>,
        /// Optional touch-device flag override.
        #[serde(default)]
        touch: Option<bool>,
        /// Optional host dark-mode preference override.
        #[serde(default)]
        dark_mode: Option<bool>,
    },
    /// Injects a single gamepad button press.
    PadPress {
        /// Gamepad button to press.
        button: PadButton,
    },
    /// Injects a single keyboard key press by key name (parsed via [`KeyCode::parse`]).
    KeyPress {
        /// Key name such as `"Enter"`, `"ArrowDown"`, `"Escape"`, `"F1"`, or `"a"`.
        key: String,
        /// Active keyboard modifiers.
        #[serde(default)]
        mods: Modifiers,
    },
    /// Injects committed UTF-8 text input into the currently focused field.
    TypeText {
        /// Text string to deliver.
        text: String,
    },
    /// Performs a pointer press and release at logical coordinates `(x, y)`.
    Click {
        /// Horizontal logical coordinate.
        x: f32,
        /// Vertical logical coordinate.
        y: f32,
        /// Optional pointer button (defaults to [`MouseButton::Left`]).
        #[serde(default)]
        button: Option<MouseButton>,
    },
    /// Clicks the center of the element identified by its `@eN` reference handle.
    ClickRef {
        /// Target element reference such as `"@e1"`.
        #[serde(alias = "ref")]
        ref_id: String,
    },
    /// Performs a touch tap at logical coordinates `(x, y)`.
    Tap {
        /// Horizontal logical coordinate.
        x: f32,
        /// Vertical logical coordinate.
        y: f32,
    },
    /// Taps the center of the element identified by its `@eN` reference handle.
    TapRef {
        /// Target element reference such as `"@e1"`.
        #[serde(alias = "ref")]
        ref_id: String,
    },
    /// Performs a touch swipe gesture from `from` to `to` in logical pixels.
    Swipe {
        /// Swipe start `(x, y)`.
        from: (f32, f32),
        /// Swipe end `(x, y)`.
        to: (f32, f32),
    },
    /// Delivers a scroll wheel or continuous touch drag-scroll delta at `(x, y)`.
    Scroll {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
        /// Horizontal scroll delta in logical pixels.
        #[serde(default)]
        dx: f32,
        /// Vertical scroll delta in logical pixels.
        dy: f32,
    },
    /// Ends an active touch scroll drag, launching kinetic velocity coasting or rubber-band bounce.
    ScrollEnd {
        /// Final horizontal coordinate in logical pixels.
        x: f32,
        /// Final vertical coordinate in logical pixels.
        y: f32,
    },
    /// Delivers a finger-down touch event at `(x, y)` to catch active kinetic coasts.
    TouchDown {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
    },
    /// Simulates a multi-step pointer drag from `from` to `to` (for activator or slider testing).
    Drag {
        /// Drag start `(x, y)`.
        from: (f32, f32),
        /// Drag end `(x, y)`.
        to: (f32, f32),
        /// Number of intermediate pointer-move steps (defaults to 6).
        #[serde(default)]
        steps: Option<u32>,
    },
    /// Advances animations and kinetic scroll physics by `dt_ms` milliseconds.
    Tick {
        /// Elapsed milliseconds to simulate.
        dt_ms: u32,
        /// Whether GPU animation mode is active (defaults to `true`).
        #[serde(default)]
        gpu: Option<bool>,
    },
    /// Advances animations and kinetic scroll physics until completely settled.
    Settle,
    /// Switches the active Rust UI shell (subject to the runtime's shell policy).
    SwitchShell {
        /// Requested target shell.
        shell: UiShellId,
    },
    /// Audits 4-way keyboard/gamepad reachability across all interactive elements in the active view.
    AuditNav,
    /// Audits layout lints and spatial budgets across a matrix of shells and viewport presets.
    AuditMatrix {
        /// Optional subset of shells to audit (defaults to [`UiShellId::ALL`]).
        #[serde(default)]
        shells: Option<Vec<UiShellId>>,
        /// Optional subset of viewport presets to audit (defaults to [`ViewportPreset::ALL`]).
        #[serde(default)]
        presets: Option<Vec<ViewportPreset>>,
    },
    /// Rasterizes the current frame on CPU and writes a raw or annotated PNG to `path`.
    RenderPng {
        /// Destination filesystem path for the output PNG.
        path: String,
        /// When `true`, overlays hitboxes, focus rings, safe-area insets, and lint markers.
        #[serde(default)]
        annotate: bool,
    },
}

/// Structured NDJSON reply emitted by an [`AgentHost`] for each [`AgentCommand`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum AgentReply {
    /// Handshake metadata describing the active headless UI runtime.
    Hello {
        /// NDJSON agent protocol version ([`AGENT_PROTOCOL_VERSION`]).
        protocol_version: u32,
        /// Shared contract ABI version ([`crate::contract::UI_ABI_VERSION`]).
        abi_version: u32,
        /// Currently active Rust UI shell.
        active_shell: UiShellId,
        /// Current viewport metrics.
        metrics: DisplayMetrics,
        /// Shells available under the active policy.
        shells: Vec<UiShellId>,
    },
    /// Complete inspection snapshot of the current rendered frame.
    Layout {
        /// Tagged element and region tree.
        tree: InspectTree,
        /// Spatial coverage budget and dead zones.
        budget: LayoutBudget,
        /// Automated layout, safe-area, touch-target, clipping, and contrast lints.
        lints: Vec<LayoutLint>,
        /// Fixed-width ASCII spatial layout map.
        ascii: String,
    },
    /// Current session state snapshot.
    Snapshot {
        /// Latest [`SessionSnapshot`] known to the UI runtime.
        snapshot: SessionSnapshot,
    },
    /// Outcome of an interactive input, resize, or shell-switch command.
    Action {
        /// `true` when the command succeeded.
        ok: bool,
        /// Optional human-readable status or warning detail.
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Focus movement telemetry when the action triggered directional navigation.
        #[serde(skip_serializing_if = "Option::is_none")]
        focus_delta: Option<FocusDelta>,
        /// Host [`UiCommand`] intents emitted by the shell while handling the input.
        #[serde(default)]
        commands: Vec<UiCommand>,
        /// Optional refreshed inspection tree after the action completed.
        #[serde(skip_serializing_if = "Option::is_none")]
        tree: Option<InspectTree>,
    },
    /// Result of [`AgentCommand::AuditNav`].
    AuditNav {
        /// Reachability, dead-end, mouse-only, and directional-mismatch metrics.
        report: AuditNavReport,
    },
    /// Result of [`AgentCommand::AuditMatrix`].
    AuditMatrix {
        /// Audit rows for every `(shell, viewport preset)` combination requested.
        rows: Vec<AuditMatrixRow>,
    },
    /// Result of [`AgentCommand::RenderPng`].
    RenderPng {
        /// Written output path.
        path: String,
        /// Image width in pixels.
        width: u32,
        /// Image height in pixels.
        height: u32,
        /// Whether hitbox and lint annotations were rendered into the PNG.
        annotated: bool,
    },
    /// Structured error returned when a command cannot be parsed or executed.
    Error {
        /// Human-readable failure description.
        message: String,
    },
}

/// Runtime adapter implemented by the headless UI runtime to execute [`AgentCommand`] requests.
pub trait AgentHost {
    /// Returns the runtime's current viewport metrics.
    fn current_metrics(&self) -> DisplayMetrics;

    /// Handles [`AgentCommand::Hello`].
    fn hello(&self) -> AgentReply;

    /// Handles [`AgentCommand::Layout`] with concrete ASCII grid dimensions.
    fn layout(&mut self, cols: usize, rows: usize) -> AgentReply;

    /// Returns the current [`SessionSnapshot`].
    fn snapshot(&self) -> SessionSnapshot;

    /// Applies updated [`DisplayMetrics`] and returns an [`AgentReply::Action`].
    fn resize(&mut self, metrics: DisplayMetrics) -> AgentReply;

    /// Delivers a normalized [`UiInput`] event to the active shell.
    fn send_input(&mut self, input: UiInput) -> AgentReply;

    /// Performs a pointer click at the center of `@eN` (`ref_id`).
    fn click_ref(&mut self, ref_id: &str) -> AgentReply;

    /// Performs a touch tap at the center of `@eN` (`ref_id`).
    fn tap_ref(&mut self, ref_id: &str) -> AgentReply;

    /// Switches to `shell` subject to the active shell policy.
    fn switch_shell(&mut self, shell: UiShellId) -> AgentReply;

    /// Runs the 4-way navigation reachability audit on the active shell and viewport.
    fn audit_nav(&mut self) -> AuditNavReport;

    /// Runs the cross-shell, cross-viewport layout audit matrix.
    fn audit_matrix(
        &mut self,
        shells: &[UiShellId],
        presets: &[ViewportPreset],
    ) -> Vec<AuditMatrixRow>;

    /// Renders the current frame to a PNG file at `path`.
    fn render_png(&mut self, path: &str, annotate: bool) -> AgentReply;

    /// Advances UI animations and scroll physics by `dt_ms` (defaults to no-op for stub hosts).
    fn tick_agent(&mut self, _dt_ms: u32, _gpu: bool) -> AgentReply {
        AgentReply::Action {
            ok: true,
            detail: None,
            focus_delta: None,
            commands: Vec::new(),
            tree: None,
        }
    }

    /// Runs `tick_agent` until all animations and scroll physics settle (defaults to no-op).
    fn settle(&mut self) -> AgentReply {
        AgentReply::Action {
            ok: true,
            detail: None,
            focus_delta: None,
            commands: Vec::new(),
            tree: None,
        }
    }

    /// Dispatches a parsed [`AgentCommand`] onto the typed host methods.
    fn dispatch(&mut self, cmd: AgentCommand) -> AgentReply {
        match cmd {
            AgentCommand::Hello => self.hello(),
            AgentCommand::Layout { cols, rows } => self.layout(
                cols.unwrap_or(DEFAULT_ASCII_COLS),
                rows.unwrap_or(DEFAULT_ASCII_ROWS),
            ),
            AgentCommand::Snapshot => AgentReply::Snapshot {
                snapshot: self.snapshot(),
            },
            AgentCommand::Resize {
                preset,
                width,
                height,
                scale,
                insets,
                touch,
                dark_mode,
            } => {
                let mut metrics =
                    preset.map_or_else(|| self.current_metrics(), DisplayMetrics::preset);
                if let Some(w) = width {
                    metrics.width = w;
                }
                if let Some(h) = height {
                    metrics.height = h;
                }
                if let Some(s) = scale {
                    metrics.scale = s;
                }
                if let Some(ins) = insets {
                    metrics.insets = ins;
                }
                if let Some(t) = touch {
                    metrics.touch = t;
                }
                if let Some(d) = dark_mode {
                    metrics.dark_mode = d;
                }
                self.resize(metrics)
            }
            AgentCommand::PadPress { button } => self.send_input(UiInput::PadPress(button)),
            AgentCommand::KeyPress { key, mods } => match KeyCode::parse(&key) {
                Some(code) => self.send_input(UiInput::KeyPress { key: code, mods }),
                None => AgentReply::Error {
                    message: format!("unknown key name '{key}'"),
                },
            },
            AgentCommand::TypeText { text } => self.send_input(UiInput::TextInput(text)),
            AgentCommand::Click { x, y, button } => {
                let btn = button.unwrap_or(MouseButton::Left);
                let _ = self.send_input(UiInput::PointerDown { x, y, button: btn });
                self.send_input(UiInput::PointerUp { x, y, button: btn })
            }
            AgentCommand::ClickRef { ref_id } => self.click_ref(&ref_id),
            AgentCommand::Tap { x, y } => self.send_input(UiInput::TouchTap { x, y }),
            AgentCommand::TapRef { ref_id } => self.tap_ref(&ref_id),
            AgentCommand::Swipe { from, to } => self.send_input(UiInput::TouchSwipe { from, to }),
            AgentCommand::Scroll { x, y, dx, dy } => {
                self.send_input(UiInput::Scroll { x, y, dx, dy })
            }
            AgentCommand::ScrollEnd { x, y } => self.send_input(UiInput::ScrollEnd { x, y }),
            AgentCommand::TouchDown { x, y } => self.send_input(UiInput::TouchDown { x, y }),
            AgentCommand::Drag { from, to, steps } => {
                let n = steps.unwrap_or(6).clamp(1, 60);
                let _ = self.send_input(UiInput::PointerDown {
                    x: from.0,
                    y: from.1,
                    button: MouseButton::Left,
                });
                for step in 1..=n {
                    let t = (step as f32) / (n as f32);
                    let x = from.0 + (to.0 - from.0) * t;
                    let y = from.1 + (to.1 - from.1) * t;
                    let _ = self.send_input(UiInput::PointerMove { x, y });
                }
                self.send_input(UiInput::PointerUp {
                    x: to.0,
                    y: to.1,
                    button: MouseButton::Left,
                })
            }
            AgentCommand::Tick { dt_ms, gpu } => self.tick_agent(dt_ms, gpu.unwrap_or(true)),
            AgentCommand::Settle => self.settle(),
            AgentCommand::SwitchShell { shell } => self.switch_shell(shell),
            AgentCommand::AuditNav => AgentReply::AuditNav {
                report: self.audit_nav(),
            },
            AgentCommand::AuditMatrix { shells, presets } => {
                let shell_slice: &[UiShellId] = shells.as_deref().unwrap_or(&UiShellId::ALL);
                let preset_slice: &[ViewportPreset] =
                    presets.as_deref().unwrap_or(&ViewportPreset::ALL);
                AgentReply::AuditMatrix {
                    rows: self.audit_matrix(shell_slice, preset_slice),
                }
            }
            AgentCommand::RenderPng { path, annotate } => self.render_png(&path, annotate),
        }
    }
}

/// Parses one NDJSON command line into an [`AgentCommand`].
pub fn parse_command_line(line: &str) -> Result<AgentCommand, String> {
    serde_json::from_str(line.trim()).map_err(|err| format!("invalid agent command JSON: {err}"))
}

/// Serializes an [`AgentReply`] into a single-line JSON string suitable for NDJSON output.
pub fn format_reply_line(reply: &AgentReply) -> Result<String, String> {
    serde_json::to_string(reply).map_err(|err| format!("failed to serialize agent reply: {err}"))
}

/// Parses and dispatches a single NDJSON line against `host`, turning parse errors into
/// [`AgentReply::Error`].
pub fn dispatch_line<H: AgentHost>(host: &mut H, line: &str) -> AgentReply {
    match parse_command_line(line) {
        Ok(cmd) => host.dispatch(cmd),
        Err(message) => AgentReply::Error { message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::UI_ABI_VERSION;

    struct StubHost {
        metrics: DisplayMetrics,
        shell: UiShellId,
        last_inputs: Vec<UiInput>,
    }

    impl StubHost {
        fn new() -> Self {
            Self {
                metrics: DisplayMetrics::preset(ViewportPreset::Desktop1080p),
                shell: UiShellId::Tactile,
                last_inputs: Vec::new(),
            }
        }
    }

    impl AgentHost for StubHost {
        fn current_metrics(&self) -> DisplayMetrics {
            self.metrics
        }

        fn hello(&self) -> AgentReply {
            AgentReply::Hello {
                protocol_version: AGENT_PROTOCOL_VERSION,
                abi_version: UI_ABI_VERSION,
                active_shell: self.shell,
                metrics: self.metrics,
                shells: UiShellId::ALL.to_vec(),
            }
        }

        fn layout(&mut self, _cols: usize, _rows: usize) -> AgentReply {
            AgentReply::Layout {
                tree: InspectTree::default(),
                budget: LayoutBudget::default(),
                lints: Vec::new(),
                ascii: String::new(),
            }
        }

        fn snapshot(&self) -> SessionSnapshot {
            SessionSnapshot::default()
        }

        fn resize(&mut self, metrics: DisplayMetrics) -> AgentReply {
            self.metrics = metrics;
            AgentReply::Action {
                ok: true,
                detail: None,
                focus_delta: None,
                commands: Vec::new(),
                tree: None,
            }
        }

        fn send_input(&mut self, input: UiInput) -> AgentReply {
            self.last_inputs.push(input);
            AgentReply::Action {
                ok: true,
                detail: None,
                focus_delta: None,
                commands: Vec::new(),
                tree: None,
            }
        }

        fn click_ref(&mut self, ref_id: &str) -> AgentReply {
            AgentReply::Action {
                ok: true,
                detail: Some(format!("clicked {ref_id}")),
                focus_delta: None,
                commands: Vec::new(),
                tree: None,
            }
        }

        fn tap_ref(&mut self, ref_id: &str) -> AgentReply {
            AgentReply::Action {
                ok: true,
                detail: Some(format!("tapped {ref_id}")),
                focus_delta: None,
                commands: Vec::new(),
                tree: None,
            }
        }

        fn switch_shell(&mut self, shell: UiShellId) -> AgentReply {
            self.shell = shell;
            AgentReply::Action {
                ok: true,
                detail: None,
                focus_delta: None,
                commands: vec![UiCommand::SwitchShell(shell)],
                tree: None,
            }
        }

        fn audit_nav(&mut self) -> AuditNavReport {
            AuditNavReport {
                reachable: 4,
                total_interactive: 4,
                dead_ends: Vec::new(),
                mouse_only: Vec::new(),
                direction_mismatches: 0,
            }
        }

        fn audit_matrix(
            &mut self,
            shells: &[UiShellId],
            presets: &[ViewportPreset],
        ) -> Vec<AuditMatrixRow> {
            let mut rows = Vec::new();
            for &shell in shells {
                for &preset in presets {
                    let m = preset.metrics();
                    rows.push(AuditMatrixRow {
                        shell,
                        preset,
                        width: m.width,
                        height: m.height,
                        element_count: 0,
                        interactive_count: 0,
                        lint_count: 0,
                        lints: Vec::new(),
                        budget: LayoutBudget::default(),
                    });
                }
            }
            rows
        }

        fn render_png(&mut self, path: &str, annotate: bool) -> AgentReply {
            AgentReply::RenderPng {
                path: path.to_string(),
                width: self.metrics.width,
                height: self.metrics.height,
                annotated: annotate,
            }
        }
    }

    #[test]
    fn all_sixteen_agent_commands_round_trip_and_dispatch() {
        let lines = [
            r#"{"cmd":"hello"}"#,
            r#"{"cmd":"layout","cols":60,"rows":20}"#,
            r#"{"cmd":"snapshot"}"#,
            r#"{"cmd":"resize","preset":"mobile_portrait"}"#,
            r#"{"cmd":"pad_press","button":"south"}"#,
            r#"{"cmd":"key_press","key":"ArrowDown","mods":{"shift":true}}"#,
            r#"{"cmd":"type_text","text":"selkies"}"#,
            r#"{"cmd":"click","x":100.0,"y":50.0}"#,
            r#"{"cmd":"click_ref","ref":"@e1"}"#,
            r#"{"cmd":"tap","x":24.0,"y":64.0}"#,
            r#"{"cmd":"tap_ref","ref_id":"@e2"}"#,
            r#"{"cmd":"swipe","from":[10.0,200.0],"to":[10.0,60.0]}"#,
            r#"{"cmd":"switch_shell","shell":"vector01"}"#,
            r#"{"cmd":"audit_nav"}"#,
            r#"{"cmd":"audit_matrix","shells":["tactile","aura"],"presets":["desktop_720p"]}"#,
            r#"{"cmd":"render_png","path":"/tmp/out.png","annotate":true}"#,
        ];

        let mut host = StubHost::new();
        for line in lines {
            let cmd = parse_command_line(line).expect("parse command");
            let re_encoded = serde_json::to_string(&cmd).expect("re-encode command");
            let reparsed = parse_command_line(&re_encoded).expect("reparse command");
            assert_eq!(cmd, reparsed);

            let reply = dispatch_line(&mut host, line);
            assert!(
                !matches!(reply, AgentReply::Error { .. }),
                "failed on {line}: {reply:?}"
            );
            let encoded_reply = format_reply_line(&reply).expect("encode reply");
            assert!(!encoded_reply.contains('\n'));
        }

        assert_eq!(host.shell, UiShellId::Vector01);
        assert_eq!(host.metrics.width, 390);
        assert_eq!(host.metrics.height, 844);
        assert!(matches!(
            dispatch_line(&mut host, r#"{"cmd":"key_press","key":"not_a_real_key"}"#),
            AgentReply::Error { .. }
        ));
    }
}
