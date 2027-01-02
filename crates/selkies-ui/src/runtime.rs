/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The interface as its hosts drive it: input goes in, commands and pictures come out.
//!
//! [`SelkiesUi`] keeps the [`UiState`] and, of it, the [`Scene`] that is on the screen. Input is
//! resolved against that scene, so a press reaches what the user sees; whatever it changes is
//! placed again at once ([`SelkiesUi::rebuild`]), and drawn when the host asks. Nothing is drawn,
//! and the host is not woken, while nothing changes.
//!
//! Focus is one id. It belongs to the front layer: a dialog or a list takes it as it opens and
//! gives it back to the control it came from as it closes. A field that has it is written in
//! ([`crate::state::Editing`]).

use std::collections::BTreeMap;

use crate::access::{self, Words};
use crate::act;
use crate::anim::AnimClock;
use crate::arrange;
use crate::batch::UiFrame;
use crate::contract::{ConnectionStatus, DisplayMode, UiCommand, UiShellId};
use crate::draw::{Canvas, CpuSurface};
use crate::field::{CLIPBOARD_BOX, FieldView};
use crate::font;
use crate::input::{
    DisplayMetrics, FocusCandidate, InputSource, KeyCode, Modifiers, MouseButton, NavDir,
    PadButton, UiInput, find_next_focus,
};
use crate::inspect::InspectTree;
use crate::layout::{Ground, Placed, Rect, Scene, contains};
use crate::look::Look;
use crate::paint::{Painter, field_box, note_turns, track_of};
use crate::panels::View;
use crate::scroll::ScrollAxis;
use crate::state::{
    ActivatorEdge, ActivatorState, HubTab, ModalKind, StatsOverlayMode, UiState, Unfinished,
};
use crate::theme::Color;
use crate::tree::{Act, Node, What};
use crate::ui_kit;

/// How far a pointer moves before a press on the handle is a drag, in logical pixels.
const DRAG_AFTER: f32 = 8.0;
/// The most that anything moves on by at once, in milliseconds, however long the host slept.
const LONGEST_STEP: u32 = 100;
/// For how many milliseconds the handle says to a new user what it is.
const TELLING: u32 = 12_000;
/// The least width and height of what a finger presses, in logical pixels.
const FINGER: f32 = 48.0;

/// Resting hover delay before an enabled control's tooltip appears, matching browser `title` tips.
const TOOLTIP_DELAY_MS: u32 = 650;

/// What a point is on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HitResult {
    /// The stream: the event is the session's.
    PassThrough,
    /// The interface.
    UiControl,
    /// Beside something a press beside closes.
    BackdropDismiss,
}

/// The pointer the host is to show over the interface.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CursorKind {
    /// The usual arrow.
    #[default]
    Default,
    /// A hand, over what can be pressed.
    Pointer,
    /// An open hand, over what can be dragged.
    Grab,
    /// A closed hand, while it is dragged.
    Grabbing,
    /// Along a slider.
    EwResize,
    /// Along a scroll bar.
    NsResize,
    /// Over a field.
    Text,
}

/// What a held pointer drags.
#[derive(Clone, Debug, Default, PartialEq)]
enum Drag {
    #[default]
    None,
    /// The slider with this id.
    Slider(String),
    /// The bar of a scrolling region.
    Bar(&'static str),
    /// The figures over the stream, held this far from their corner.
    Figures([f32; 2]),
    /// The handle, from where it was pressed.
    Handle([f32; 2]),
}

/// A layer that took the focus, and the control that had it before.
type Layer = (String, Option<String>);

/// The whole interface over one state.
#[derive(Clone, Debug)]
pub struct SelkiesUi {
    /// What it shows.
    pub state: UiState,
    /// The window it is on.
    pub metrics: DisplayMetrics,
    /// Whether anything moves.
    pub clock: AnimClock,
    /// The control that has the focus.
    pub focused_id: Option<String>,
    /// Whether an open look that leaves the stream in sight has the keyboard.
    pub keyboard_captured: bool,
    /// What the user used last.
    pub last_input_source: InputSource,
    /// Whether a finger is down, which hovers over nothing.
    finger: bool,
    pressed: Option<String>,
    drag: Drag,
    dirty: bool,
    scene: Scene,
    look: Look,
    scrolls: BTreeMap<&'static str, ScrollAxis>,
    layers: Vec<Layer>,
    tree: InspectTree,
    header_pressed: Option<(u64, f32, f32)>,
    elapsed_ms: u64,
    reduced_motion: bool,
    /// The newest notice there was as time last passed: a newer one came at the end of that time.
    newest_toast: u64,
    /// Whether the user has just been told where the controls are.
    handle_told: bool,
    /// Pending hover tooltip for an enabled control: `(control_id, remaining_ms)`.
    pending_tooltip: Option<(String, u32)>,
}

/// Metrics without a value that could not be a window's.
fn sane(mut metrics: DisplayMetrics) -> DisplayMetrics {
    metrics.width = metrics.width.max(1);
    metrics.height = metrics.height.max(1);
    if !metrics.scale.is_finite() || metrics.scale <= 0.0 {
        metrics.scale = 1.0;
    }
    metrics.insets = metrics.insets.map(|inset| {
        if inset.is_finite() {
            inset.max(0.0)
        } else {
            0.0
        }
    });
    metrics
}

impl SelkiesUi {
    /// The interface of `state` on a window of `metrics`, with nothing moving.
    pub fn new(mut state: UiState, metrics: DisplayMetrics) -> Self {
        let metrics = sane(metrics);
        state.device.touch |= metrics.touch;
        state.finger_sized = metrics.touch;
        state
            .motion
            .open_spring
            .snap(f32::from(u8::from(state.dashboard_open)));
        state
            .hub_transition
            .snap(f32::from(u8::from(state.is_in_hub())));
        let look = Look::new(&state, &metrics);
        let mut ui = Self {
            keyboard_captured: state.dashboard_open || state.is_in_hub(),
            newest_toast: 0,
            handle_told: false,
            pending_tooltip: None,
            state,
            metrics,
            clock: AnimClock::new(true),
            focused_id: None,
            last_input_source: InputSource::Mouse,
            finger: false,
            pressed: None,
            drag: Drag::None,
            dirty: true,
            scene: Scene::default(),
            look,
            scrolls: BTreeMap::new(),
            layers: Vec::new(),
            tree: InspectTree::default(),
            header_pressed: None,
            elapsed_ms: 0,
            reduced_motion: false,
        };
        ui.rebuild();
        ui
    }

    /// Has the next frame drawn.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether things go where they go at once, as the user asked of the device.
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.reduced_motion = reduced;
        self.dirty = true;
    }

    /// What is on the screen.
    pub const fn scene(&self) -> &Scene {
        &self.scene
    }

    /// The last inspection of what is on the screen.
    pub const fn last_tree(&self) -> &InspectTree {
        &self.tree
    }

    /// Places the state again: the scene, how far its regions scroll, what turned on or off, and
    /// which layer has the focus.
    pub fn rebuild(&mut self) {
        self.state.show_size();
        self.read_the_room();
        self.look = Look::new(&self.state, &self.metrics);
        font::set_base_direction(self.state.locale.is_rtl());
        let scrolls = &self.scrolls;
        let at = |id: &str| scrolls.get(id).map_or(0.0, ScrollAxis::visual_offset);
        let scene = arrange::scene(&self.state, &self.metrics, &self.look, &at);
        note_turns(&self.scene, &scene, &mut self.state.motion);
        self.scene = scene;
        let mut again = false;
        for area in self.scene.parts.iter().flat_map(|part| &part.areas) {
            let axis = self.scrolls.entry(area.id).or_default();
            let was = axis.pos;
            axis.set_max((area.height - area.view[3]).max(0.0));
            again |= (axis.pos - was).abs() > 0.5;
        }
        if again {
            let scrolls = &self.scrolls;
            let at = |id: &str| scrolls.get(id).map_or(0.0, ScrollAxis::visual_offset);
            self.scene = arrange::scene(&self.state, &self.metrics, &self.look, &at);
        }
        // A question that came over the control of an open list, or in its place, has taken the list
        // away, and is not to share the keys with it.
        if !self.scene.parts.iter().any(|part| part.id == "list") {
            self.state.open_list.clear();
        }
        self.settle_layers();
    }

