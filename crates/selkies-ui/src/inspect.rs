/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Headless UI inspection tree, layout budget, ASCII grid, WCAG/layout linters, and PNG capture.
//!
//! Every [`crate::draw::Canvas`] populates an [`InspectCollector`] as a shell draws its frame,
//! producing a deterministic [`InspectTree`] with stable `@e1`, `@e2`, ... element references.
//! Automated tests and `--agent` harnesses query the tree for hit-testing, spatial-budget
//! measurement, safe-area and contrast lints, navigation audits, and annotated PNG snapshots.

#[cfg(not(target_family = "wasm"))]
use std::fs::File;
#[cfg(not(target_family = "wasm"))]
use std::io::BufWriter;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::contract::UiShellId;
#[cfg(not(target_family = "wasm"))]
use crate::draw::CpuSurface;
use crate::input::{DisplayMetrics, ViewportPreset};
use crate::theme::Color;

/// Minimum touch hit target width and height in logical pixels when `DisplayMetrics::touch` is set.
pub const MIN_TOUCH_TARGET_PX: f32 = 44.0;

/// Minimum WCAG 2.1 contrast ratio required before emitting [`LayoutLintKind::LowContrast`].
pub const MIN_CONTRAST_RATIO: f32 = 3.0;

/// High-level semantic region kind emitted by shells via [`crate::draw::Canvas::begin_region`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    /// Persistent shell bars, top ribbons, docks, or navigation chrome.
    Chrome,
    /// Primary content pane, cards, or settings list.
    Content,
    /// Elevated modal dialog, sheet, or popover.
    Modal,
    /// On-screen virtual keyboard surface.
    Osk,
    /// Transient on-screen display banner, HUD, or toast.
    Osd,
    /// Minimized idle beacon or gesture pill shown over the remote stream.
    IdleIndicator,
}

/// Semantic UI control role attached to each tagged [`InspectElement`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementRole {
    /// Clickable / activatable push button.
    Button,
    /// Boolean switch or toggle control.
    Toggle,
    /// Continuous or stepped range slider.
    Slider,
    /// Navigation tab selector.
    Tab,
    /// Selectable or informational container card.
    Card,
    /// Editable text or search field.
    Input,
    /// Compact filter, preset, or status chip.
    Chip,
    /// Selectable row inside a list or roster.
    ListItem,
    /// Compact floating beacon or gesture handle.
    Beacon,
    /// Live telemetry sparkline, ring, or meter chart.
    Chart,
    /// Non-interactive static text label.
    Label,
}

/// Single semantic UI element captured during a shell's draw pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InspectElement {
    /// Deterministic sequential handle (`"@e1"`, `"@e2"`, ...) assigned in paint order.
    pub ref_id: String,
    /// Stable shell-defined identifier (for example `"btn_record"` or `"preset_balanced"`).
    pub id: String,
    /// Semantic control role.
    pub role: ElementRole,
    /// Human-readable accessible label.
    pub label: String,
    /// Bounding rectangle `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
    /// `true` when this element currently holds keyboard or gamepad focus.
    pub focused: bool,
    /// `true` when this element can be clicked, tapped, or focused interactively.
    pub interactive: bool,
    /// `true` when clipped text overflowed this element's bounding rectangle.
    pub text_clipped: bool,
    /// Foreground ink color sampled or supplied for contrast verification.
    pub fg: Option<Color>,
    /// Backing interior fill color sampled or supplied for contrast verification.
    pub bg: Option<Color>,
    /// Enclosing semantic region active when this element was tagged, if any.
    pub region: Option<RegionKind>,
    /// Active scissor clip rectangle restricting visible hit-testing, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<[f32; 4]>,
}

/// Registered scrollable viewport bounds captured during a frame's draw pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScrollAreaInfo {
    /// Semantic scroll container identifier (`"shell"`, `"apps"`, `"files"`, `"dropdown"`).
    pub id: String,
    /// Visible clipped viewport rectangle `[x, y, w, h]` in logical pixels.
    pub viewport: [f32; 4],
    /// Total scrollable content height in logical pixels.
    pub content_height: f32,
}

impl ScrollAreaInfo {
    /// Returns the maximum non-negative vertical scroll offset for this viewport.
    #[must_use]
    pub fn max_scroll(&self) -> f32 {
        (self.content_height - self.viewport[3]).max(0.0)
    }
}

/// Semantic region rectangle captured during a shell's draw pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InspectRegion {
    /// Region classification.
    pub kind: RegionKind,
    /// Human-readable region name.
    pub label: String,
    /// Bounding rectangle `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
}

/// Spatial coverage summary across the viewport, identifying chrome density and unused dead zones.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutBudget {
    /// Percentage of viewport area covered by [`RegionKind::Chrome`] (`0.0..=100.0`).
    pub chrome_pct: f32,
    /// Percentage of viewport area covered by [`RegionKind::Content`] (`0.0..=100.0`).
    pub content_pct: f32,
    /// Percentage of viewport area covered by [`RegionKind::Modal`] (`0.0..=100.0`).
    pub modal_pct: f32,
    /// Percentage of viewport area covered by [`RegionKind::Osk`] (`0.0..=100.0`).
    pub osk_pct: f32,
    /// Percentage of viewport area not covered by any semantic region (`0.0..=100.0`).
    pub unused_pct: f32,
    /// Large contiguous uncovered rectangles `[x, y, w, h]` in logical pixels.
    pub dead_zones: Vec<[f32; 4]>,
}

