/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Unified UI input events, viewport metrics presets, and 4-way geometric spatial navigation.
//!
//! Every Selkies shell consumes the same platform-agnostic [`UiInput`] stream regardless of
//! whether events originate from DOM listeners in WebAssembly, `winit` on desktop, or mobile
//! touch and gamepad hooks. [`find_next_focus`] provides deterministic geometric 4-way navigation
//! across interactive elements so keyboard and gamepad navigation work identically across shells.

use serde::{Deserialize, Serialize};

/// Logical keyboard key code normalized across web and native hosts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    /// Upward directional arrow key.
    ArrowUp,
    /// Downward directional arrow key.
    ArrowDown,
    /// Leftward directional arrow key.
    ArrowLeft,
    /// Rightward directional arrow key.
    ArrowRight,
    /// Primary activation / Enter key.
    Enter,
    /// Cancel / Escape key.
    Escape,
    /// Forward/backward focus cycle key.
    Tab,
    /// Space bar.
    Space,
    /// Backward delete key.
    Backspace,
    /// Forward delete key.
    Delete,
    /// Home navigation key.
    Home,
    /// End navigation key.
    End,
    /// Page up key.
    PageUp,
    /// Page down key.
    PageDown,
    /// Function key F1.
    F1,
    /// Function key F2.
    F2,
    /// Function key F3.
    F3,
    /// Function key F4.
    F4,
    /// Function key F5.
    F5,
    /// Function key F6.
    F6,
    /// Function key F7.
    F7,
    /// Function key F8.
    F8,
    /// Function key F9.
    F9,
    /// Function key F10.
    F10,
    /// Function key F11.
    F11,
    /// Function key F12.
    F12,
    /// Forward slash (`/`) key, commonly bound to quick search.
    Slash,
    /// Backquote / grave accent (`` ` ``) key, commonly bound to telemetry overlay toggles.
    Backquote,
    /// Printable character key.
    Char(char),
}

impl KeyCode {
    /// Parses a key name (such as `"Enter"`, `"ArrowUp"`, `"F1"`, `"Slash"`, or `"a"`) into a
    /// [`KeyCode`].
    pub fn parse(name: &str) -> Option<Self> {
        let trimmed = name.trim();
        if trimmed.eq_ignore_ascii_case("arrowup") || trimmed.eq_ignore_ascii_case("up") {
            Some(Self::ArrowUp)
        } else if trimmed.eq_ignore_ascii_case("arrowdown") || trimmed.eq_ignore_ascii_case("down")
        {
            Some(Self::ArrowDown)
        } else if trimmed.eq_ignore_ascii_case("arrowleft") || trimmed.eq_ignore_ascii_case("left")
        {
            Some(Self::ArrowLeft)
        } else if trimmed.eq_ignore_ascii_case("arrowright")
            || trimmed.eq_ignore_ascii_case("right")
        {
            Some(Self::ArrowRight)
        } else if trimmed.eq_ignore_ascii_case("enter") || trimmed.eq_ignore_ascii_case("return") {
            Some(Self::Enter)
        } else if trimmed.eq_ignore_ascii_case("escape") || trimmed.eq_ignore_ascii_case("esc") {
            Some(Self::Escape)
        } else if trimmed.eq_ignore_ascii_case("tab") {
            Some(Self::Tab)
        } else if trimmed.eq_ignore_ascii_case("space") || trimmed == " " {
            Some(Self::Space)
        } else if trimmed.eq_ignore_ascii_case("backspace") {
            Some(Self::Backspace)
        } else if trimmed.eq_ignore_ascii_case("delete") || trimmed.eq_ignore_ascii_case("del") {
            Some(Self::Delete)
        } else if trimmed.eq_ignore_ascii_case("home") {
            Some(Self::Home)
        } else if trimmed.eq_ignore_ascii_case("end") {
            Some(Self::End)
        } else if trimmed.eq_ignore_ascii_case("pageup") {
            Some(Self::PageUp)
        } else if trimmed.eq_ignore_ascii_case("pagedown") {
            Some(Self::PageDown)
        } else if trimmed.eq_ignore_ascii_case("f1") {
            Some(Self::F1)
        } else if trimmed.eq_ignore_ascii_case("f2") {
            Some(Self::F2)
        } else if trimmed.eq_ignore_ascii_case("f3") {
            Some(Self::F3)
        } else if trimmed.eq_ignore_ascii_case("f4") {
            Some(Self::F4)
        } else if trimmed.eq_ignore_ascii_case("f5") {
            Some(Self::F5)
        } else if trimmed.eq_ignore_ascii_case("f6") {
            Some(Self::F6)
        } else if trimmed.eq_ignore_ascii_case("f7") {
            Some(Self::F7)
        } else if trimmed.eq_ignore_ascii_case("f8") {
            Some(Self::F8)
        } else if trimmed.eq_ignore_ascii_case("f9") {
            Some(Self::F9)
        } else if trimmed.eq_ignore_ascii_case("f10") {
            Some(Self::F10)
        } else if trimmed.eq_ignore_ascii_case("f11") {
            Some(Self::F11)
        } else if trimmed.eq_ignore_ascii_case("f12") {
            Some(Self::F12)
        } else if trimmed.eq_ignore_ascii_case("slash") || trimmed == "/" {
            Some(Self::Slash)
        } else if trimmed.eq_ignore_ascii_case("backquote") || trimmed == "`" {
            Some(Self::Backquote)
        } else {
            let mut chars = trimmed.chars();
            let ch = chars.next()?;
            if chars.next().is_none() {
                Some(Self::Char(ch))
            } else {
                None
            }
        }
    }

