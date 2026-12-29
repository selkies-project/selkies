/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the hub says of the folder everything is kept in, and its two buttons: one moves all of it
//! beside the program, the other removes it. Either is done once the program has ended and nothing
//! of it writes there any more ([`crate::kept::Leaving`]).

use std::path::Path;

use selkies_ui::contract::UiCommand;
use selkies_ui::state::{KeptPlace, ToastLevel};

use super::FrontController;
use crate::kept::{Leaving, Place, Refused};

/// What the tools of the page that are this module's begin with.
pub(super) const TOOL: &str = "kept:";

impl FrontController {
    /// Has the hub show where everything is kept, on a computer.
    pub fn tell_place(&mut self, place: &Place) {
        let text = |path: &Path| path.display().to_string();
        let caps = self.ui.state.snapshot.capabilities;
        let folder = place.folder.as_deref();
        self.ui.state.kept = folder
            .filter(|_| self.vault.keeps() && !caps.is_mobile)
            .map(|folder| KeptPlace {
                folder: text(folder),
                beside: place.offered.as_deref().map(text),
                refused: place.refused.as_ref().map(|(folder, _)| text(folder)),
                from_internet: matches!(&place.refused, Some((_, Refused::Internet(_)))),
            });
        self.beside.clone_from(&place.offered);
        self.ui.mark_dirty();
    }

    /// Ends the program to do what a button of the card says, unless another client is at the folder.
    pub(super) fn leave_kept(&mut self, tool: &str) {
        let leaving = match tool {
            "forget" => Some(Leaving::Forget),
            "beside" => self.beside.clone().map(Leaving::Move),
            _ => None,
        };
        if leaving.is_none() || self.ui.state.kept.is_none() {
            return;
        }
        self.ui.state.asked.clear();
        self.ui.mark_dirty();
        if self.vault.is_shared() {
            let words = self.ui.state.translator().t("client.keptShared").to_owned();
            self.ui.state.push_toast(ToastLevel::Warn, words, 10_000);
            return;
        }
        self.leaving = leaving;
        self.execute_ui_command(UiCommand::WindowClose);
    }

    /// What is to be done with everything that is kept once the program has ended.
    #[must_use]
    pub fn leaving(&self) -> Option<Leaving> {
        self.leaving.clone()
    }
}

#[cfg(test)]
mod tests {
    use selkies_ui::contract::ClientCapabilities;
    use selkies_ui::input::ViewportPreset;

    use super::super::WindowAction;
    use super::super::tests::TempDirGuard;
    use super::*;
    use crate::kept::Held;
    use crate::vault::ClientVault;

    fn front(dir: &TempDirGuard, place: &Place) -> FrontController {
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let can = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, can).expect("create front controller");
        front.tell_place(place);
        front
    }

    fn press(front: &mut FrontController, tool: &str) -> bool {
        front.pending_actions.clear();
        front.execute_ui_command(UiCommand::PageTool(tool.to_owned()));
        let closes = |action: &WindowAction| matches!(action, WindowAction::RequestClose);
        front.pending_actions.iter().any(closes)
    }

    #[test]
    fn a_button_ends_the_program_and_says_what_is_left_to_do() {
        let dir = TempDirGuard::new("keeping");
        let beside = dir.0.join("beside");
        let mut place = Place {
            folder: Some(dir.0.clone()),
            offered: Some(beside.clone()),
            refused: None,
        };
        let mut front = front(&dir, &place);
        let kept = front.ui.state.kept.clone().expect("told");
        assert_eq!(kept.folder, dir.0.display().to_string());
        assert_eq!(kept.beside, Some(beside.display().to_string()));
        assert!(press(&mut front, "kept:beside"));
        assert_eq!(front.leaving(), Some(Leaving::Move(beside)));
        assert!(press(&mut front, "kept:forget"));
        assert_eq!(front.leaving(), Some(Leaving::Forget));

        front.leaving = None;
        place.offered = None;
        front.tell_place(&place);
        assert!(!press(&mut front, "kept:beside"), "it was not offered");
        let other = Held::on(&dir.0);
        assert!(!press(&mut front, "kept:forget"), "another client runs");
        assert_eq!(front.leaving(), None);
        drop(other);
        assert!(press(&mut front, "kept:forget"));
    }

    #[test]
    fn a_run_that_keeps_nothing_says_nothing_of_a_folder() {
        let vault = ClientVault::of_this_run().expect("a vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let can = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, can).expect("create front controller");
        front.tell_place(&Place::default());
        assert_eq!(front.ui.state.kept, None);
        assert!(!press(&mut front, "kept:forget"));
    }
}