    /// Counts the lines of the room's chat as read while they are on the screen.
    fn read_the_room(&mut self) {
        let state = &mut self.state;
        let shown = state.dashboard_open
            && if state.active_shell == UiShellId::Classic {
                state.open_sections.contains("room")
            } else {
                View::current(state) == View::Room
            };
        if let Some(room) = state.room.as_deref_mut().filter(|_| shown) {
            room.unread = 0;
        }
    }

    /// The name of the layer in front, or an empty one where nothing covers the interface.
    fn front_layer(&self) -> String {
        if !self.state.open_list.is_empty() {
            return format!("list:{}", self.state.open_list);
        }
        if let Some(asked) = &self.state.certificate {
            return format!("certificate:{}", asked.fingerprint);
        }
        if let Some(asked) = &self.state.link {
            return format!("link:{}", asked.address);
        }
        if let Some(asked) = &self.state.home_ask {
            return format!("home_ask:{asked:?}");
        }
        if let Some(asked) = self.state.file_prompts.first() {
            return format!("prompt:{}:{}", asked.id, asked.in_session);
        }
        if self.state.screen_placement.open {
            return "sides".to_owned();
        }
        match self.state.modal {
            ModalKind::None if self.state.is_in_hub() => "hub".to_owned(),
            ModalKind::None if self.state.dashboard_open => "open".to_owned(),
            ModalKind::None => String::new(),
            modal => format!("{modal:?}"),
        }
    }

    /// Moves the focus into a layer that opened, back out of one that closed, and off a control
    /// that is gone.
    fn settle_layers(&mut self) {
        let front = self.front_layer();
        if let Some(at) = self.layers.iter().position(|(name, _)| *name == front) {
            if at + 1 < self.layers.len() {
                self.focused_id = self.layers[at + 1].1.take();
                self.layers.truncate(at + 1);
            }
        } else {
            // A layer that replaced another one, as a list does a list, gives back what that one held.
            let had = self.focused_id.take();
            if front.is_empty() {
                self.layers.clear();
            }
            self.layers.push((front.clone(), had));
            self.scrolls.remove(if front.starts_with("list:") {
                "list"
            } else {
                "dialog"
            });
        }
        let there = |id: &String| {
            self.scene
                .open()
                .any(|item| item.node.id == *id && item.node.is_control())
        };
        if self.focused_id.as_ref().is_some_and(there) {
            self.sync_editing();
            return;
        }
        let first = |wanted: &dyn Fn(&Placed) -> bool| {
            self.scene
                .open()
                .find(|item| item.node.is_control() && !item.node.disabled && wanted(item))
                .map(|item| item.node.id.clone())
        };
        let picked = |item: &Placed| {
            matches!(
                item.node.what,
                What::Pick { on: true, .. } | What::Tab { on: true }
            )
        };
        let field =
            |item: &Placed| matches!(item.node.what, What::Field { .. }) && !self.by_finger();
        let body =
            |item: &Placed| !matches!(item.node.id.as_str(), "modal:close" | "close_dashboard");
        self.focused_id = if front.is_empty() {
            None
        } else if front.starts_with("certificate:") {
            // What a key pressed for something else may do is to leave it untrusted.
            first(&|item: &Placed| item.node.id == "certificate:cancel")
        } else if front.starts_with("link:")
            && self
                .state
                .link
                .as_ref()
                .is_some_and(|link| link.room && link.typed)
        {
            first(&field).or_else(|| first(&body))
        } else if front.starts_with("link:") {
            // The same goes for a link nobody here asked for.
            first(&|item: &Placed| item.node.id == "link:cancel")
        } else if front.starts_with("home_ask:") {
            first(&|item: &Placed| item.node.id == "home_ask:cancel")
        } else if front.starts_with("list:") {
            first(&picked).or_else(|| first(&body))
        } else if matches!(front.as_str(), "open" | "hub") {
            first(&picked).or_else(|| first(&body))
        } else {
            first(&field)
                .or_else(|| first(&body))
                .or_else(|| first(&|_| true))
        };
        self.sync_editing();
    }

    /// Gives the field `id` the focus, to be written in.
    pub fn write_in(&mut self, id: &str) {
        self.rebuild();
        self.focused_id = Some(id.to_owned());
        self.rebuild();
        self.dirty = true;
    }

    /// Starts writing in the field that has the focus, or stops.
    fn sync_editing(&mut self) {
        let field = self
            .focused_id
            .as_ref()
            .and_then(|id| self.scene.find(id))
            .filter(|item| matches!(item.node.what, What::Field { .. }) && !item.node.disabled)
            .map(|item| item.node.id.clone());
        match (&self.state.editing, field) {
            (Some(held), Some(id)) if held.id == id => {}
            (_, Some(id)) => self.state.edit(&id),
            (_, None) => self.state.editing = None,
        }
    }

    /// What `(x, y)` is on.
    pub fn hit_test(&self, x: f32, y: f32) -> HitResult {
        if self.drag != Drag::None {
            return HitResult::UiControl;
        }
        if !x.is_finite() || !y.is_finite() {
            return HitResult::PassThrough;
        }
        if self.scene.part_at(x, y).is_some() {
            return HitResult::UiControl;
        }
        let state = &self.state;
        // Tactile and Aura have the whole window while they are open; the other looks leave the
        // stream between their parts to its session.
        let whole =
            state.dashboard_open && !state.is_in_hub() && self.look.takes_window(&self.metrics);
        if self.scene.covered > 0 || whole {
            HitResult::BackdropDismiss
        } else {
            HitResult::PassThrough
        }
    }

    /// The pointer to show where it is now.
    pub fn cursor_kind(&self) -> CursorKind {
        let classic_desktop =
            self.state.active_shell == crate::contract::UiShellId::Classic && !self.by_finger();
        match self.drag {
            Drag::Figures(_) => return CursorKind::Grabbing,
            Drag::Handle(_) if self.state.activator.dragging => return CursorKind::Grabbing,
            Drag::Handle(_) if classic_desktop => return CursorKind::Pointer,
            Drag::Handle(_) => return CursorKind::Grab,
            Drag::Slider(_) if classic_desktop => return CursorKind::Pointer,
            Drag::Slider(_) => return CursorKind::EwResize,
            Drag::Bar(_) => return CursorKind::NsResize,
            Drag::None => {}
        }
        let Some(item) = self
            .state
            .hovered_id
            .as_ref()
            .and_then(|id| self.scene.find(id))
        else {
            return CursorKind::Default;
        };
        match item.node.what {
            _ if item.node.disabled => CursorKind::Default,
            What::Handle { .. } if classic_desktop => CursorKind::Pointer,
            What::Handle { .. } => CursorKind::Grab,
            What::Slider { .. } if classic_desktop => CursorKind::Pointer,
            What::Slider { .. } => CursorKind::EwResize,
            What::Field { .. } => CursorKind::Text,
            _ => CursorKind::Pointer,
        }
    }

    /// Whether a key is the interface's rather than the session's.
    pub fn wants_keyboard_capture(&self) -> bool {
        self.scene.covered > 0
            || self.state.is_in_hub()
            || (self.state.dashboard_open
                && (self.keyboard_captured || self.look.takes_window(&self.metrics)))
    }

    /// Whether the interface is on the screen beyond its handle and what lies over the stream.
    pub fn is_open(&self) -> bool {
        self.scene.covered > 0 || self.state.is_in_hub() || self.state.dashboard_open
    }

