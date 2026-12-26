/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The interface in the system's accessibility tree.
//!
//! What the interface says of itself ([`Words`]) becomes nodes of the system's own tree, which a
//! screen reader walks as it does any program's. Nothing is made while none is running. What a
//! screen reader does arrives on a thread of the system's, wakes the window loop, and is carried
//! out there as the interface's own input.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use accesskit::{
    Action, ActionData, ActionHandler, ActionRequest, ActivationHandler, Affine,
    DeactivationHandler, HasPopup, Live, Node, NodeId, Rect, Role, Toggled, TreeId, TreeInfo,
    TreeUpdate,
};
use accesskit_winit::Adapter;
use selkies_ui::access::{self, Said, Words};
use selkies_ui::input::{KeyCode, Modifiers, UiInput};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::Window;

/// The window, which everything is in.
const WINDOW: NodeId = NodeId(0);

/// What a slider's track is divided in, as a screen reader counts it.
const STEPS: f64 = 100.0;

/// The node of a control: the same for the same id in every update.
fn node_id(id: &str) -> NodeId {
    let mut hasher = DefaultHasher::new();
    id.hash(&mut hasher);
    NodeId(hasher.finish().max(1))
}

const fn role(said: &Said) -> Role {
    match said.role {
        access::Role::Region => Role::Region,
        access::Role::Dialog => Role::Dialog,
        access::Role::Group => Role::Group,
        access::Role::Heading => Role::Heading,
        access::Role::Text => Role::Label,
        access::Role::Alert => Role::Status,
        access::Role::Image => Role::Image,
        access::Role::Button | access::Role::Toggle => Role::Button,
        access::Role::Switch => Role::Switch,
        access::Role::Slider => Role::Slider,
        access::Role::Choice => Role::RadioGroup,
        access::Role::Pick => Role::RadioButton,
        access::Role::Select => Role::ComboBox,
        access::Role::Tab => Role::Tab,
        access::Role::Field => Role::TextInput,
    }
}

/// One node with what is said of it, without what is in it.
fn node(said: &Said) -> Node {
    let mut node = Node::new(role(said));
    let [x, y, w, h] = said.rect.map(f64::from);
    node.set_bounds(Rect::new(x, y, x + w, y + h));
    if said.role == access::Role::Text {
        // The words of a text are its value.
        let words = [said.name.as_str(), said.value.as_str()];
        node.set_value(words.map(str::trim).join(" ").trim());
    } else {
        node.set_label(said.name.as_str());
        if !said.value.is_empty() {
            node.set_value(said.value.as_str());
        }
    }
    if !said.hint.is_empty() {
        node.set_description(said.hint.as_str());
    }
    match (said.role, said.on) {
        (access::Role::Tab, Some(on)) => node.set_selected(on),
        (_, Some(on)) => node.set_toggled(if on { Toggled::True } else { Toggled::False }),
        (_, None) => {}
    }
    if let Some(at) = said.at {
        node.set_numeric_value((f64::from(at) * STEPS).round());
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(STEPS);
        node.set_numeric_value_step(1.0);
    }
    match said.role {
        access::Role::Alert => node.set_live(Live::Polite),
        access::Role::Dialog => node.set_modal(),
        access::Role::Select => node.set_has_popup(HasPopup::Listbox),
        _ => {}
    }
    if said.disabled {
        node.set_disabled();
    } else if said.usable {
        node.add_action(Action::Focus);
        node.add_action(Action::Click);
        if said.at.is_some() {
            node.add_action(Action::SetValue);
            node.add_action(Action::Increment);
            node.add_action(Action::Decrement);
        }
    }
    node
}

/// The whole tree of a window called `title` whose pixels are `scale` to a logical one.
fn tree(words: &Words, title: &str, scale: f64) -> TreeUpdate {
    let mut window = Node::new(Role::Window);
    window.set_label(title);
    window.set_transform(Affine::scale(scale));
    let mut nodes = vec![(WINDOW, window)];
    let mut within = vec![Vec::new()];
    // The nodes a next one may be in, each with its depth.
    let mut open = vec![(None, 0_usize)];
    let mut met = BTreeSet::from([WINDOW]);
    for said in &words.said {
        let id = node_id(&said.id);
        if !met.insert(id) {
            continue;
        }
        while open.len() > 1
            && open
                .last()
                .is_some_and(|(depth, _)| *depth >= Some(said.depth))
        {
            open.pop();
        }
        let parent = open.last().map_or(0, |(_, at)| *at);
        within[parent].push(id);
        open.push((Some(said.depth), nodes.len()));
        nodes.push((id, node(said)));
        within.push(Vec::new());
    }
    for ((_, node), inside) in nodes.iter_mut().zip(within) {
        node.set_children(inside);
    }
    let focus = words.focus.as_deref().map(node_id);
    TreeUpdate {
        nodes,
        tree: Some(TreeInfo::new(WINDOW)),
        tree_id: TreeId::ROOT,
        focus: focus.filter(|id| met.contains(id)).unwrap_or(WINDOW),
    }
}

