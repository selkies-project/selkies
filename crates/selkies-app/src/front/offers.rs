/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The buttons of the notices.
//!
//! A notice comes over the picture when the server's word brings it, and moves those below it down.
//! A server that has its user click at a place of the picture could so have the click be a yes to its
//! question for the microphone. A press counts once the button has been where it is for a moment
//! ([`READ`]); one before that does nothing, and the button stays.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use selkies_ui::input::UiInput;
use selkies_ui::layout::{Placed, Scene};

/// How long a button is in its place before a press can be meant for it.
const READ: Duration = Duration::from_millis(500);

/// The buttons of the notices there are, each with its place and since when it is there.
#[derive(Debug, Default)]
pub(super) struct Offers(BTreeMap<String, ([f32; 4], Instant)>);

/// Whether `item` is a button of a notice.
fn is_offer(item: &Placed) -> bool {
    let id = &item.node.id;
    item.node.is_control() && (id.starts_with("toast:") || id.starts_with("notice:"))
}

impl Offers {
    /// Takes in what is on the screen.
    pub(super) fn look(&mut self, scene: &Scene, now: Instant) {
        let before = std::mem::take(&mut self.0);
        self.0 = scene
            .items()
            .filter(|item| is_offer(item))
            .map(|item| {
                let stood = before.get(&item.node.id);
                let stood = stood.filter(|(place, _)| *place == item.rect);
                let since = stood.map_or(now, |(_, since)| *since);
                (item.node.id.clone(), (item.rect, since))
            })
            .collect();
    }

    /// Whether `input` presses a button that has only just come to its place.
    pub(super) fn is_too_soon(&self, input: &UiInput, scene: &Scene, now: Instant) -> bool {
        let (UiInput::PointerDown { x, y, .. } | UiInput::TouchTap { x, y }) = input else {
            return false;
        };
        let pressed = scene.control_at(*x, *y).filter(|item| is_offer(item));
        pressed.is_some_and(|item| {
            let stood = self.0.get(&item.node.id);
            stood.is_none_or(|(place, since)| *place != item.rect || now < *since + READ)
        })
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::input::MouseButton;

    use super::*;
    use crate::front::heard::tests::Desk;

    /// Clicks where the one offer there is stands now, and returns whether the microphone is on.
    fn click(desk: &mut Desk) -> bool {
        let button = desk.front.ui.scene().items().find(|item| is_offer(item));
        let [x, y, w, h] = button.expect("an offer").rect;
        let (x, y, button) = (x + w / 2.0, y + h / 2.0, MouseButton::Left);
        for input in [
            UiInput::PointerDown { x, y, button },
            UiInput::PointerUp { x, y, button },
        ] {
            desk.front.handle_ui_input(&input);
        }
        desk.front.ui.state.on("microphone_enabled")
    }

    #[test]
    fn a_click_is_no_answer_to_a_question_that_came_or_moved_under_it() {
        let mut desk = Desk::new("offers");
        let says = |desk: &mut Desk, text: &str| {
            desk.front.handle_control_text(text);
            desk.front.ui.rebuild();
            desk.front.poll_session_events();
        };
        says(&mut desk, "CAPTURE_DEMAND microphone 1");
        assert!(!click(&mut desk), "it has only just come");
        std::thread::sleep(READ);
        // A newer notice moves it down, to where the pointer may be.
        says(&mut desk, r#"system,{"action":"command_error,no"}"#);
        assert!(!click(&mut desk), "it has only just moved");
        std::thread::sleep(READ);
        says(&mut desk, "CONNECTION ok");
        assert!(click(&mut desk), "its user has seen it");
    }
}