/// Category of layout, accessibility, or legibility defect detected by [`InspectTree::lints`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutLintKind {
    /// A [`RegionKind::Modal`] panel extends past the viewport boundary.
    ModalCutoff,
    /// A [`RegionKind::Osk`] overlaps an input field or the currently focused control.
    OskCollision,
    /// The focused element is covered by a later-painted modal or OSK region.
    FocusOccluded,
    /// The focused element extends outside the visible viewport.
    FocusOffscreen,
    /// An interactive element is smaller than 44x44 logical pixels on a touch surface.
    SmallTouchTarget,
    /// An interactive element intrudes into a non-zero safe-area inset margin.
    InsetsCollision,
    /// Two sibling interactive elements overlap significantly.
    HitOverlap,
    /// Text drawn inside an element overflowed its clipping rectangle.
    TextClipped,
    /// Foreground ink on backing interior paint falls below WCAG 3.0 contrast.
    LowContrast,
}

/// Concrete defect reported by [`InspectTree::lints`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutLint {
    /// Classification of the detected layout defect.
    pub kind: LayoutLintKind,
    /// Associated `@eN` element reference, when the lint applies to a specific element.
    pub ref_id: Option<String>,
    /// Human-readable explanation naming coordinates or measured values.
    pub detail: String,
}

/// Single `(shell, viewport preset)` row produced by a cross-viewport matrix audit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditMatrixRow {
    /// Audited UI shell.
    pub shell: UiShellId,
    /// Audited viewport preset.
    pub preset: ViewportPreset,
    /// Logical viewport width in pixels.
    pub width: u32,
    /// Logical viewport height in pixels.
    pub height: u32,
    /// Total tagged elements in the frame.
    pub element_count: usize,
    /// Total interactive elements in the frame.
    pub interactive_count: usize,
    /// Number of layout lints detected for this combination.
    pub lint_count: usize,
    /// Detailed layout lints emitted for this combination.
    pub lints: Vec<LayoutLint>,
    /// Spatial viewport budget for this combination.
    pub budget: LayoutBudget,
}

/// Summary report produced by a keyboard and gamepad reachability audit.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuditNavReport {
    /// Count of interactive elements reached through directional navigation.
    pub reachable: usize,
    /// Total count of interactive elements present in the inspected view.
    pub total_interactive: usize,
    /// Element identifiers from which no directional move could leave.
    pub dead_ends: Vec<String>,
    /// Interactive element identifiers unreachable without pointer input.
    pub mouse_only: Vec<String>,
    /// Count of directional moves whose focus displacement contradicted the pressed direction.
    pub direction_mismatches: usize,
}

/// Recorded interior fill paint sample used to infer backing colors without outline pollution.
#[derive(Clone, Copy, Debug)]
struct PaintedFill {
    rect: [f32; 4],
    color: Color,
}

/// Recorded text draw sample used to attach clipping flags and foreground ink to elements.
#[derive(Clone, Copy, Debug)]
struct PaintedText {
    rect: [f32; 4],
    color: Color,
    clipped: bool,
}

/// Parameters describing a tagged element recorded into [`InspectCollector`].
#[derive(Clone, Copy, Debug)]
pub struct ElementSpec<'a> {
    /// Stable shell-defined identifier.
    pub id: &'a str,
    /// Semantic control role.
    pub role: ElementRole,
    /// Human-readable accessible label.
    pub label: &'a str,
    /// Bounding rectangle `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
    /// Whether the element holds focus.
    pub focused: bool,
    /// Whether the element accepts interaction.
    pub interactive: bool,
    /// Optional explicit foreground ink color.
    pub fg: Option<Color>,
    /// Optional explicit backing interior color.
    pub bg: Option<Color>,
}

/// Mutable collector embedded inside [`crate::draw::Canvas`] during a single draw pass.
#[derive(Clone, Debug)]
pub struct InspectCollector {
    metrics: DisplayMetrics,
    clear_color: Color,
    region_stack: Vec<RegionKind>,
    regions: Vec<InspectRegion>,
    scroll_areas: Vec<ScrollAreaInfo>,
    elements: Vec<InspectElement>,
    fills: Vec<PaintedFill>,
    texts: Vec<PaintedText>,
}

impl InspectCollector {
    /// Creates a new collector sized to `metrics`.
    pub fn new(metrics: DisplayMetrics) -> Self {
        Self {
            metrics,
            clear_color: Color::BLACK,
            region_stack: Vec::new(),
            regions: Vec::new(),
            scroll_areas: Vec::new(),
            elements: Vec::new(),
            fills: Vec::new(),
            texts: Vec::new(),
        }
    }

    /// Records a canvas clear fill so subsequent interior color inference starts from `color`.
    pub fn record_clear(&mut self, color: Color) {
        self.clear_color = color;
        self.fills.clear();
    }

    /// Records a filled interior rectangle for automatic background contrast inference.
    ///
    /// Outlines are intentionally never recorded here so thin borders cannot distort interior
    /// contrast measurements.
    pub fn record_fill(&mut self, rect: [f32; 4], color: Color) {
        if rect[2] > 0.0 && rect[3] > 0.0 && color.a > 0 {
            self.fills.push(PaintedFill { rect, color });
        }
    }