/// What a screen reader asked for, as the interface's inputs.
fn inputs(request: &ActionRequest, words: &Words) -> Vec<UiInput> {
    let Some(said) = words
        .said
        .iter()
        .find(|said| node_id(&said.id) == request.target_node)
    else {
        return Vec::new();
    };
    let id = said.id.clone();
    let along = |key| {
        let mods = Modifiers::NONE;
        vec![
            UiInput::FocusOn { id: id.clone() },
            UiInput::KeyPress { key, mods },
        ]
    };
    match (request.action, &request.data) {
        (Action::Click, _) => vec![UiInput::Use { id }],
        (Action::Focus, _) => vec![UiInput::FocusOn { id }],
        (Action::Increment, _) => along(KeyCode::ArrowRight),
        (Action::Decrement, _) => along(KeyCode::ArrowLeft),
        (Action::SetValue, Some(ActionData::NumericValue(value))) => {
            let at = (value / STEPS).clamp(0.0, 1.0) as f32;
            vec![UiInput::SlideTo { id, at }]
        }
        _ => Vec::new(),
    }
}

/// What the system calls from threads of its own.
struct Ear {
    asked: Sender<ActionRequest>,
    fresh: Arc<AtomicBool>,
    wake: EventLoopProxy<()>,
}

impl ActivationHandler for Ear {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.fresh.store(true, Ordering::Release);
        let _ = self.wake.send_event(());
        None
    }
}

impl ActionHandler for Ear {
    fn do_action(&mut self, request: ActionRequest) {
        let _ = self.asked.send(request);
        let _ = self.wake.send_event(());
    }
}

impl DeactivationHandler for Ear {
    fn deactivate_accessibility(&mut self) {}
}

/// Tells the system's screen reader of the interface, and hears what it does.
pub struct Voice {
    adapter: Adapter,
    asked: Receiver<ActionRequest>,
    /// Whether a screen reader has come that was told nothing yet.
    fresh: Arc<AtomicBool>,
    told: Option<Words>,
}

impl Voice {
    /// Joins a window that is not shown yet to the system's tree.
    pub fn new(event_loop: &ActiveEventLoop, window: &Window, wake: &EventLoopProxy<()>) -> Self {
        let (tx, asked) = channel();
        let fresh = Arc::new(AtomicBool::new(false));
        let ear = || Ear {
            asked: tx.clone(),
            fresh: Arc::clone(&fresh),
            wake: wake.clone(),
        };
        let adapter = Adapter::with_direct_handlers(event_loop, window, ear(), ear(), ear());
        Self {
            adapter,
            asked,
            fresh,
            told: None,
        }
    }

    /// Passes on an event of the window.
    pub fn window_event(&mut self, window: &Window, event: &WindowEvent) {
        self.adapter.process_event(window, event);
    }

    /// Tells what changed, if a screen reader is there, and returns what it asked for.
    pub fn exchange(
        &mut self,
        window: &Window,
        title: &str,
        words: impl FnOnce() -> Words,
    ) -> Vec<UiInput> {
        let Self {
            adapter,
            asked,
            fresh,
            told,
        } = self;
        adapter.update_if_active(|| {
            let words = words();
            let first = fresh.swap(false, Ordering::AcqRel);
            let same = !first && told.as_ref() == Some(&words);
            let mut update = tree(&words, title, window.scale_factor());
            if same {
                update.nodes.clear();
                update.tree = None;
            }
            *told = Some(words);
            update
        });
        let known = told.as_ref();
        let requests = asked.try_iter();
        requests
            .filter_map(|request| Some(inputs(&request, known?)))
            .flatten()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::runtime::SelkiesUi;

    use super::*;

    #[test]
    fn every_node_is_in_one_other_and_all_are_in_the_window() {
        let words = SelkiesUi::demo_desktop().words();
        let update = tree(&words, "Selkies", 2.0);
        let mut inside: Vec<NodeId> = Vec::new();
        for (_, node) in &update.nodes {
            inside.extend(node.children());
        }
        let once: BTreeSet<NodeId> = inside.iter().copied().collect();
        assert_eq!(once.len(), inside.len());
        assert_eq!(once.len(), update.nodes.len() - 1);
        assert_eq!(update.nodes.len(), words.said.len() + 1);
    }

    #[test]
    fn a_screen_reader_moves_a_slider_and_presses_a_button() {
        let words = SelkiesUi::demo_desktop().words();
        let ask = |role, action, data| {
            let said = words
                .said
                .iter()
                .find(|said| said.role == role && said.usable);
            let said = said.expect("there is one");
            let request = ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node: node_id(&said.id),
                data,
            };
            (said.id.clone(), inputs(&request, &words))
        };
        let half = Some(ActionData::NumericValue(50.0));
        let (id, slid) = ask(access::Role::Slider, Action::SetValue, half);
        assert_eq!(slid, [UiInput::SlideTo { id, at: 0.5 }]);
        let (id, used) = ask(access::Role::Button, Action::Click, None);
        assert_eq!(used, [UiInput::Use { id }]);
    }
}