    /// Whether the control `id` is one of the session's keys, or leads to them: pressing it leaves
    /// the keyboard to the session, whose next key goes with it.
    fn is_soft_key(&self, id: &str) -> bool {
        let key = ["tool:hold:", "tool:key:", "tool:chord:"];
        !self.look.takes_window(&self.metrics)
            && (key.iter().any(|kind| id.starts_with(kind))
                || id == "classic:soft_keys_more"
                || id == "keyboard:show")
    }

    /// Releases keyboard focus from an open non-modal dashboard back to the remote session,
    /// clearing any active text-field edit and focus ring.
    pub fn release_keyboard_capture(&mut self) {
        if self.keyboard_captured || self.state.editing.is_some() || self.focused_id.is_some() {
            self.keyboard_captured = false;
            self.state.editing = None;
            self.focused_id = None;
            self.dirty = true;
        }
    }

    /// Whether the stream's figures are on the screen.
    pub fn stats_active(&self) -> bool {
        let state = &self.state;
        // Every look but Classic has some of them in its header.
        let shown = state.active_shell != UiShellId::Classic
            || state.open_sections.contains("stats")
            || state.modal == ModalKind::Diagnostics;
        (state.dashboard_open && shown) || state.stats_overlay.mode != StatsOverlayMode::Off
    }

    /// Whether the media player is on the screen.
    pub fn media_panel_open(&self) -> bool {
        self.scene.items().any(|item| {
            let is_open = matches!(item.node.what, What::Section { open: true, .. });
            item.node.id == "card:media" || (is_open && item.node.id == "section:media")
        })
    }

    /// Whether a field is written in, for which a phone shows its keyboard.
    pub const fn wants_text_input(&self) -> bool {
        self.state.editing.is_some()
    }

    /// The field that is written in, or `None`.
    pub fn field(&self) -> Option<FieldView> {
        let editing = self.state.editing.as_ref()?;
        let item = self.scene.find(&editing.id)?;
        let What::Field { secret, lines, .. } = item.node.what else {
            return None;
        };
        let [x, y, w, h] = field_box(&self.look, &item.node, item.rect);
        let inset = self.look.px(10.0);
        let ink = self.look.palette.text_primary;
        Some(FieldView {
            id: item.node.id.clone(),
            name: item.node.name.clone(),
            text: self.state.text(&editing.id).to_owned(),
            rect: [x + inset, y, w - inset * 2.0, h],
            size: self.look.body(),
            ink: format!("#{:02x}{:02x}{:02x}", ink.r, ink.g, ink.b),
            secret,
            fixed: editing.id == CLIPBOARD_BOX && self.state.clipboard.truncated,
            lines,
            right_to_left: self.state.locale.is_rtl(),
            touch: self.metrics.touch,
        })
    }

    /// The interface as a screen reader is told of it.
    pub fn words(&self) -> Words {
        Words {
            focus: self.seen_focus().map(str::to_owned),
            said: access::words(&self.scene),
        }
    }

    /// The control that shows it has the focus, which is for those who move it by key or button.
    fn seen_focus(&self) -> Option<&str> {
        let source = self.last_input_source;
        let moved = matches!(source, InputSource::Keyboard | InputSource::Gamepad);
        self.focused_id.as_deref().filter(|_| moved)
    }

    /// Whether there is something to draw.
    pub fn changed(&self) -> bool {
        self.dirty || self.clock.is_active()
    }

    /// Whether the handle may fade: nothing is open and no pointer is on it.
    fn is_at_rest(&self) -> bool {
        self.state.activator.telling_ms == 0
            && !self.state.is_in_hub()
            && !self.state.dashboard_open
            && self.scene.covered == 0
            && self.drag == Drag::None
            && self.state.hovered_id.as_deref() != Some("activator")
    }

    /// Has the handle say what it is in the first session of a user, and returns whether that changed.
    fn tell_of_the_handle(&mut self, dt_ms: u32) -> bool {
        let state = &mut self.state;
        let ended = state.activator.tick_telling(if state.dashboard_open {
            u32::MAX
        } else {
            dt_ms
        });
        if !state.activator.untold
            || state.is_in_hub()
            || state.snapshot.status != ConnectionStatus::Connected
        {
            return ended;
        }
        let opened = state.dashboard_open;
        if !opened && !state.renderable().chrome {
            return ended;
        }
        state.activator.untold = false;
        // Who has opened the interface knows how.
        state.activator.telling_ms = if opened { 0 } else { TELLING };
        self.handle_told = true;
        true
    }

    /// Has the handle say no more of itself: something was pressed, here or in the session.
    pub const fn end_telling(&mut self) {
        if self.state.activator.telling_ms > 0 {
            self.state.activator.telling_ms = 0;
            self.dirty = true;
        }
    }

    /// Whether the interface is pressed by a finger now, or always is.
    const fn by_finger(&self) -> bool {
        self.metrics.touch || self.finger
    }

    /// Notes that a finger came down, and returns where its press counts: on the handle where it is
    /// near that and on nothing else, since the handle of a device with a mouse is slim.
    pub fn finger_down(&mut self, x: f32, y: f32) -> (f32, f32) {
        self.finger = true;
        if self.hit_test(x, y) != HitResult::PassThrough {
            return (x, y);
        }
        let near = self.handle_rect().filter(|[left, top, wide, high]| {
            let [across, along] = [wide, high].map(|side| ((FINGER - side) * 0.5).max(0.0));
            // Half of the room is beyond the edge the handle is at, so that all of it is given within.
            contains(
                [
                    left - across * 2.0,
                    top - along * 2.0,
                    wide + across * 4.0,
                    high + along * 4.0,
                ],
                x,
                y,
            )
        });
        near.map_or((x, y), |[left, top, wide, high]| {
            let within = |at: f32, from: f32, size: f32| {
                let inset = size.min(2.0) * 0.5;
                at.clamp(from + inset, from + size - inset)
            };
            (within(x, left, wide), within(y, top, high))
        })
    }

    /// Notes that the finger is gone, and with it what it was over. What it asked about stays told.
    pub fn finger_up(&mut self) {
        if std::mem::take(&mut self.finger) && !self.metrics.touch {
            let why = self.state.asked_why.take();
            self.hover(None);
            self.state.asked_why = why;
            self.rebuild();
        }
    }

    /// Where the handle takes a press, while nothing covers it.
    pub fn handle_rect(&self) -> Option<[f32; 4]> {
        let mut open = self.scene.open();
        open.find(|item| item.node.id == "activator")
            .map(|item| item.rect)
    }

    /// Whether the user has been told since this was last asked, for the host to keep.
    pub const fn take_handle_told(&mut self) -> bool {
        std::mem::replace(&mut self.handle_told, false)
    }

    /// In how many milliseconds something will change by itself, or `None` for never.
    pub fn next_wake_ms(&self) -> Option<u32> {
        let toast = self
            .state
            .toasts
            .iter()
            .map(|toast| toast.ttl_ms.max(1))
            .min();
        let handle = self.state.activator.next_wake_ms(self.is_at_rest());
        let tooltip = self.pending_tooltip.as_ref().map(|(_, ms)| (*ms).max(1));
        self.clock
            .next_wake_ms()
            .or_else(|| toast.into_iter().chain(handle).chain(tooltip).min())
    }