    /// Maps arrow keys to a 4-way [`NavDir`].
    pub const fn to_nav_dir(self) -> Option<NavDir> {
        match self {
            Self::ArrowUp => Some(NavDir::Up),
            Self::ArrowDown => Some(NavDir::Down),
            Self::ArrowLeft => Some(NavDir::Left),
            Self::ArrowRight => Some(NavDir::Right),
            _ => None,
        }
    }
}

/// Active keyboard modifier bitset.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Modifiers {
    /// Control modifier held.
    #[serde(default)]
    pub ctrl: bool,
    /// Shift modifier held.
    #[serde(default)]
    pub shift: bool,
    /// Alt / Option modifier held.
    #[serde(default)]
    pub alt: bool,
    /// Meta / Command / Super modifier held.
    #[serde(default)]
    pub meta: bool,
}

impl Modifiers {
    /// No modifiers held.
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
        meta: false,
    };

    /// Returns `true` when no modifier keys are held.
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.shift && !self.alt && !self.meta
    }
}

/// Mouse or pointer button identifier.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// Primary (left) mouse button.
    #[default]
    Left,
    /// Secondary (right) mouse button.
    Right,
    /// Middle / scroll-wheel click button.
    Middle,
}

/// Standard console gamepad button identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PadButton {
    /// D-pad up.
    Up,
    /// D-pad down.
    Down,
    /// D-pad left.
    Left,
    /// D-pad right.
    Right,
    /// Bottom face button (A / Cross).
    South,
    /// Right face button (B / Circle).
    East,
    /// Left face button (X / Square).
    West,
    /// Top face button (Y / Triangle).
    North,
    /// Left shoulder bumper.
    L1,
    /// Right shoulder bumper.
    R1,
    /// Left analog trigger digital press.
    L2,
    /// Right analog trigger digital press.
    R2,
    /// Start / Menu button.
    Start,
    /// Select / View / Back button.
    Select,
    /// Center Guide / Home chord button.
    Guide,
}

impl PadButton {
    /// Maps directional pad buttons to a 4-way [`NavDir`].
    pub const fn to_nav_dir(self) -> Option<NavDir> {
        match self {
            Self::Up => Some(NavDir::Up),
            Self::Down => Some(NavDir::Down),
            Self::Left => Some(NavDir::Left),
            Self::Right => Some(NavDir::Right),
            _ => None,
        }
    }
}

