/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The interface as the agent audits it: what is on the screen, how it is reached, and pictures.

use std::collections::{HashSet, VecDeque};
#[cfg(not(target_family = "wasm"))]
use std::path::Path;

use crate::agent::{AGENT_PROTOCOL_VERSION, AgentHost, AgentReply};
use crate::contract::{SessionSnapshot, UI_ABI_VERSION, UiCommand, UiShellId};
use crate::input::{
    DirectionMatch, DisplayMetrics, FocusDelta, NavDir, UiInput, ViewportPreset,
    evaluate_focus_delta, find_next_focus,
};
use crate::inspect::{AuditMatrixRow, AuditNavReport};
use crate::runtime::SelkiesUi;

impl SelkiesUi {
    /// What is there after an action, as the agent reads it.
    fn after(
        &mut self,
        detail: Option<String>,
        focus_delta: Option<FocusDelta>,
        commands: Vec<UiCommand>,
    ) -> AgentReply {
        AgentReply::Action {
            ok: true,
            detail,
            focus_delta,
            commands,
            tree: Some(self.inspect()),
        }
    }

    /// Uses the element with the inspector's name `ref_id`.
    fn use_ref(&mut self, ref_id: &str, touch: bool) -> AgentReply {
        let Some(el) = self.last_tree().find_ref(ref_id).cloned() else {
            return AgentReply::Error {
                message: format!("no element {ref_id}"),
            };
        };
        let (x, y) = (el.rect[0] + el.rect[2] * 0.5, el.rect[1] + el.rect[3] * 0.5);
        // One that is scrolled out of sight is brought into it first, as a user would.
        let reached = self
            .scene()
            .control_at(x, y)
            .is_some_and(|item| item.node.id == el.id);
        let inputs = if !reached {
            vec![UiInput::Use { id: el.id }]
        } else if touch {
            vec![UiInput::TouchTap { x, y }]
        } else {
            let button = crate::input::MouseButton::Left;
            vec![
                UiInput::PointerMove { x, y },
                UiInput::PointerDown { x, y, button },
                UiInput::PointerUp { x, y, button },
            ]
        };
        let commands = inputs
            .iter()
            .flat_map(|input| self.handle_input(input))
            .collect();
        self.after(None, None, commands)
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
        AgentReply::Layout {
            budget: tree.layout_budget(),
            lints: tree.lints(),
            ascii: tree.ascii_grid(cols, rows),
            tree,
        }
    }

    fn snapshot(&self) -> SessionSnapshot {
        self.state.snapshot.clone()
    }

    fn resize(&mut self, metrics: DisplayMetrics) -> AgentReply {
        let _ = self.handle_input(&UiInput::Resize(metrics));
        self.after(None, None, Vec::new())
    }

    fn send_input(&mut self, input: UiInput) -> AgentReply {
        let dir = match &input {
            UiInput::KeyPress { key, .. } => key.to_nav_dir(),
            UiInput::PadPress(button) => button.to_nav_dir(),
            _ => None,
        };
        let all = self.reachable();
        let place = |ui: &Self| {
            ui.focused_id
                .as_deref()
                .and_then(|id| ui.scene().find(id))
                .map(|item| item.rect)
        };
        let from = place(self);
        let commands = self.handle_input(&input);
        let moved = dir
            .zip(from)
            .zip(place(self))
            .map(|((dir, from), to)| evaluate_focus_delta(from, to, dir, &all));
        self.after(None, moved, commands)
    }

    fn click_ref(&mut self, ref_id: &str) -> AgentReply {
        self.use_ref(ref_id, false)
    }

    fn tap_ref(&mut self, ref_id: &str) -> AgentReply {
        self.use_ref(ref_id, true)
    }

    fn switch_shell(&mut self, shell: UiShellId) -> AgentReply {
        let commands = self.handle_input(&UiInput::Resize(self.metrics));
        if self.state.switch_shell(shell) {
            self.mark_dirty();
            self.after(None, None, commands)
        } else {
            AgentReply::Error {
                message: format!("shell {shell} is not allowed"),
            }
        }
    }

    fn tick_agent(&mut self, dt_ms: u32, gpu: bool) -> AgentReply {
        let _ = self.tick(dt_ms, gpu);
        self.after(Some(format!("ticked {dt_ms} ms")), None, Vec::new())
    }

    fn settle(&mut self) -> AgentReply {
        for _ in 0..180 {
            if !self.tick(16, true) || !self.clock.is_active() {
                break;
            }
        }
        self.after(Some("settled".to_owned()), None, Vec::new())
    }

    fn audit_nav(&mut self) -> AuditNavReport {
        let _ = self.inspect();
        let candidates = self.reachable();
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
            let tree = self.last_tree().clone();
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