    /// Records a text draw and propagates its clipping status and foreground ink to the most
    /// recent enclosing element if one was already tagged.
    pub fn record_text(&mut self, rect: [f32; 4], color: Color, clipped: bool) {
        self.texts.push(PaintedText {
            rect,
            color,
            clipped,
        });
        let cx = rect[0] + rect[2] * 0.5;
        let cy = rect[1] + rect[3] * 0.5;
        if let Some(el) = self.elements.iter_mut().rev().find(|el| {
            rect_contains_point(el.rect, cx, cy) || rects_overlap_area(el.rect, rect) > 0.0
        }) {
            if clipped {
                el.text_clipped = true;
            }
            if el.fg.is_none() {
                el.fg = Some(color);
            }
        }
    }

    /// Pushes a semantic region onto the active stack and records its rectangle.
    pub fn begin_region(&mut self, kind: RegionKind, label: &str, rect: [f32; 4]) {
        self.region_stack.push(kind);
        self.regions.push(InspectRegion {
            kind,
            label: label.to_string(),
            rect,
        });
    }

    /// Pops the most recently entered semantic region.
    pub fn end_region(&mut self) {
        self.region_stack.pop();
    }

    /// Records a scrollable viewport so the runtime can route scroll/fling input and clamp bounds.
    pub fn record_scroll_area(&mut self, id: &str, viewport: [f32; 4], content_height: f32) {
        if viewport[2] <= 0.0 || viewport[3] <= 0.0 {
            return;
        }
        let h = if content_height.is_finite() {
            content_height.max(0.0)
        } else {
            0.0
        };
        if let Some(existing) = self.scroll_areas.iter_mut().find(|a| a.id == id) {
            existing.viewport = viewport;
            existing.content_height = h;
        } else {
            self.scroll_areas.push(ScrollAreaInfo {
                id: id.to_owned(),
                viewport,
                content_height: h,
            });
        }
    }

    /// Tags an element, assigns the next sequential `@eN` handle, and infers missing paint or text
    /// clipping metadata from previously recorded draws inside `rect`.
    pub fn tag_element(&mut self, spec: ElementSpec<'_>) -> String {
        self.tag_element_clipped(spec, None)
    }

    /// Tags an element with an optional active scissor `clip` rectangle.
    ///
    /// Elements scrolled completely outside `clip` are omitted so off-screen scrolled rows cannot
    /// intercept clicks through pinned headers/footers or emit spurious safe-area/overlap lints.
    pub fn tag_element_clipped(&mut self, spec: ElementSpec<'_>, clip: Option<[f32; 4]>) -> String {
        if let Some(c) = clip {
            let visible = intersect_rects_inspect(spec.rect, c);
            if visible[2] <= 1.0 || visible[3] <= 1.0 {
                return String::new();
            }
        }
        let ref_id = format!("@e{}", self.elements.len() + 1);
        let inferred_bg = spec.bg.or_else(|| self.sample_background(spec.rect));

        let mut inferred_fg = spec.fg;
        let mut text_clipped = false;
        for txt in self.texts.iter().rev() {
            let tcx = txt.rect[0] + txt.rect[2] * 0.5;
            let tcy = txt.rect[1] + txt.rect[3] * 0.5;
            if rect_contains_point(spec.rect, tcx, tcy) {
                if inferred_fg.is_none() {
                    inferred_fg = Some(txt.color);
                }
                if txt.clipped {
                    text_clipped = true;
                }
                break;
            }
        }

        let region = self.region_stack.last().copied();
        self.elements.push(InspectElement {
            ref_id: ref_id.clone(),
            id: spec.id.to_string(),
            role: spec.role,
            label: spec.label.to_string(),
            rect: spec.rect,
            focused: spec.focused,
            interactive: spec.interactive,
            text_clipped,
            fg: inferred_fg,
            bg: inferred_bg,
            region,
            clip,
        });
        ref_id
    }

    /// Composites interior fills covering the center of `rect` over the clear color.
    fn sample_background(&self, rect: [f32; 4]) -> Option<Color> {
        let cx = rect[0] + rect[2] * 0.5;
        let cy = rect[1] + rect[3] * 0.5;
        let mut acc = self.clear_color;
        let mut hit = false;
        for fill in &self.fills {
            if rect_contains_point(fill.rect, cx, cy) {
                acc = fill.color.blend_over(acc);
                hit = true;
            }
        }
        if hit { Some(acc) } else { None }
    }

    /// Consumes the collector and produces an immutable [`InspectTree`].
    pub fn into_tree(self) -> InspectTree {
        InspectTree {
            viewport: [self.metrics.width as f32, self.metrics.height as f32],
            insets: self.metrics.insets,
            touch: self.metrics.touch,
            elements: self.elements,
            regions: self.regions,
            scroll_areas: self.scroll_areas,
        }
    }

    /// Clones the current state into an [`InspectTree`] without consuming the collector.
    pub fn snapshot_tree(&self) -> InspectTree {
        InspectTree {
            viewport: [self.metrics.width as f32, self.metrics.height as f32],
            insets: self.metrics.insets,
            touch: self.metrics.touch,
            elements: self.elements.clone(),
            regions: self.regions.clone(),
            scroll_areas: self.scroll_areas.clone(),
        }
    }
}