/// High-level input modality that produced the most recent user interaction.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    /// Mouse or trackpad pointer.
    #[default]
    Mouse,
    /// Hardware or on-screen keyboard.
    Keyboard,
    /// Direct touchscreen gesture.
    Touch,
    /// Game controller / handheld D-pad and buttons.
    Gamepad,
}

/// Standard device and viewport presets used by responsive layout tests and headless audits.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum ViewportPreset {
    /// 1920x1080 desktop display.
    #[default]
    #[serde(rename = "desktop_1080p", alias = "desktop1080p")]
    Desktop1080p,
    /// 1280x720 desktop or laptop display.
    #[serde(rename = "desktop_720p", alias = "desktop720p")]
    Desktop720p,
    /// 1024x768 touch tablet display.
    #[serde(rename = "tablet_1024", alias = "tablet1024")]
    Tablet1024,
    /// 1280x800 handheld console display (Steam Deck / ROG Ally class).
    #[serde(rename = "handheld_800p", alias = "handheld800p")]
    Handheld800p,
    /// 390x844 portrait phone display with notch and home-indicator safe insets.
    #[serde(rename = "mobile_portrait")]
    MobilePortrait,
    /// 844x390 landscape phone display with horizontal cutout and bottom safe insets.
    #[serde(rename = "mobile_landscape")]
    MobileLandscape,
}

impl ViewportPreset {
    /// Every standard viewport preset in canonical audit-matrix order.
    pub const ALL: [ViewportPreset; 6] = [
        ViewportPreset::Desktop1080p,
        ViewportPreset::Desktop720p,
        ViewportPreset::Tablet1024,
        ViewportPreset::Handheld800p,
        ViewportPreset::MobilePortrait,
        ViewportPreset::MobileLandscape,
    ];

    /// Canonical snake_case preset identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop1080p => "desktop_1080p",
            Self::Desktop720p => "desktop_720p",
            Self::Tablet1024 => "tablet_1024",
            Self::Handheld800p => "handheld_800p",
            Self::MobilePortrait => "mobile_portrait",
            Self::MobileLandscape => "mobile_landscape",
        }
    }

    /// Returns the [`DisplayMetrics`] corresponding to this preset.
    pub const fn metrics(self) -> DisplayMetrics {
        DisplayMetrics::preset(self)
    }
}

/// Logical viewport geometry, safe-area insets, and interaction flags for a host surface.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayMetrics {
    /// Logical viewport width in pixels.
    pub width: u32,
    /// Logical viewport height in pixels.
    pub height: u32,
    /// Backing pixel density scale factor (for example `1.0`, `2.0`, `3.0`).
    pub scale: f32,
    /// Safe-area insets ordered `[top, right, bottom, left]` in logical pixels.
    pub insets: [f32; 4],
    /// `true` when the primary pointer is coarse touch input (enforces 44 px minimum hit targets).
    pub touch: bool,
    /// `true` when the host OS or user prefers dark appearance.
    pub dark_mode: bool,
}

impl Default for DisplayMetrics {
    fn default() -> Self {
        Self::preset(ViewportPreset::Desktop1080p)
    }
}