    /// Lets `dt_ms` pass, which may be the whole of a long sleep, and returns whether there is something
    /// to draw.
    pub fn tick(&mut self, dt_ms: u32, is_gpu: bool) -> bool {
        let step_ms = dt_ms.min(LONGEST_STEP);
        let moves = is_gpu && !self.reduced_motion;
        self.clock.set_gpu(moves);
        self.clock.begin_frame();
        self.elapsed_ms = self.elapsed_ms.saturating_add(u64::from(step_ms));
        let state = &mut self.state;
        state
            .motion
            .open_spring
            .set_target(f32::from(u8::from(state.dashboard_open)));
        if state.open_list.is_empty() {
            state.motion.popup_open.snap(0.0);
        } else {
            state.motion.popup_open.set_target(1.0);
        }
        if let Some(size) = crate::panels::dialogs::dialog_size(state) {
            state.motion.dialog_open.set_target(1.0);
            let [_, _, sw, sh] = self.metrics.safe_rect();
            let edge = self
                .look
                .px(if sw < self.look.px(760.0) { 4.0 } else { 16.0 });
            let tw = self.look.px(size[0]).min((sw - edge * 2.0).max(1.0));
            let th = self.look.px(size[1]).min((sh - edge * 2.0).max(1.0));
            if state.motion.dialog_w.current <= 1.0 || state.motion.dialog_open.current < 0.05 {
                state.motion.dialog_w.snap(tw);
                state.motion.dialog_h.snap(th);
            } else {
                state.motion.dialog_w.set_target(tw);
                state.motion.dialog_h.set_target(th);
            }
        } else {
            state.motion.dialog_open.snap(0.0);
            state.motion.dialog_w.snap(0.0);
            state.motion.dialog_h.snap(0.0);
        }
        state
            .hub_transition
            .set_target(f32::from(u8::from(state.is_in_hub())));
        let shown = state.dashboard_open
            || state.stats_overlay.mode != StatsOverlayMode::Off
            || state.renderable().chrome;
        let pulse = state.recording.active && shown;
        let before = (
            state.motion.open_spring.current,
            state.motion.activator_hover.current,
        );
        let mut moved = state.motion.tick(step_ms, moves, pulse);
        moved |= state.tick_hub_springs(step_ms, moves);
        let after = (
            state.motion.open_spring.current,
            state.motion.activator_hover.current,
        );
        for axis in self.scrolls.values_mut() {
            moved |= axis.tick(step_ms, self.elapsed_ms, moves);
        }
        if moved || self.scrolls.values().any(ScrollAxis::is_animating) {
            self.clock.mark_active();
        }
        let toasts = self.state.toasts.len();
        self.state.tick_toasts(dt_ms, self.newest_toast);
        self.newest_toast = self.state.toasts_made;
        let mut tip_shown = false;
        if let Some((id, rem)) = self.pending_tooltip.take() {
            if dt_ms >= rem {
                if self.state.hovered_id.as_deref() == Some(id.as_str()) && self.has_tooltip(&id) {
                    self.state.asked_why = Some(id);
                    tip_shown = true;
                }
            } else {
                self.pending_tooltip = Some((id, rem - dt_ms));
            }
        }
        let closed = self.tell_of_the_handle(dt_ms);
        let at_rest = self.is_at_rest();
        let faded = closed | self.state.activator.tick_auto_hide(dt_ms, at_rest, moves);
        if faded && moves {
            self.clock.mark_active();
        }
        if moved || faded || tip_shown || before != after || toasts != self.state.toasts.len() {
            self.dirty = true;
        }
        self.changed()
    }

    /// Places what changed and paints it.
    fn paint(&mut self, mut canvas: Canvas) -> Canvas {
        self.rebuild();
        let scrolls = &self.scrolls;
        let scrolled = |id: &str| {
            scrolls
                .get(id)
                .map_or((0.0, 0.0), |axis| (axis.pos, axis.overscroll.offset))
        };
        let focus = self.seen_focus();
        Painter {
            canvas: &mut canvas,
            look: &self.look,
            state: &self.state,
            scrolled: &scrolled,
            focus,
        }
        .scene(&self.scene);
        if self.state.covered {
            let [_, _, w, h] = self.metrics.viewport_rect();
            canvas.fill_rect([0.0, 0.0, w, h], Color::BLACK);
            let [from, to] = self.look.gradient;
            let mark = [w * 0.5 - 36.0, h * 0.5 - 36.0, 72.0, 72.0];
            ui_kit::draw_selkies_mark(&mut canvas, mark, from, to, Color::WHITE);
        }
        canvas
    }

    /// The commands that draw the next frame, with the textures they need.
    pub fn draw_gpu(&mut self) -> UiFrame {
        let canvas = self.paint(Canvas::new_gpu(self.metrics));
        let (frame, _, tree) = canvas.finish();
        self.tree = tree;
        self.dirty = self.clock.is_active();
        let mut frame = frame.unwrap_or_default();
        frame
            .uploads
            .extend(self.state.drain_pending_icon_uploads());
        frame
            .uploads
            .extend(self.state.drain_pending_hub_image_uploads());
        frame
            .releases
            .extend(self.state.drain_pending_hub_image_releases());
        frame
    }

    /// The next frame, drawn without a GPU, a pixel to a point.
    pub fn draw_cpu(&mut self) -> CpuSurface {
        self.draw_cpu_sized((self.metrics.width, self.metrics.height))
    }

    /// The next frame, drawn without a GPU on `size` pixels, which are the window's.
    pub fn draw_cpu_sized(&mut self, size: (u32, u32)) -> CpuSurface {
        let canvas = self.paint(Canvas::new_cpu_sized(self.metrics, size));
        let (_, surface, tree) = canvas.finish();
        self.tree = tree;
        self.dirty = self.clock.is_active();
        surface.unwrap_or_else(|| CpuSurface::new(size.0, size.1))
    }

    /// The box of text an input method has not finished, for a window of `size` pixels beside the
    /// interface's own, at `scale` pixels to a point: its picture, and its place there in pixels.
    pub fn draw_unfinished(
        &self,
        writing: &Unfinished,
        size: (u32, u32),
        scale: f32,
    ) -> (CpuSurface, Rect) {
        let mut look = self.look.clone();
        look.scale *= scale;
        let writing = Unfinished {
            at: writing.at.map(|at| at * scale),
            line: writing.line * scale,
            ..writing.clone()
        };
        let window = [0.0, 0.0, size.0 as f32, size.1 as f32];
        let mut part = arrange::unfinished(&writing, window, &look);
        let [left, top, across, down] = part.rect;
        let corner = [left.floor(), top.floor()];
        let shift = |rect: &mut Rect| {
            rect[0] -= corner[0];
            rect[1] -= corner[1];
        };
        shift(&mut part.rect);
        for item in &mut part.items {
            shift(&mut item.rect);
            item.clip.iter_mut().for_each(shift);
        }
        let metrics = DisplayMetrics {
            width: (left + across - corner[0]).ceil().max(1.0) as u32,
            height: (top + down - corner[1]).ceil().max(1.0) as u32,
            scale: 1.0,
            insets: [0.0; 4],
            ..self.metrics
        };
        let mut canvas = Canvas::new_cpu(metrics);
        Painter {
            canvas: &mut canvas,
            look: &look,
            state: &self.state,
            scrolled: &|_| (0.0, 0.0),
            focus: None,
        }
        .scene(&Scene {
            parts: vec![part],
            ..Scene::default()
        });
        let empty = || CpuSurface::new(metrics.width, metrics.height);
        let drawn = canvas.finish().1.unwrap_or_else(empty);
        let place = [
            corner[0],
            corner[1],
            metrics.width as f32,
            metrics.height as f32,
        ];
        (drawn, place)
    }

    /// Goes over the interface without drawing it.
    pub fn inspect(&mut self) -> InspectTree {
        let canvas = self.paint(Canvas::new_inspect(self.metrics));
        self.tree = canvas.into_inspect_tree();
        self.tree.clone()
    }