/// Complete, serializable inspection snapshot emitted by one UI frame.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InspectTree {
    /// Viewport dimensions `[width, height]` in logical pixels.
    pub viewport: [f32; 2],
    /// Safe-area insets `[top, right, bottom, left]` in logical pixels.
    pub insets: [f32; 4],
    /// `true` when coarse touch interaction constraints apply.
    pub touch: bool,
    /// Ordered list of tagged elements in paint order.
    pub elements: Vec<InspectElement>,
    /// Ordered list of semantic regions in paint order.
    pub regions: Vec<InspectRegion>,
    /// Registered scrollable viewports and their measured content heights.
    #[serde(default)]
    pub scroll_areas: Vec<ScrollAreaInfo>,
}

impl InspectTree {
    /// Returns the topmost interactive element covering `(x, y)`, searching in reverse paint order
    /// and honoring any active scroll clip rectangle.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&InspectElement> {
        self.elements.iter().rev().find(|el| {
            el.interactive
                && rect_contains_point(el.rect, x, y)
                && el.clip.is_none_or(|c| rect_contains_point(c, x, y))
        })
    }

    /// Returns the topmost element (interactive or static) covering `(x, y)` within its clip rect.
    pub fn hit_test_any(&self, x: f32, y: f32) -> Option<&InspectElement> {
        self.elements.iter().rev().find(|el| {
            rect_contains_point(el.rect, x, y)
                && el.clip.is_none_or(|c| rect_contains_point(c, x, y))
        })
    }

    /// Looks up a registered scrollable viewport by identifier (for example `"shell"` or `"apps"`).
    pub fn scroll_area(&self, id: &str) -> Option<&ScrollAreaInfo> {
        self.scroll_areas.iter().find(|a| a.id == id)
    }

    /// Looks up an element by its deterministic `@eN` reference string.
    pub fn find_ref(&self, ref_id: &str) -> Option<&InspectElement> {
        self.elements.iter().find(|el| el.ref_id == ref_id)
    }

    /// Looks up an element by its shell-defined semantic `id`.
    pub fn find_id(&self, id: &str) -> Option<&InspectElement> {
        self.elements.iter().find(|el| el.id == id)
    }

    /// Returns the currently focused element, if any.
    pub fn focused(&self) -> Option<&InspectElement> {
        self.elements.iter().find(|el| el.focused)
    }

    /// Computes non-double-counted region coverage percentages and major uncovered dead zones.
    pub fn layout_budget(&self) -> LayoutBudget {
        let vw = self.viewport[0];
        let vh = self.viewport[1];
        if vw <= 0.0 || vh <= 0.0 {
            return LayoutBudget::default();
        }

        const GRID_W: usize = 64;
        const GRID_H: usize = 36;
        let total_cells = GRID_W * GRID_H;
        let cell_w = vw / (GRID_W as f32);
        let cell_h = vh / (GRID_H as f32);

        let mut grid: Vec<Option<RegionKind>> = vec![None; total_cells];
        for gy in 0..GRID_H {
            let cy = (gy as f32 + 0.5) * cell_h;
            for gx in 0..GRID_W {
                let cx = (gx as f32 + 0.5) * cell_w;
                let mut kind = None;
                for region in &self.regions {
                    if rect_contains_point(region.rect, cx, cy) {
                        kind = Some(region.kind);
                    }
                }
                grid[gy * GRID_W + gx] = kind;
            }
        }

        let mut chrome = 0_usize;
        let mut content = 0_usize;
        let mut modal = 0_usize;
        let mut osk = 0_usize;
        let mut unused = 0_usize;

        for cell in &grid {
            match cell {
                Some(RegionKind::Chrome) => chrome += 1,
                Some(RegionKind::Content) => content += 1,
                Some(RegionKind::Modal) => modal += 1,
                Some(RegionKind::Osk) => osk += 1,
                Some(RegionKind::Osd | RegionKind::IdleIndicator) => {}
                None => unused += 1,
            }
        }

        let pct = |count: usize| -> f32 { (count as f32) * 100.0 / (total_cells as f32) };

        // Extract contiguous empty rectangles representing major uncovered dead zones.
        let mut visited = vec![false; total_cells];
        let mut dead_zones = Vec::new();
        let min_zone_cells = (total_cells / 20).max(4);

        for gy in 0..GRID_H {
            for gx in 0..GRID_W {
                let idx = gy * GRID_W + gx;
                if grid[idx].is_some() || visited[idx] {
                    continue;
                }
                // Greedily expand maximal empty rectangle from (gx, gy).
                let mut max_x = gx;
                while max_x < GRID_W
                    && grid[gy * GRID_W + max_x].is_none()
                    && !visited[gy * GRID_W + max_x]
                {
                    max_x += 1;
                }
                let mut max_y = gy + 1;
                'rows: while max_y < GRID_H {
                    for x in gx..max_x {
                        if grid[max_y * GRID_W + x].is_some() || visited[max_y * GRID_W + x] {
                            break 'rows;
                        }
                    }
                    max_y += 1;
                }
                for y in gy..max_y {
                    for x in gx..max_x {
                        visited[y * GRID_W + x] = true;
                    }
                }
                let area_cells = (max_x - gx) * (max_y - gy);
                if area_cells >= min_zone_cells {
                    dead_zones.push([
                        (gx as f32) * cell_w,
                        (gy as f32) * cell_h,
                        ((max_x - gx) as f32) * cell_w,
                        ((max_y - gy) as f32) * cell_h,
                    ]);
                }
            }
        }

        LayoutBudget {
            chrome_pct: pct(chrome),
            content_pct: pct(content),
            modal_pct: pct(modal),
            osk_pct: pct(osk),
            unused_pct: pct(unused),
            dead_zones,
        }
    }

    /// Renders a fixed-width ASCII spatial layout map (`#` safe insets, `.` empty space, `@eN`
    /// elements, and `*@eN*` for the focused element).
    pub fn ascii_grid(&self, cols: usize, rows: usize) -> String {
        let cols = cols.max(16);
        let rows = rows.max(4);
        let vw = self.viewport[0].max(1.0);
        let vh = self.viewport[1].max(1.0);

        let mut grid = vec![vec!['.'; cols]; rows];

        // Mark safe-area inset zones with '#'.
        let [top, right, bottom, left] = self.insets;
        for (ry, row) in grid.iter_mut().enumerate() {
            let py = ((ry as f32) + 0.5) * vh / (rows as f32);
            for (cx, ch) in row.iter_mut().enumerate() {
                let px = ((cx as f32) + 0.5) * vw / (cols as f32);
                if px < left || px > (vw - right) || py < top || py > (vh - bottom) {
                    *ch = '#';
                }
            }
        }

        // Stamp each element token at its projected center row/column.
        for el in &self.elements {
            if el.rect[2] <= 0.0 || el.rect[3] <= 0.0 {
                continue;
            }
            let tag = if el.focused {
                format!("*{}*", el.ref_id)
            } else {
                el.ref_id.clone()
            };
            let cx = el.rect[0] + el.rect[2] * 0.5;
            let cy = el.rect[1] + el.rect[3] * 0.5;
            let row_idx = ((cy / vh) * (rows as f32))
                .floor()
                .clamp(0.0, (rows - 1) as f32) as usize;
            let center_col = ((cx / vw) * (cols as f32))
                .floor()
                .clamp(0.0, (cols - 1) as f32) as usize;
            let tag_len = tag.chars().count();
            let start_col = center_col
                .saturating_sub(tag_len / 2)
                .min(cols.saturating_sub(tag_len));

            for (offset, ch) in tag.chars().enumerate() {
                if start_col + offset < cols {
                    grid[row_idx][start_col + offset] = ch;
                }
            }
        }

        let mut out = String::with_capacity((cols + 1) * rows);
        for (idx, row) in grid.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            for &ch in row {
                out.push(ch);
            }
        }
        out
    }

    /// Runs all nine automated layout, safe-area, focus, touch-target, clipping, and WCAG contrast
    /// linters against this frame.
    pub fn lints(&self) -> Vec<LayoutLint> {
        let mut out = Vec::new();
        let vw = self.viewport[0];
        let vh = self.viewport[1];
        let [top_in, right_in, bottom_in, left_in] = self.insets;
        let has_insets = top_in > 0.0 || right_in > 0.0 || bottom_in > 0.0 || left_in > 0.0;

        // 1. ModalCutoff: modal region extends outside viewport bounds.
        for region in &self.regions {
            if region.kind == RegionKind::Modal && !rect_inside_viewport(region.rect, vw, vh) {
                out.push(LayoutLint {
                    kind: LayoutLintKind::ModalCutoff,
                    ref_id: None,
                    detail: format!(
                        "modal '{}' rect {:?} exceeds viewport {}x{}",
                        region.label, region.rect, vw, vh
                    ),
                });
            }
        }

        // 2. OskCollision & 3. FocusOccluded & 4. FocusOffscreen & 5. SmallTouchTarget
        //    & 6. InsetsCollision & 8. TextClipped & 9. LowContrast.
        let osk_regions: Vec<&InspectRegion> = self
            .regions
            .iter()
            .filter(|r| r.kind == RegionKind::Osk)
            .collect();
        let modal_regions: Vec<&InspectRegion> = self
            .regions
            .iter()
            .filter(|r| r.kind == RegionKind::Modal)
            .collect();

        for el in &self.elements {
            if el.focused {
                let vis = el
                    .clip
                    .map_or(el.rect, |c| intersect_rects_inspect(el.rect, c));
                if !rect_inside_viewport(vis, vw, vh) {
                    out.push(LayoutLint {
                        kind: LayoutLintKind::FocusOffscreen,
                        ref_id: Some(el.ref_id.clone()),
                        detail: format!(
                            "focused '{}' ({}) rect {:?} extends outside viewport {}x{}",
                            el.id, el.ref_id, vis, vw, vh
                        ),
                    });
                }

                // FocusOccluded when a modal or OSK covers a focused element outside that layer.
                for modal in &modal_regions {
                    if el.region != Some(RegionKind::Modal)
                        && rects_overlap_area(vis, modal.rect) > 1.0
                    {
                        out.push(LayoutLint {
                            kind: LayoutLintKind::FocusOccluded,
                            ref_id: Some(el.ref_id.clone()),
                            detail: format!(
                                "focused '{}' ({}) is occluded by modal '{}'",
                                el.id, el.ref_id, modal.label
                            ),
                        });
                    }
                }
                for osk in &osk_regions {
                    if el.region != Some(RegionKind::Osk) && rects_overlap_area(vis, osk.rect) > 1.0
                    {
                        out.push(LayoutLint {
                            kind: LayoutLintKind::FocusOccluded,
                            ref_id: Some(el.ref_id.clone()),
                            detail: format!(
                                "focused '{}' ({}) is occluded by OSK '{}'",
                                el.id, el.ref_id, osk.label
                            ),
                        });
                    }
                }
            }

            if (el.role == ElementRole::Input || el.focused) && el.region != Some(RegionKind::Osk) {
                for osk in &osk_regions {
                    if rects_overlap_area(el.rect, osk.rect) > 1.0 {
                        out.push(LayoutLint {
                            kind: LayoutLintKind::OskCollision,
                            ref_id: Some(el.ref_id.clone()),
                            detail: format!(
                                "element '{}' ({}) collides with OSK '{}'",
                                el.id, el.ref_id, osk.label
                            ),
                        });
                    }
                }
            }

            if self.touch
                && el.interactive
                && (el.rect[2] < MIN_TOUCH_TARGET_PX - 0.5
                    || el.rect[3] < MIN_TOUCH_TARGET_PX - 0.5)
            {
                out.push(LayoutLint {
                    kind: LayoutLintKind::SmallTouchTarget,
                    ref_id: Some(el.ref_id.clone()),
                    detail: format!(
                        "touch target '{}' ({}) is {:.1}x{:.1} px (< {:.0} px)",
                        el.id, el.ref_id, el.rect[2], el.rect[3], MIN_TOUCH_TARGET_PX
                    ),
                });
            }

            if has_insets && el.interactive {
                let vis = el
                    .clip
                    .map_or(el.rect, |c| intersect_rects_inspect(el.rect, c));
                let intrudes = vis[0] < left_in - 0.5
                    || vis[1] < top_in - 0.5
                    || (vis[0] + vis[2]) > (vw - right_in) + 0.5
                    || (vis[1] + vis[3]) > (vh - bottom_in) + 0.5;
                if intrudes {
                    out.push(LayoutLint {
                        kind: LayoutLintKind::InsetsCollision,
                        ref_id: Some(el.ref_id.clone()),
                        detail: format!(
                            "element '{}' ({}) rect {:?} intrudes into safe insets {:?}",
                            el.id, el.ref_id, vis, self.insets
                        ),
                    });
                }
            }

            if el.text_clipped {
                out.push(LayoutLint {
                    kind: LayoutLintKind::TextClipped,
                    ref_id: Some(el.ref_id.clone()),
                    detail: format!(
                        "text inside '{}' ({}) overflowed its rect",
                        el.id, el.ref_id
                    ),
                });
            }

            if let (Some(fg), Some(bg)) = (el.fg, el.bg) {
                let ratio = fg.contrast_ratio(bg);
                if ratio < MIN_CONTRAST_RATIO {
                    out.push(LayoutLint {
                        kind: LayoutLintKind::LowContrast,
                        ref_id: Some(el.ref_id.clone()),
                        detail: format!(
                            "element '{}' ({}) contrast {:.2} < {:.1}",
                            el.id, el.ref_id, ratio, MIN_CONTRAST_RATIO
                        ),
                    });
                }
            }
        }

        // 7. HitOverlap: check interactive sibling elements in the same region.
        let interactive: Vec<&InspectElement> =
            self.elements.iter().filter(|el| el.interactive).collect();
        for i in 0..interactive.len() {
            for j in (i + 1)..interactive.len() {
                let a = interactive[i];
                let b = interactive[j];
                if a.region != b.region {
                    continue;
                }
                let ra = a
                    .clip
                    .map_or(a.rect, |c| intersect_rects_inspect(a.rect, c));
                let rb = b
                    .clip
                    .map_or(b.rect, |c| intersect_rects_inspect(b.rect, c));
                if rect_contains_rect(ra, rb) || rect_contains_rect(rb, ra) {
                    continue;
                }
                let overlap = rects_overlap_area(ra, rb);
                let min_area = (ra[2] * ra[3]).min(rb[2] * rb[3]);
                if overlap > 4.0 && min_area > 0.0 && (overlap / min_area) > 0.10 {
                    out.push(LayoutLint {
                        kind: LayoutLintKind::HitOverlap,
                        ref_id: Some(b.ref_id.clone()),
                        detail: format!(
                            "interactive '{}' ({}) overlaps '{}' ({}) by {:.1} px^2",
                            b.id, b.ref_id, a.id, a.ref_id, overlap
                        ),
                    });
                }
            }
        }

        out
    }
}