impl DisplayMetrics {
    /// Constructs standard metrics for a named [`ViewportPreset`].
    pub const fn preset(preset: ViewportPreset) -> Self {
        match preset {
            ViewportPreset::Desktop1080p => Self {
                width: 1920,
                height: 1080,
                scale: 1.0,
                insets: [0.0, 0.0, 0.0, 0.0],
                touch: false,
                dark_mode: true,
            },
            ViewportPreset::Desktop720p => Self {
                width: 1280,
                height: 720,
                scale: 1.0,
                insets: [0.0, 0.0, 0.0, 0.0],
                touch: false,
                dark_mode: true,
            },
            ViewportPreset::Tablet1024 => Self {
                width: 1024,
                height: 768,
                scale: 2.0,
                insets: [0.0, 0.0, 0.0, 0.0],
                touch: true,
                dark_mode: true,
            },
            ViewportPreset::Handheld800p => Self {
                width: 1280,
                height: 800,
                scale: 1.0,
                insets: [0.0, 0.0, 0.0, 0.0],
                touch: false,
                dark_mode: true,
            },
            ViewportPreset::MobilePortrait => Self {
                width: 390,
                height: 844,
                scale: 3.0,
                insets: [48.0, 0.0, 34.0, 0.0],
                touch: true,
                dark_mode: true,
            },
            ViewportPreset::MobileLandscape => Self {
                width: 844,
                height: 390,
                scale: 3.0,
                insets: [0.0, 44.0, 21.0, 44.0],
                touch: true,
                dark_mode: true,
            },
        }
    }

    /// Returns the full viewport rectangle `[0.0, 0.0, width, height]`.
    pub fn viewport_rect(&self) -> [f32; 4] {
        [0.0, 0.0, self.width as f32, self.height as f32]
    }

    /// Returns the inset-adjusted safe rectangle `[x, y, w, h]` inside `[top, right, bottom, left]`.
    pub fn safe_rect(&self) -> [f32; 4] {
        let left = self.insets[3].max(0.0);
        let top = self.insets[0].max(0.0);
        let right = self.insets[1].max(0.0);
        let bottom = self.insets[2].max(0.0);
        let w = (self.width as f32 - left - right).max(0.0);
        let h = (self.height as f32 - top - bottom).max(0.0);
        [left, top, w, h]
    }

    /// Returns `true` for phone and small mobile viewports (coarse touch devices narrower than
    /// tablet class, or any portrait/short viewport where stacked scrollable layouts are required).
    pub const fn is_mobile(&self) -> bool {
        self.width < 640 || self.height < 520 || (self.touch && self.width < 960)
    }

    /// Returns `true` when the viewport is taller than it is wide.
    pub const fn is_portrait(&self) -> bool {
        self.height > self.width
    }
}

/// Platform-agnostic UI input event delivered to active shells and headless audit runners.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiInput {
    /// Pointer cursor moved to logical coordinates `(x, y)`.
    PointerMove {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
    },
    /// Pointer button pressed at logical coordinates `(x, y)`.
    PointerDown {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
        /// Pressed button.
        button: MouseButton,
    },
    /// Pointer button released at logical coordinates `(x, y)`.
    PointerUp {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
        /// Released button.
        button: MouseButton,
    },
    /// Scroll wheel or continuous touch pan delta at logical coordinates `(x, y)`.
    Scroll {
        /// Horizontal pointer coordinate in logical pixels.
        x: f32,
        /// Vertical pointer coordinate in logical pixels.
        y: f32,
        /// Horizontal scroll delta in logical pixels.
        dx: f32,
        /// Vertical scroll delta in logical pixels.
        dy: f32,
    },
    /// Signals the end of a continuous touch scroll gesture to launch kinetic fling or bounce.
    ScrollEnd {
        /// Final horizontal touch coordinate in logical pixels.
        x: f32,
        /// Final vertical touch coordinate in logical pixels.
        y: f32,
    },
    /// Finger touched down on the UI surface (catches any active kinetic coast immediately).
    TouchDown {
        /// Horizontal touch coordinate in logical pixels.
        x: f32,
        /// Vertical touch coordinate in logical pixels.
        y: f32,
    },
    /// Logical key press event with active modifier flags.
    KeyPress {
        /// Pressed key code.
        key: KeyCode,
        /// Active keyboard modifiers.
        mods: Modifiers,
    },
    /// Committed UTF-8 text input from IME, hardware keyboard, or synthetic agent command.
    TextInput(String),
    /// Single touch tap at logical coordinates `(x, y)`.
    TouchTap {
        /// Horizontal coordinate in logical pixels.
        x: f32,
        /// Vertical coordinate in logical pixels.
        y: f32,
    },
    /// Directional touch swipe gesture from `from` to `to` in logical pixels.
    TouchSwipe {
        /// Gesture origin `(x, y)`.
        from: (f32, f32),
        /// Gesture end point `(x, y)`.
        to: (f32, f32),
    },
    /// What an input method is composing now, or nothing once it is done.
    Compose(String),
    /// The whole of a field, as the element that is written in over it has it.
    EditField {
        /// The field's id.
        id: String,
        /// Its text.
        text: String,
        /// Where the caret is, in bytes.
        caret: usize,
        /// Where the selection started, in bytes.
        anchor: usize,
    },
    /// Uses a control by its id, as a screen reader does.
    Use {
        /// The control's id.
        id: String,
    },
    /// Moves a slider by its id to `at`, from 0 to 1.
    SlideTo {
        /// The slider's id.
        id: String,
        /// Where to.
        at: f32,
    },
    /// Gives a control the focus by its id.
    FocusOn {
        /// The control's id.
        id: String,
    },
    /// Gamepad button press event.
    PadPress(PadButton),
    /// Host viewport metrics changed (resize, orientation change, or theme polarity update).
    Resize(DisplayMetrics),
}