    /// Takes one input and returns what the host is to do.
    pub fn handle_input(&mut self, input: &UiInput) -> Vec<UiCommand> {
        if let Some(source) = input.source()
            && source != self.last_input_source
            && !matches!(input, UiInput::PointerMove { .. })
        {
            self.last_input_source = source;
            self.dirty = true;
            let by_pad = source == InputSource::Gamepad;
            if std::mem::replace(&mut self.state.moved_by_pad, by_pad) != by_pad {
                self.rebuild();
            }
        }
        if matches!(
            input,
            UiInput::PointerDown { .. } | UiInput::TouchDown { .. }
        ) {
            self.end_telling();
        }
        let (view, shell, tuned, hub) = (
            self.state.active_tab,
            self.state.active_shell,
            self.state.drawer_open,
            self.state.hub.active_tab,
        );
        let picked = (
            self.state.apps.selected_app.clone(),
            self.state.files.cwd.clone(),
        );
        let mut out = match input {
            UiInput::Resize(metrics) => {
                self.metrics = sane(*metrics);
                self.state.device.touch |= self.metrics.touch;
                self.state.finger_sized = self.metrics.touch;
                self.dirty = true;
                // A phone's keyboard takes the lower half, where the field may be.
                if let Some(written) = self.state.editing.as_ref().map(|e| e.id.clone()) {
                    self.rebuild();
                    self.focus_on(written);
                }
                Vec::new()
            }
            UiInput::PointerMove { x, y } => return self.pointer_move(*x, *y),
            UiInput::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            } => self.pointer_down(*x, *y),
            UiInput::PointerUp {
                x,
                y,
                button: MouseButton::Left,
            } => self.pointer_up(*x, *y),
            UiInput::PointerDown { .. } | UiInput::PointerUp { .. } => return Vec::new(),
            UiInput::TouchTap { x, y } => {
                let mut out = self.pointer_down(*x, *y);
                out.extend(self.pointer_up(*x, *y));
                out
            }
            UiInput::TouchDown { x, y } => {
                if let Some(axis) = self.axis_at(*x, *y) {
                    let now = self.elapsed_ms;
                    if let Some(axis) = self.scrolls.get_mut(axis) {
                        axis.touch_down(now);
                    }
                }
                Vec::new()
            }
            UiInput::Scroll { x, y, dy, .. } => {
                self.scroll(*x, *y, *dy);
                Vec::new()
            }
            UiInput::ScrollEnd { .. } => {
                let now = self.elapsed_ms;
                self.scrolls.values_mut().for_each(|axis| axis.release(now));
                self.clock.mark_active();
                Vec::new()
            }
            UiInput::TouchSwipe { from, to } => self.swipe(*from, *to),
            UiInput::TextInput(text) => {
                self.dirty = true;
                self.state.type_text(text);
                Vec::new()
            }
            UiInput::Compose(text) => {
                self.dirty = true;
                self.state.compose(text);
                Vec::new()
            }
            UiInput::EditField {
                id,
                text,
                caret,
                anchor,
            } => {
                self.dirty = true;
                self.state.replace_text(id, text, *caret, *anchor);
                Vec::new()
            }
            UiInput::KeyPress { key, mods } => self.key(*key, *mods),
            UiInput::PadPress(button) => self.pad(*button),
            // Who opens it by key or by voice goes on in it.
            UiInput::Use { id } if id == "activator" && !self.state.dashboard_open => {
                self.lead_keyboard()
            }
            UiInput::Use { id } => self.use_by_name(id, None),
            UiInput::SlideTo { id, at } => self.use_by_name(id, Some(*at)),
            UiInput::FocusOn { id } => {
                self.keyboard_captured |= self.state.dashboard_open;
                self.focus_on(id.clone());
                Vec::new()
            }
        };
        if view != self.state.active_tab
            || shell != self.state.active_shell
            || tuned != self.state.drawer_open
            || hub != self.state.hub.active_tab
        {
            self.scrolls.remove("body");
        }
        if picked
            != (
                self.state.apps.selected_app.clone(),
                self.state.files.cwd.clone(),
            )
        {
            self.scrolls.remove("dialog");
        }
        self.rebuild();
        out.extend(self.take_written_copy());
        out
    }

    /// The text of the clipboard's box, once, when the user has written in it and left it.
    pub fn take_written_copy(&mut self) -> Option<UiCommand> {
        let state = &self.state;
        let writing = state.editing.as_ref().map(|held| held.id.as_str());
        if !state.copy_written || (state.dashboard_open && writing == Some(CLIPBOARD_BOX)) {
            return None;
        }
        self.state.copy_written = false;
        self.dirty = true;
        let text = self.state.text(CLIPBOARD_BOX).to_owned();
        Some(UiCommand::SetClipboardText(text))
    }

    /// The scrolling region that scrolls for a pointer at `(x, y)`: the one under it, else the one
    /// in front.
    fn axis_at(&self, x: f32, y: f32) -> Option<&'static str> {
        self.scene
            .area_at(x, y)
            .or_else(|| {
                self.scene.parts[self.scene.covered..]
                    .iter()
                    .rev()
                    .flat_map(|part| &part.areas)
                    .next()
            })
            .map(|area| area.id)
    }

    /// Scrolls by `dy`.
    fn scroll(&mut self, x: f32, y: f32, dy: f32) {
        let now = self.elapsed_ms;
        let touch = self.metrics.touch || self.last_input_source == InputSource::Touch;
        if !dy.is_finite() || dy.abs() <= 0.01 {
            return;
        }
        self.pending_tooltip = None;
        self.state.asked_why = None;
        if let Some(axis) = self.axis_at(x, y).and_then(|id| self.scrolls.get_mut(id)) {
            if touch {
                axis.apply_touch_delta(dy, now);
            } else {
                axis.apply_wheel_delta(dy);
            }
            self.dirty = true;
        }
    }

    /// The bar of a scrolling region at `(x, y)`, with room around it for a finger.
    fn bar_at(&self, x: f32, y: f32) -> Option<&'static str> {
        let part = self.scene.part_at(x, y)?;
        part.areas
            .iter()
            .find(|area| {
                let [left, top, wide, high] = area.view;
                let from = if self.state.locale.is_rtl() {
                    left - 6.0
                } else {
                    left + wide - 10.0
                };
                area.height > high + 1.0 && contains([from, top, 16.0, high], x, y)
            })
            .map(|area| area.id)
    }

    /// Scrolls a region to where on its bar the pointer is.
    fn scrub(&mut self, id: &'static str, y: f32) {
        let Some(view) = self
            .scene
            .parts
            .iter()
            .flat_map(|part| &part.areas)
            .find(|area| area.id == id)
            .map(|area| area.view)
        else {
            return;
        };
        if let Some(axis) = self.scrolls.get_mut(id) {
            axis.overscroll.reset();
            axis.pos = ((y - view[1]) / view[3].max(1.0)).clamp(0.0, 1.0) * axis.max;
            self.dirty = true;
        }
    }

    /// Whether a control is off, and there are words for why.
    fn is_off(&self, id: &str) -> bool {
        let control = self.scene.find(id);
        control.is_some_and(|item| item.node.disabled && !item.node.hint.is_empty())
    }

    /// Whether a hovered control should display a tooltip explaining what it does or why it is off.
    fn has_tooltip(&self, id: &str) -> bool {
        let Some(item) = self.scene.find(id) else {
            return false;
        };
        if item.node.disabled {
            return !item.node.hint.is_empty();
        }
        if self.state.active_shell != crate::contract::UiShellId::Classic || self.by_finger() {
            return false;
        }
        !item.node.hint.is_empty()
    }

    /// Notes which control the pointer is over.
    fn hover(&mut self, id: Option<String>) {
        self.state.read_graph = None;
        if self.state.hovered_id == id {
            // Reset the dwell timer while the pointer is still moving across the control, matching
            // native browser `title` tooltips.
            if let Some((_, rem)) = &mut self.pending_tooltip {
                *rem = TOOLTIP_DELAY_MS;
            }
            return;
        }
        let on_handle = id.as_deref() == Some("activator");
        if on_handle {
            self.state.activator.wake();
        }
        self.state
            .motion
            .activator_hover
            .set_target(f32::from(u8::from(on_handle && !self.by_finger())));
        self.state.motion.set_hovered(id.as_deref());
        self.pending_tooltip = None;
        match id.as_deref() {
            Some(target) if self.is_off(target) => {
                self.state.asked_why = Some(target.to_owned());
            }
            Some(target) if self.has_tooltip(target) => {
                self.state.asked_why = None;
                self.pending_tooltip = Some((target.to_owned(), TOOLTIP_DELAY_MS));
            }
            _ => {
                self.state.asked_why = None;
            }
        }
        self.state.hovered_id = id;
        self.clock.mark_active();
        self.dirty = true;
    }

    /// Where a point is on a window's safe part, from 0 to 1.
    fn share_of(&self, x: f32, y: f32) -> [f32; 2] {
        let [left, top, w, h] = self.metrics.safe_rect();
        [
            ((x - left) / w.max(1.0)).clamp(0.0, 1.0),
            ((y - top) / h.max(1.0)).clamp(0.0, 1.0),
        ]
    }

    /// Follows the pointer with what it drags, or notes what it is over.
    ///
    /// As it goes over to the stream the keyboard goes with it, for the desktop there may give the
    /// focus to the window under the pointer. A field that is written in keeps the keyboard until
    /// a press elsewhere, so that a nudge of the mouse does not end the text.
    fn pointer_move(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        let out = match self.drag.clone() {
            Drag::None => {
                let over = self.scene.control_at(x, y).map(|item| item.node.id.clone());
                let read = self.scene.graph_at(x, y);
                self.dirty |= read != self.state.read_graph;
                self.hover(over);
                self.state.read_graph = read;
                if self.keyboard_captured
                    && self.pressed.is_none()
                    && self.state.editing.is_none()
                    && self.hit_test(x, y) == HitResult::PassThrough
                {
                    self.release_keyboard_capture();
                }
                return Vec::new();
            }
            Drag::Slider(id) => self.slide_at(&id, x),
            Drag::Bar(id) => {
                self.scrub(id, y);
                Vec::new()
            }
            Drag::Figures(held) => {
                let [fx, fy] = self.share_of(x - held[0], y - held[1]);
                self.state.stats_overlay.x_frac = fx;
                self.state.stats_overlay.y_frac = fy;
                Vec::new()
            }
            Drag::Handle(from) => {
                if !self.state.activator.dragging && (x - from[0]).hypot(y - from[1]) < DRAG_AFTER {
                    return Vec::new();
                }
                self.hover(None);
                let [_, _, w, h] = self.metrics.safe_rect();
                let [fx, fy] = self.share_of(x, y);
                let edge = if self.state.active_shell == crate::contract::UiShellId::Classic {
                    ActivatorEdge::Left
                } else {
                    ActivatorState::snap_edge_in_safe(fx, fy, w, h)
                };
                let held = &mut self.state.activator;
                held.dragging = true;
                held.user_positioned = true;
                held.edge = edge;
                held.x_frac = match edge {
                    ActivatorEdge::Left => 0.0,
                    ActivatorEdge::Right => 1.0,
                    _ => fx,
                };
                held.y_frac = match edge {
                    ActivatorEdge::Top => 0.0,
                    ActivatorEdge::Bottom => 1.0,
                    _ => fy,
                };
                Vec::new()
            }
        };
        self.dirty = true;
        self.rebuild();
        out
    }

    /// Moves a slider to where on its track the pointer is.
    fn slide_at(&mut self, id: &str, x: f32) -> Vec<UiCommand> {
        let Some(item) = self.scene.find(id) else {
            return Vec::new();
        };
        let track = track_of(&self.look, item.rect);
        let at = ((x - track[0]) / track[2].max(1.0)).clamp(0.0, 1.0);
        let at = if self.state.locale.is_rtl() {
            1.0 - at
        } else {
            at
        };
        let node = item.node.clone();
        act::slide(&node, at, &mut self.state)
    }

    /// Presses the left button.
    fn pointer_down(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        self.dirty = true;
        self.pending_tooltip = None;
        self.state.asked_why = None;
        if let Some(bar) = self.bar_at(x, y) {
            self.scrub(bar, y);
            self.drag = Drag::Bar(bar);
            return Vec::new();
        }
        match self.hit_test(x, y) {
            // A dialog leaves the window its header, so that it can be moved all the same.
            HitResult::BackdropDismiss if self.on_window_header(y) => {
                return self.press_header(x, y);
            }
            HitResult::BackdropDismiss => return self.step_back(true),
            HitResult::PassThrough => {
                self.release_keyboard_capture();
                return Vec::new();
            }
            HitResult::UiControl => {}
        }
        let Some(item) = self.scene.control_at(x, y) else {
            self.keyboard_captured = true;
            return self.press_beside(x, y);
        };
        let (id, what) = (item.node.id.clone(), item.node.what.clone());
        if self.is_soft_key(&id) && !item.node.disabled {
            self.release_keyboard_capture();
            self.pressed = Some(id);
            return Vec::new();
        }
        let disabled = item.node.disabled;
        // The handle opens and shuts, and says itself who has the keyboard after.
        self.keyboard_captured |= !matches!(what, What::Handle { .. });
        if disabled {
            // A finger points at nothing before.
            self.state.asked_why = Some(id).filter(|id| self.is_off(id));
            return Vec::new();
        }
        self.focused_id = Some(id.clone());
        self.pressed = Some(id.clone());
        self.sync_editing();
        match what {
            What::Slider { .. } => {
                self.drag = Drag::Slider(id.clone());
                return self.slide_at(&id, x);
            }
            What::Handle { .. } => {
                self.state.activator.wake();
                self.drag = Drag::Handle([x, y]);
            }
            _ => {}
        }
        Vec::new()
    }

    /// Presses a part where it has no control: the figures over the stream are dragged by it, and
    /// the hub's header is the window's.
    fn press_beside(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        let Some(part) = self.scene.part_at(x, y) else {
            return Vec::new();
        };
        if part.id == "stats_overlay" {
            self.drag = Drag::Figures([x - part.rect[0], y - part.rect[1]]);
            return Vec::new();
        }
        if part.items.iter().any(|item| item.node.id == "hub_header") && self.on_window_header(y) {
            return self.press_header(x, y);
        }
        Vec::new()
    }

    /// Whether the hub's header is that high, and the window's to be moved by.
    fn on_window_header(&self, y: f32) -> bool {
        let caps = self.state.snapshot.capabilities;
        let mut items = self.scene.parts.iter().flat_map(|part| &part.items);
        let header = items.find(|item| item.node.id == "hub_header");
        header.is_some_and(|item| y <= item.rect[1] + item.rect[3])
            && caps.is_native
            && !caps.is_mobile
            && self.state.snapshot.display_mode != DisplayMode::Fullscreen
    }

    /// Presses the window's header: it is moved by it, and pressed twice it is maximized.
    fn press_header(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        let twice = self.header_pressed.is_some_and(|(at, px, py)| {
            self.elapsed_ms.saturating_sub(at) <= 450 && (x - px).hypot(y - py) <= DRAG_AFTER
        });
        self.header_pressed = (!twice).then_some((self.elapsed_ms, x, y));
        vec![if twice {
            UiCommand::WindowToggleMaximize
        } else {
            UiCommand::WindowStartDrag
        }]
    }

    /// Lets go of the left button.
    fn pointer_up(&mut self, x: f32, y: f32) -> Vec<UiCommand> {
        let pressed = self.pressed.take();
        self.dirty = true;
        match std::mem::take(&mut self.drag) {
            Drag::Slider(_) | Drag::Bar(_) => return Vec::new(),
            Drag::Figures(_) => {
                let held = &self.state.stats_overlay;
                return vec![UiCommand::SetStatsOverlay {
                    mode: held.mode.as_u8(),
                    x_frac: held.x_frac,
                    y_frac: held.y_frac,
                }];
            }
            Drag::Handle(_) if self.state.activator.dragging => {
                let held = &mut self.state.activator;
                held.dragging = false;
                return vec![UiCommand::SaveActivatorPosition {
                    x_frac: held.x_frac,
                    y_frac: held.y_frac,
                    edge: held.edge.as_str().to_owned(),
                }];
            }
            // A press the system took back ends nowhere on the window.
            Drag::Handle(_) if x < 0.0 => return Vec::new(),
            Drag::Handle(_) => return self.toggle_beside(),
            Drag::None => {}
        }
        let hit = self
            .scene
            .control_at(x, y)
            .filter(|item| pressed.as_ref() == Some(&item.node.id));
        let Some((node, rect)) = hit.map(|item| (item.node.clone(), item.rect)) else {
            return Vec::new();
        };
        if matches!(node.what, What::Field { .. }) {
            self.state.place_caret_end();
            return Vec::new();
        }
        self.press(&node, rect)
    }

    /// Presses a control by pointer, key, or button.
    fn press(&mut self, node: &Node, rect: Rect) -> Vec<UiCommand> {
        let before = self.state.hub.active_tab;
        let asked = act::press(node, rect, &mut self.state);
        let form = HubTab::PairConnect;
        let opened = self.state.is_in_hub() && self.state.hub.active_tab == form && before != form;
        // Whoever opens the form writes the address next. On a screen that is touched a keyboard
        // would jump up for it.
        if opened && !self.by_finger() && self.last_input_source != InputSource::Gamepad {
            self.write_in("host:url");
        }
        asked
    }

    /// Uses the control with this id, or moves the slider with it, as a screen reader asks.
    fn use_by_name(&mut self, id: &str, at: Option<f32>) -> Vec<UiCommand> {
        let Some((node, rect)) = self
            .scene
            .open()
            .find(|item| item.node.id == id)
            .map(|item| (item.node.clone(), item.rect))
        else {
            return Vec::new();
        };
        self.dirty = true;
        self.focus_on(id.to_owned());
        if let What::Handle { .. } = node.what {
            return self.toggle();
        }
        match at {
            Some(at) => act::slide(&node, at, &mut self.state),
            None => act::press(&node, rect, &mut self.state),
        }
    }

    /// Reads a swipe: down from the top opens, sideways turns the view, down closes.
    fn swipe(&mut self, from: (f32, f32), to: (f32, f32)) -> Vec<UiCommand> {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        if !dx.is_finite() || !dy.is_finite() {
            return Vec::new();
        }
        self.dirty = true;
        let closed = !self.state.dashboard_open && !self.state.is_in_hub();
        if closed {
            let from_top = from.1 <= self.metrics.insets[0] + 64.0;
            return if from_top && dy > 40.0 && dy > dx.abs() {
                self.toggle()
            } else {
                Vec::new()
            };
        }
        if dx.abs() > 60.0 && dx.abs() > dy.abs() * 1.4 {
            let forward = (dx < 0.0) != self.state.locale.is_rtl();
            self.turn_view(if forward { 1 } else { -1 });
        } else if dy > 80.0 && dy > dx.abs() * 1.4 && self.scene.area_at(from.0, from.1).is_none() {
            return self.step_back(false);
        }
        Vec::new()
    }

    /// Opens the interface, or closes it.
    pub fn toggle(&mut self) -> Vec<UiCommand> {
        if self.state.is_in_hub() {
            return Vec::new();
        }
        self.dirty = true;
        let open = !self.state.dashboard_open;
        self.keyboard_captured = open;
        self.hover(None);
        act::open_interface(&mut self.state, open)
    }

    /// Opens the interface, or closes it, for one who goes on in the session. The drawer of Classic
    /// lies beside the stream, whose user types on until a control in it is pressed. The other
    /// looks are walked by key from the first.
    pub fn toggle_beside(&mut self) -> Vec<UiCommand> {
        let out = self.toggle();
        if self.state.active_shell == crate::contract::UiShellId::Classic {
            self.keyboard_captured = false;
        }
        out
    }

    /// Leads the keyboard into the interface, which opens for it, or back to the session. A look
    /// that has the whole window has the keyboard while it is open, and shuts.
    pub fn lead_keyboard(&mut self) -> Vec<UiCommand> {
        if !self.state.dashboard_open || self.look.takes_window(&self.metrics) {
            return self.toggle();
        }
        self.dirty = true;
        if self.keyboard_captured {
            self.release_keyboard_capture();
        } else {
            self.keyboard_captured = true;
        }
        Vec::new()
    }

    /// Shuts the interface as the page goes to a mode whose user is in the session.
    pub fn fold(&mut self) -> Vec<UiCommand> {
        if !self.state.dashboard_open || self.state.is_in_hub() {
            return Vec::new();
        }
        let out = self.toggle();
        // What is gone takes no press from here on.
        self.rebuild();
        out
    }

    /// Takes one key.
    fn key(&mut self, key: KeyCode, mods: Modifiers) -> Vec<UiCommand> {
        let chord = mods.ctrl && mods.shift;
        if chord && matches!(key, KeyCode::Char('m' | 'M')) {
            return self.toggle();
        }
        self.dirty = true;
        // Over a session that has the keyboard the chord is the session's, whose editors open their
        // own palette with it.
        let shown = self.state.dashboard_open || self.state.is_in_hub();
        if chord && shown && matches!(key, KeyCode::Char('p' | 'P')) {
            return act::named("modal:palette", [0.0; 4], &mut self.state);
        }
        self.keyboard_captured |= self.state.dashboard_open;
        if self.state.editing.is_some()
            && let Some(out) = self.edit_key(key, mods)
        {
            return out;
        }
        match key {
            KeyCode::Escape => return self.step_back(false),
            KeyCode::Tab => self.turn_focus(!mods.shift),
            KeyCode::ArrowUp | KeyCode::ArrowDown | KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                if let Some(dir) = key.to_nav_dir() {
                    return self.arrow(dir);
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let up = key == KeyCode::PageUp;
                if let Some(id) = self.focused_slider()
                    && let Some(node) = self.scene.find(&id).map(|item| item.node.clone())
                {
                    return act::leap(&node, up, &mut self.state);
                }
                let [x, y, w, h] = self.metrics.safe_rect();
                let step = h * 0.7 * if up { -1.0 } else { 1.0 };
                let at = self
                    .focused_id
                    .as_ref()
                    .and_then(|id| self.scene.area_of(id))
                    .map_or([x, y, w, h], |area| area.view);
                self.scroll(at[0] + at[2] * 0.5, at[1] + at[3] * 0.5, step);
            }
            KeyCode::Home | KeyCode::End => {
                let to = if key == KeyCode::Home { 0.0 } else { 1.0 };
                if let Some(id) = self.focused_slider() {
                    return self.use_by_name(&id, Some(to));
                }
                let ids: Vec<String> = self.reachable().into_iter().map(|c| c.id).collect();
                if let Some(id) = if to == 0.0 { ids.first() } else { ids.last() } {
                    self.focus_on(id.clone());
                }
            }
            KeyCode::Enter | KeyCode::Space => return self.use_focused(),
            _ => {}
        }
        Vec::new()
    }

    /// A key while a field is written in, or `None` where the key means what it does elsewhere.
    fn edit_key(&mut self, key: KeyCode, mods: Modifiers) -> Option<Vec<UiCommand>> {
        let command = mods.ctrl || mods.meta;
        let state = &mut self.state;
        match key {
            KeyCode::Char('a' | 'A') if command => state.select_all(),
            KeyCode::Char('c' | 'C') if command => {
                return Some(
                    state
                        .copy_selection()
                        .map(UiCommand::CopyText)
                        .into_iter()
                        .collect(),
                );
            }
            KeyCode::Char('x' | 'X') if command => {
                let out = state
                    .copy_selection()
                    .map(UiCommand::CopyText)
                    .into_iter()
                    .collect();
                state.erase(false, false);
                return Some(out);
            }
            KeyCode::Char(c) if !command && !mods.alt => {
                state.type_text(c.encode_utf8(&mut [0; 4]))
            }
            KeyCode::Space => state.type_text(" "),
            KeyCode::Slash if !command => state.type_text("/"),
            KeyCode::Backquote if !command => state.type_text("`"),
            KeyCode::Backspace => state.erase(false, command),
            KeyCode::Delete => state.erase(true, command),
            KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                let forward = (key == KeyCode::ArrowRight) != state.locale.is_rtl();
                state.move_caret(forward, command, mods.shift);
            }
            KeyCode::Home => state.move_caret_to(false, mods.shift),
            KeyCode::End => state.move_caret_to(true, mods.shift),
            KeyCode::Enter => return Some(self.use_focused()),
            _ => return None,
        }
        Some(Vec::new())
    }

    /// The slider that has the focus.
    fn focused_slider(&self) -> Option<String> {
        let item = self.scene.find(self.focused_id.as_ref()?)?;
        matches!(item.node.what, What::Slider { .. }).then(|| item.node.id.clone())
    }

    /// Takes one arrow: along a slider it moves the slider, elsewhere the focus.
    fn arrow(&mut self, dir: NavDir) -> Vec<UiCommand> {
        let along = match dir {
            NavDir::Left => Some(-1.0),
            NavDir::Right => Some(1.0),
            NavDir::Up | NavDir::Down => None,
        };
        if let (Some(along), Some(id)) = (along, self.focused_slider())
            && let Some(node) = self.scene.find(&id).map(|item| item.node.clone())
        {
            let along = if self.state.locale.is_rtl() {
                -along
            } else {
                along
            };
            return act::step(&node, along, &mut self.state);
        }
        self.move_focus(dir);
        Vec::new()
    }

    /// Takes one button of a gamepad.
    fn pad(&mut self, button: PadButton) -> Vec<UiCommand> {
        self.dirty = true;
        match button {
            PadButton::Guide => return self.toggle(),
            PadButton::East => return self.step_back(false),
            PadButton::South => return self.use_focused(),
            PadButton::L1 => self.turn_view(-1),
            PadButton::R1 => self.turn_view(1),
            _ => {
                if let Some(dir) = button.to_nav_dir() {
                    return self.arrow(dir);
                }
            }
        }
        Vec::new()
    }

    /// Closes what is in front; with nothing open over it, the interface. `beside` is a press
    /// beside it, which leaves alone what only a key steps out of.
    fn step_back(&mut self, beside: bool) -> Vec<UiCommand> {
        self.dirty = true;
        let state = &mut self.state;
        if !state.open_list.is_empty() {
            state.open_list.clear();
        } else if state.certificate.is_some() {
            // Beside the question nothing is answered either.
            if !beside {
                return vec![act::refuse_certificate()];
            }
        } else if state.link.is_some() {
            if !beside {
                return vec![act::refuse_link()];
            }
        } else if state.home_ask.is_some() {
            if !beside {
                return vec![act::leave_home()];
            }
        } else if let Some(asked) = state.file_prompts.first() {
            // An application waits for the answer: beside its question nothing is answered.
            if !beside {
                let id = asked.id.clone();
                return vec![UiCommand::AnswerFilePrompt {
                    id,
                    answer: "cancel".to_owned(),
                }];
            }
        } else if state.screen_placement.open {
            state.screen_placement.open = false;
        } else if state.modal == ModalKind::Apps && state.apps.selected_app.is_some() && !beside {
            state.apps.selected_app = None;
        } else if state.modal == ModalKind::Files && state.files.new_folder_open && !beside {
            state.files.new_folder_open = false;
        } else if state.modal != ModalKind::None {
            state.modal = ModalKind::None;
        } else if !state.asked.is_empty() {
            state.asked.clear();
        } else if state.is_in_hub() {
            if matches!(
                state.snapshot.status,
                ConnectionStatus::Connected | ConnectionStatus::Reconnecting
            ) {
                return act::named("hub:resume", [0.0; 4], state);
            }
        } else if state.drawer_open && !beside {
            state.drawer_open = false;
        } else if state.dashboard_open {
            return self.toggle();
        }
        Vec::new()
    }

    /// Shows the view `by` tabs on.
    fn turn_view(&mut self, by: i32) {
        self.dirty = true;
        if self.state.is_in_hub() {
            const TABS: [HubTab; 4] = [
                HubTab::DirectHosts,
                HubTab::SealSkinApps,
                HubTab::RunningSessions,
                HubTab::PairConnect,
            ];
            let at = self.state.hub.active_tab.index() as i32 + by;
            self.state.hub.active_tab = TABS[at.rem_euclid(4) as usize];
            return;
        }
        let views = View::available(&self.state);
        let now = View::current(&self.state);
        if let Some(at) = views.iter().position(|(_, view)| *view == now) {
            self.state.active_tab =
                views[(at as i32 + by).rem_euclid(views.len() as i32) as usize].0;
        }
    }

    /// The controls the focus can go to, in reading order.
    pub fn reachable(&self) -> Vec<FocusCandidate> {
        self.scene
            .open()
            .filter(|item| item.node.is_control() && !item.node.disabled)
            .map(|item| FocusCandidate {
                id: item.node.id.clone(),
                rect: item.rect,
            })
            .collect()
    }

    /// Gives a control the focus and scrolls it into sight.
    fn focus_on(&mut self, id: String) {
        if let (Some(area), Some(item)) = (self.scene.area_of(&id), self.scene.find(&id)) {
            let (top, foot) = (item.rect[1], item.rect[1] + item.rect[3]);
            let [_, y, _, h] = area.view;
            let by = if top < y + 12.0 {
                top - y - 12.0
            } else {
                (foot - y - h + 12.0).max(0.0)
            };
            if let Some(axis) = self.scrolls.get_mut(area.id) {
                axis.overscroll.reset();
                axis.pos = (axis.pos + by).clamp(0.0, axis.max);
            }
        }
        self.focused_id = Some(id);
        self.dirty = true;
        self.sync_editing();
    }

    /// Moves the focus to the nearest control in a direction.
    fn move_focus(&mut self, dir: NavDir) {
        let all = self.reachable();
        let Some(from) = self
            .focused_id
            .as_ref()
            .and_then(|id| all.iter().find(|c| c.id == *id))
            .map(|c| c.rect)
        else {
            if let Some(first) = all.into_iter().next() {
                self.focus_on(first.id);
            }
            return;
        };
        if let Some(next) = find_next_focus(from, dir, &all) {
            self.focus_on(all[next].id.clone());
        }
    }

    /// Moves the focus to the next control, or the one before, in reading order.
    fn turn_focus(&mut self, forward: bool) {
        let all = self.reachable();
        if all.is_empty() {
            return;
        }
        let at = self
            .focused_id
            .as_ref()
            .and_then(|id| all.iter().position(|c| c.id == *id));
        let next = match (at, forward) {
            (Some(at), true) => (at + 1) % all.len(),
            (Some(at), false) => (at + all.len() - 1) % all.len(),
            (None, true) => 0,
            (None, false) => all.len() - 1,
        };
        self.focus_on(all[next].id.clone());
    }

    /// Uses the control that has the focus.
    fn use_focused(&mut self) -> Vec<UiCommand> {
        let Some((node, rect)) = self
            .focused_id
            .as_ref()
            .and_then(|id| self.scene.find(id))
            .map(|item| (item.node.clone(), item.rect))
        else {
            return Vec::new();
        };
        match (&node.what, &node.act) {
            (What::Handle { .. }, _) => self.toggle(),
            (_, Act::None) => Vec::new(),
            _ => self.press(&node, rect),
        }
    }

    /// Whether what a point is on has a surface of its own.
    pub fn is_covered_at(&self, x: f32, y: f32) -> bool {
        self.scene
            .part_at(x, y)
            .is_some_and(|part| part.ground != Ground::Bare)
    }
}