/// Writes `surface` as an RGBA8 PNG file to `path` on native targets.
///
/// When `annotate` is `true` and `tree` is supplied, renders safe-area inset shading, color-coded
/// element hitboxes (green for focus, magenta-red for linted elements, cyan for interactive
/// controls), and `@eN` reference badges onto a cloned working copy before encoding.
#[cfg(not(target_family = "wasm"))]
pub fn render_png(
    surface: &CpuSurface,
    tree: Option<&InspectTree>,
    annotate: bool,
    path: &Path,
) -> Result<(), String> {
    if surface.width == 0 || surface.height == 0 {
        return Err("cannot write PNG for an empty 0x0 surface".to_string());
    }

    let mut working;
    let output_surface = if annotate {
        if let Some(tree) = tree {
            working = surface.clone();
            draw_annotations(&mut working, tree);
            &working
        } else {
            surface
        }
    } else {
        surface
    };

    let file = File::create(path)
        .map_err(|err| format!("failed to create PNG file '{}': {err}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, output_surface.width, output_surface.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder
        .write_header()
        .map_err(|err| format!("failed to write PNG header: {err}"))?;
    png_writer
        .write_image_data(&output_surface.pixels)
        .map_err(|err| format!("failed to write PNG image data: {err}"))?;
    png_writer
        .finish()
        .map_err(|err| format!("failed to finalize PNG stream: {err}"))?;
    Ok(())
}

/// Draws hitbox outlines, focus markers, safe-area inset bands, and lint highlights onto `surface`.
#[cfg(not(target_family = "wasm"))]
fn draw_annotations(surface: &mut CpuSurface, tree: &InspectTree) {
    let vw = surface.width as f32;
    let vh = surface.height as f32;
    let [top, right, bottom, left] = tree.insets;
    let inset_tint = Color::rgba(244, 63, 94, 56);

    if top > 0.0 {
        surface.fill_rect([0.0, 0.0, vw, top], inset_tint, None);
    }
    if bottom > 0.0 {
        surface.fill_rect([0.0, (vh - bottom).max(0.0), vw, bottom], inset_tint, None);
    }
    if left > 0.0 {
        surface.fill_rect([0.0, 0.0, left, vh], inset_tint, None);
    }
    if right > 0.0 {
        surface.fill_rect([(vw - right).max(0.0), 0.0, right, vh], inset_tint, None);
    }

    let lints = tree.lints();
    for el in &tree.elements {
        let has_lint = lints
            .iter()
            .any(|lint| lint.ref_id.as_deref() == Some(el.ref_id.as_str()));
        let stroke = if has_lint {
            Color::rgb(255, 64, 129)
        } else if el.focused {
            Color::rgb(52, 211, 153)
        } else if el.interactive {
            Color::rgb(0, 229, 255)
        } else {
            Color::rgba(180, 190, 210, 140)
        };
        let width = if el.focused || has_lint { 2.0 } else { 1.0 };
        surface.outline(el.rect, 2.0, width, stroke, None);

        let badge_w = (el.ref_id.len() as f32) * 6.5 + 6.0;
        let badge_rect = [
            el.rect[0].clamp(0.0, (vw - badge_w).max(0.0)),
            el.rect[1].clamp(0.0, (vh - 14.0).max(0.0)),
            badge_w,
            13.0,
        ];
        surface.fill_rect(badge_rect, Color::rgba(10, 14, 22, 220), None);
        surface.draw_text(
            [badge_rect[0] + 3.0, badge_rect[1] + 2.0],
            9.0,
            stroke,
            &el.ref_id,
            None,
        );
    }
}

/// Returns the intersection rectangle `[x, y, w, h]` of `a` and `b` (zero size when disjoint).
fn intersect_rects_inspect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Returns `true` when `(x, y)` lies inside `[rx, ry, rw, rh]`.
fn rect_contains_point(rect: [f32; 4], x: f32, y: f32) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && x >= rect[0]
        && x <= rect[0] + rect[2]
        && y >= rect[1]
        && y <= rect[1] + rect[3]
}

/// Returns `true` when `outer` completely contains `inner`.
fn rect_contains_rect(outer: [f32; 4], inner: [f32; 4]) -> bool {
    inner[0] >= outer[0] - 0.5
        && inner[1] >= outer[1] - 0.5
        && (inner[0] + inner[2]) <= (outer[0] + outer[2]) + 0.5
        && (inner[1] + inner[3]) <= (outer[1] + outer[3]) + 0.5
}

/// Returns `true` when `rect` lies completely within `[0, 0, vw, vh]`.
fn rect_inside_viewport(rect: [f32; 4], vw: f32, vh: f32) -> bool {
    rect[0] >= -0.5
        && rect[1] >= -0.5
        && (rect[0] + rect[2]) <= vw + 0.5
        && (rect[1] + rect[3]) <= vh + 0.5
}

/// Computes the intersection area in square logical pixels between two rectangles.
fn rects_overlap_area(a: [f32; 4], b: [f32; 4]) -> f32 {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    let w = (x1 - x0).max(0.0);
    let h = (y1 - y0).max(0.0);
    w * h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{Canvas, TextAlign};

    #[test]
    fn inspector_assigns_refs_hit_tests_and_renders_ascii_grid() {
        let metrics = DisplayMetrics::preset(ViewportPreset::MobilePortrait);
        let mut canvas = Canvas::new_inspect(metrics);
        canvas.clear(Color::hex(0x121011));
        canvas.begin_region(RegionKind::Chrome, "top_bar", [0.0, 48.0, 390.0, 56.0]);
        let r1 = canvas.tag_element(
            "btn_menu",
            ElementRole::Button,
            "Menu",
            [12.0, 52.0, 48.0, 48.0],
            true,
            true,
            Some(Color::WHITE),
            Some(Color::hex(0x241f22)),
        );
        let r2 = canvas.tag_element(
            "btn_close",
            ElementRole::Button,
            "Close",
            [330.0, 52.0, 48.0, 48.0],
            false,
            true,
            Some(Color::WHITE),
            Some(Color::hex(0x241f22)),
        );
        canvas.end_region();

        assert_eq!(r1, "@e1");
        assert_eq!(r2, "@e2");

        let tree = canvas.into_inspect_tree();
        assert_eq!(
            tree.find_ref("@e1").map(|e| e.id.as_str()),
            Some("btn_menu")
        );
        assert_eq!(
            tree.find_id("btn_close").map(|e| e.ref_id.as_str()),
            Some("@e2")
        );
        assert_eq!(
            tree.hit_test(24.0, 70.0).map(|e| e.ref_id.as_str()),
            Some("@e1")
        );
        assert!(
            tree.lints().is_empty(),
            "expected clean frame, got {:?}",
            tree.lints()
        );

        let grid = tree.ascii_grid(40, 12);
        assert!(
            grid.contains('#'),
            "expected safe-area inset markers:\n{grid}"
        );
        assert!(grid.contains("*@e1*"), "expected focused marker:\n{grid}");
        assert!(
            grid.contains("@e2"),
            "expected second element marker:\n{grid}"
        );
    }

    #[test]
    fn inspector_detects_all_nine_layout_lint_kinds() {
        let metrics = DisplayMetrics::preset(ViewportPreset::MobilePortrait);
        let mut canvas = Canvas::new_inspect(metrics);
        canvas.clear(Color::hex(0x101010));

        // Content region with focused element occluded by a later modal and OSK, small touch target,
        // safe-area inset intrusion, low contrast, text clip, and sibling overlap.
        canvas.begin_region(RegionKind::Content, "main", [0.0, 48.0, 390.0, 762.0]);
        canvas.tag_element(
            "focused_offscreen",
            ElementRole::Input,
            "Search",
            [-20.0, 10.0, 200.0, 30.0],
            true,
            true,
            Some(Color::rgb(60, 60, 60)),
            Some(Color::rgb(50, 50, 50)),
        );
        let clipped = canvas.text_clipped(
            [-20.0, 10.0, 24.0, 14.0],
            14.0,
            Color::rgb(60, 60, 60),
            TextAlign::Left,
            "This label is far too long to fit",
        );
        assert!(clipped);

        canvas.tag_element(
            "overlap_a",
            ElementRole::Button,
            "A",
            [100.0, 200.0, 80.0, 48.0],
            false,
            true,
            Some(Color::WHITE),
            Some(Color::BLACK),
        );
        canvas.tag_element(
            "overlap_b",
            ElementRole::Button,
            "B",
            [130.0, 200.0, 80.0, 48.0],
            false,
            true,
            Some(Color::WHITE),
            Some(Color::BLACK),
        );
        canvas.end_region();

        canvas.begin_region(RegionKind::Modal, "cutoff_modal", [0.0, 0.0, 450.0, 300.0]);
        canvas.end_region();

        canvas.begin_region(RegionKind::Osk, "keyboard", [0.0, 0.0, 390.0, 200.0]);
        canvas.end_region();

        let tree = canvas.into_inspect_tree();
        let lints = tree.lints();
        let has = |kind: LayoutLintKind| lints.iter().any(|l| l.kind == kind);

        assert!(
            has(LayoutLintKind::ModalCutoff),
            "missing ModalCutoff in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::OskCollision),
            "missing OskCollision in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::FocusOccluded),
            "missing FocusOccluded in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::FocusOffscreen),
            "missing FocusOffscreen in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::SmallTouchTarget),
            "missing SmallTouchTarget in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::InsetsCollision),
            "missing InsetsCollision in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::HitOverlap),
            "missing HitOverlap in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::TextClipped),
            "missing TextClipped in {lints:?}"
        );
        assert!(
            has(LayoutLintKind::LowContrast),
            "missing LowContrast in {lints:?}"
        );
    }

    #[test]
    fn outline_returns_early_in_inspect_and_does_not_confuse_low_contrast() {
        let metrics = DisplayMetrics::preset(ViewportPreset::Desktop720p);
        let mut canvas = Canvas::new_inspect(metrics);
        canvas.clear(Color::hex(0x0a0c10));
        canvas.fill_rect([40.0, 40.0, 180.0, 48.0], Color::hex(0x161c26));
        // Bright white outline must not overwrite interior fill sampling for dark-on-light check.
        canvas.outline([40.0, 40.0, 180.0, 48.0], 8.0, 2.0, Color::WHITE);
        canvas.tag_element(
            "btn_primary",
            ElementRole::Button,
            "Connect",
            [40.0, 40.0, 180.0, 48.0],
            false,
            true,
            Some(Color::WHITE),
            None,
        );

        let tree = canvas.into_inspect_tree();
        let el = tree.find_id("btn_primary").expect("tagged element");
        assert_eq!(el.bg, Some(Color::hex(0x161c26)));
        assert!(
            tree.lints().is_empty(),
            "unexpected lints: {:?}",
            tree.lints()
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn render_png_writes_valid_png_signature_with_and_without_annotations() {
        let metrics = DisplayMetrics {
            width: 160,
            height: 90,
            scale: 1.0,
            insets: [8.0, 0.0, 8.0, 0.0],
            touch: false,
            dark_mode: true,
        };
        let mut canvas = Canvas::new_cpu(metrics);
        canvas.clear(Color::hex(0x121011));
        canvas.rounded_rect([16.0, 20.0, 128.0, 44.0], 8.0, Color::hex(0x241f22));
        canvas.text([28.0, 34.0], 14.0, Color::hex(0xfaf4f6), "SELKIES");
        canvas.tag_element(
            "card",
            ElementRole::Card,
            "Selkies",
            [16.0, 20.0, 128.0, 44.0],
            true,
            true,
            Some(Color::hex(0xfaf4f6)),
            Some(Color::hex(0x241f22)),
        );

        let (_, surface, tree) = canvas.finish();
        let surface = surface.expect("cpu surface");
        let path = std::env::temp_dir().join("selkies_ui_inspect_test.png");
        render_png(&surface, Some(&tree), true, &path).expect("write annotated png");
        let bytes = std::fs::read(&path).expect("read written png");
        assert!(bytes.len() > 32);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let _ = std::fs::remove_file(&path);
    }
}