impl UiInput {
    /// Returns the input modality associated with this event, or `None` for non-input events such
    /// as [`UiInput::Resize`].
    pub const fn source(&self) -> Option<InputSource> {
        match self {
            Self::PointerMove { .. }
            | Self::PointerDown { .. }
            | Self::PointerUp { .. }
            | Self::Scroll { .. } => Some(InputSource::Mouse),
            Self::KeyPress { .. } | Self::TextInput(_) | Self::Compose(_) => {
                Some(InputSource::Keyboard)
            }
            Self::TouchTap { .. }
            | Self::TouchDown { .. }
            | Self::ScrollEnd { .. }
            | Self::TouchSwipe { .. } => Some(InputSource::Touch),
            Self::PadPress(_) => Some(InputSource::Gamepad),
            Self::Resize(_)
            | Self::EditField { .. }
            | Self::Use { .. }
            | Self::SlideTo { .. }
            | Self::FocusOn { .. } => None,
        }
    }
}

/// Cardinal 4-way spatial focus direction.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavDir {
    /// Move focus upward (`-y`).
    Up,
    /// Move focus downward (`+y`).
    Down,
    /// Move focus leftward (`-x`).
    Left,
    /// Move focus rightward (`+x`).
    Right,
}

/// Focusable element entry passed to [`find_next_focus`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FocusCandidate {
    /// Stable semantic identifier or `@eN` reference of the candidate.
    pub id: String,
    /// Bounding rectangle `[x, y, w, h]` in logical pixels.
    pub rect: [f32; 4],
}

/// Classification of how a focus transition moved relative to the requested [`NavDir`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectionMatch {
    /// Focus moved cleanly in the requested cardinal direction.
    Aligned,
    /// Focus wrapped around to the opposite edge along the requested axis.
    Wrapped,
    /// Focus jumped orthogonally instead of moving in the requested direction.
    Orthogonal,
    /// Focus did not move at all.
    NoMove,
}

/// Geometric telemetry describing a focus change after a directional navigation event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FocusDelta {
    /// Horizontal center-to-center displacement (`to_cx - from_cx`).
    pub dx: f32,
    /// Vertical center-to-center displacement (`to_cy - from_cy`).
    pub dy: f32,
    /// Whether the observed displacement matched the intended cardinal direction.
    pub direction_match: DirectionMatch,
    /// Closest geometric candidate in the requested direction when focus did not move cleanly
    /// toward it.
    pub nearby_candidate: Option<String>,
}

/// Computes the center point `(cx, cy)` of a `[x, y, w, h]` rectangle.
fn rect_center(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
}

/// Selects the best next focus target from `candidates` when navigating from `current` along
/// `dir`.
///
/// Candidates must lie strictly in the requested half-plane relative to `current`. Candidates that
/// overlap `current` on the orthogonal axis receive zero edge-gap penalty so grid navigation stays
/// locked to columns and rows before falling back to diagonally offset targets.
pub fn find_next_focus(
    current: [f32; 4],
    dir: NavDir,
    candidates: &[FocusCandidate],
) -> Option<usize> {
    let (cx, cy) = rect_center(current);
    let cur_left = current[0];
    let cur_top = current[1];
    let cur_right = current[0] + current[2];
    let cur_bottom = current[1] + current[3];

    let mut best: Option<(usize, f32)> = None;

    for (idx, cand) in candidates.iter().enumerate() {
        let r = cand.rect;
        if r[2] <= 0.0 || r[3] <= 0.0 {
            continue;
        }
        let (tx, ty) = rect_center(r);
        let dx = tx - cx;
        let dy = ty - cy;

        let (primary, perp_center, primary_gap, perp_gap) = match dir {
            NavDir::Up => {
                let gap = (cur_top - (r[1] + r[3])).max(0.0);
                let p_gap = axis_gap(cur_left, cur_right, r[0], r[0] + r[2]);
                (-dy, dx.abs(), gap, p_gap)
            }
            NavDir::Down => {
                let gap = (r[1] - cur_bottom).max(0.0);
                let p_gap = axis_gap(cur_left, cur_right, r[0], r[0] + r[2]);
                (dy, dx.abs(), gap, p_gap)
            }
            NavDir::Left => {
                let gap = (cur_left - (r[0] + r[2])).max(0.0);
                let p_gap = axis_gap(cur_top, cur_bottom, r[1], r[1] + r[3]);
                (-dx, dy.abs(), gap, p_gap)
            }
            NavDir::Right => {
                let gap = (r[0] - cur_right).max(0.0);
                let p_gap = axis_gap(cur_top, cur_bottom, r[1], r[1] + r[3]);
                (dx, dy.abs(), gap, p_gap)
            }
        };

        if primary <= 0.5 {
            continue;
        }

        // Strongly favor orthogonal overlap (same column/row) while breaking ties smoothly by
        // primary distance and center alignment.
        let score = primary_gap + primary * 0.25 + perp_gap * 3.0 + perp_center * 0.15;
        match best {
            Some((_, best_score)) if score >= best_score => {}
            _ => best = Some((idx, score)),
        }
    }

    best.map(|(idx, _)| idx)
}

/// Evaluates whether a focus move from `from` to `to` aligns with `dir`, populating
/// [`FocusDelta::nearby_candidate`] when a closer directional candidate existed.
pub fn evaluate_focus_delta(
    from: [f32; 4],
    to: [f32; 4],
    dir: NavDir,
    candidates: &[FocusCandidate],
) -> FocusDelta {
    let (fx, fy) = rect_center(from);
    let (tx, ty) = rect_center(to);
    let dx = tx - fx;
    let dy = ty - fy;

    let direction_match = if dx.abs() < 0.5 && dy.abs() < 0.5 {
        DirectionMatch::NoMove
    } else {
        let (primary, perp) = match dir {
            NavDir::Up => (-dy, dx.abs()),
            NavDir::Down => (dy, dx.abs()),
            NavDir::Left => (-dx, dy.abs()),
            NavDir::Right => (dx, dy.abs()),
        };
        if primary > 0.5 && primary >= perp * 0.5 {
            DirectionMatch::Aligned
        } else if primary < -0.5 && (-primary) >= perp * 0.5 {
            DirectionMatch::Wrapped
        } else {
            DirectionMatch::Orthogonal
        }
    };

    let nearby_candidate = if direction_match == DirectionMatch::Aligned {
        None
    } else {
        find_next_focus(from, dir, candidates).map(|idx| candidates[idx].id.clone())
    };

    FocusDelta {
        dx,
        dy,
        direction_match,
        nearby_candidate,
    }
}

/// Returns the non-negative gap between two 1D intervals `[a0, a1]` and `[b0, b1]`.
fn axis_gap(a0: f32, a1: f32, b0: f32, b1: f32) -> f32 {
    if b0 > a1 {
        b0 - a1
    } else if a0 > b1 {
        a0 - b1
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_presets_define_expected_dimensions_and_insets() {
        let portrait = DisplayMetrics::preset(ViewportPreset::MobilePortrait);
        assert_eq!((portrait.width, portrait.height), (390, 844));
        assert!(portrait.touch);
        assert_eq!(portrait.insets, [48.0, 0.0, 34.0, 0.0]);
        assert_eq!(portrait.safe_rect(), [0.0, 48.0, 390.0, 762.0]);

        let landscape = DisplayMetrics::preset(ViewportPreset::MobileLandscape);
        assert_eq!((landscape.width, landscape.height), (844, 390));
        assert!(landscape.touch);
        assert_eq!(landscape.insets, [0.0, 44.0, 21.0, 44.0]);
        assert_eq!(landscape.safe_rect(), [44.0, 0.0, 756.0, 369.0]);

        let desktop = DisplayMetrics::preset(ViewportPreset::Desktop1080p);
        assert_eq!((desktop.width, desktop.height), (1920, 1080));
        assert!(!desktop.touch);
    }

    #[test]
    fn spatial_focus_navigates_two_by_two_grid_cleanly() {
        let candidates = vec![
            FocusCandidate {
                id: "top_left".to_string(),
                rect: [20.0, 20.0, 100.0, 44.0],
            },
            FocusCandidate {
                id: "top_right".to_string(),
                rect: [160.0, 20.0, 100.0, 44.0],
            },
            FocusCandidate {
                id: "bot_left".to_string(),
                rect: [20.0, 100.0, 100.0, 44.0],
            },
            FocusCandidate {
                id: "bot_right".to_string(),
                rect: [160.0, 100.0, 100.0, 44.0],
            },
        ];

        assert_eq!(
            find_next_focus(candidates[0].rect, NavDir::Right, &candidates),
            Some(1)
        );
        assert_eq!(
            find_next_focus(candidates[0].rect, NavDir::Down, &candidates),
            Some(2)
        );
        assert_eq!(
            find_next_focus(candidates[0].rect, NavDir::Left, &candidates),
            None
        );
        assert_eq!(
            find_next_focus(candidates[3].rect, NavDir::Up, &candidates),
            Some(1)
        );
        assert_eq!(
            find_next_focus(candidates[3].rect, NavDir::Left, &candidates),
            Some(2)
        );

        let aligned = evaluate_focus_delta(
            candidates[0].rect,
            candidates[2].rect,
            NavDir::Down,
            &candidates,
        );
        assert_eq!(aligned.direction_match, DirectionMatch::Aligned);
        assert_eq!(aligned.nearby_candidate, None);

        let nomove = evaluate_focus_delta(
            candidates[0].rect,
            candidates[0].rect,
            NavDir::Down,
            &candidates,
        );
        assert_eq!(nomove.direction_match, DirectionMatch::NoMove);
        assert_eq!(nomove.nearby_candidate.as_deref(), Some("bot_left"));
    }

    #[test]
    fn key_code_parsing_covers_navigation_and_shortcuts() {
        assert_eq!(KeyCode::parse("ArrowUp"), Some(KeyCode::ArrowUp));
        assert_eq!(KeyCode::parse("enter"), Some(KeyCode::Enter));
        assert_eq!(KeyCode::parse("F12"), Some(KeyCode::F12));
        assert_eq!(KeyCode::parse("/"), Some(KeyCode::Slash));
        assert_eq!(KeyCode::parse("`"), Some(KeyCode::Backquote));
        assert_eq!(KeyCode::parse("k"), Some(KeyCode::Char('k')));
        assert_eq!(KeyCode::parse("unknown_key"), None);
    }
}
