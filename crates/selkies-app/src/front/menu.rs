/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The hub's switch for the program's place in a Linux desktop, where nothing else puts it: what
//! `--register-handlers` and `--unregister-handlers` do.

use selkies_ui::state::{PageTool, ToastLevel};
use tokio::sync::mpsc;

use super::{FrontController, FrontMode, tells};
use crate::handlers::{
    HandlerOptions, is_registered, register_linux_handler, unregister_linux_handler,
};

/// The switch, a tool of the program's own.
pub(super) const SWITCH: &str = "menu_entry";

#[derive(Debug)]
pub(super) struct Menu {
    options: HandlerOptions,
    /// Whether the desktop has it, or `None` where this is no Linux desktop.
    on: Option<bool>,
    /// What came of the last turn, which asks the desktop's own programs and may take a moment.
    comes: Option<mpsc::Receiver<Result<(), String>>>,
}

impl Default for Menu {
    fn default() -> Self {
        let options = HandlerOptions::default();
        // A test has no say in the desktop it runs on.
        let here = cfg!(all(target_os = "linux", not(test)));
        Self {
            on: here.then(|| is_registered(&options)),
            options,
            comes: None,
        }
    }
}

impl FrontController {
    /// The switch for the hub, on Linux.
    pub(super) fn menu_tools(&self) -> Vec<PageTool> {
        let on = self.menu.on.filter(|_| self.mode == FrontMode::Hub);
        let tool = on.map(|on| PageTool {
            card: "newer".to_owned(),
            id: SWITCH.to_owned(),
            name: self.ui.state.translator().t("client.menuLabel").to_owned(),
            on: Some(on),
            own: false,
        });
        tool.into_iter().collect()
    }

    /// Turns the switch by the user's hand, once what it did before is done.
    pub(super) fn turn_menu(&mut self) {
        let (Some(on), None) = (self.menu.on, &self.menu.comes) else {
            return;
        };
        self.menu.on = Some(!on);
        let (tells, comes) = tells::channel(1, &self.painter);
        self.menu.comes = Some(comes);
        let options = self.menu.options.clone();
        self.runtime.spawn_blocking(move || {
            let turn = if on {
                unregister_linux_handler
            } else {
                register_linux_handler
            };
            let done =
                turn(&options).map(|report| log::info!(target: "front", "{}", report.summary));
            let _ = tells.try_send(done.map_err(|error| error.to_string()));
        });
    }

    /// Shows the switch as it came out, and says why where it did not turn.
    pub fn tend_menu(&mut self) {
        let Some(comes) = &mut self.menu.comes else {
            return;
        };
        let done = match comes.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => return,
            Err(mpsc::error::TryRecvError::Disconnected) => Ok(()),
            Ok(done) => done,
        };
        self.menu.comes = None;
        self.menu.on = Some(is_registered(&self.menu.options));
        if let Err(error) = done {
            log::warn!(target: "front", "the desktop's menu and links stay as they are: {error}");
            self.notice(ToastLevel::Error, "client.failed", &error);
        }
        self.ui.mark_dirty();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use selkies_ui::contract::{ClientCapabilities, UiCommand};
    use selkies_ui::input::ViewportPreset;

    use super::super::tests::TempDirGuard;
    use super::*;
    use crate::vault::ClientVault;

    fn front(dir: &TempDirGuard) -> FrontController {
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let metrics = ViewportPreset::Desktop720p.metrics();
        let can = ClientCapabilities::desktop_native();
        let mut front = FrontController::new(vault, metrics, can).expect("create front controller");
        front.menu.options = HandlerOptions {
            applications_dir: Some(dir.0.join("applications")),
            executable: Some(PathBuf::from("/opt/selkies-client")),
            dry_run: true,
        };
        front.menu.on = Some(false);
        front
    }

    /// Presses the switch, and gives what it shows once that is done.
    fn press(front: &mut FrontController) -> Option<bool> {
        front.execute_ui_command(UiCommand::PageTool(SWITCH.to_owned()));
        let until = Instant::now() + Duration::from_secs(10);
        while front.menu.comes.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            front.tend_menu();
        }
        front.menu_tools().first().and_then(|tool| tool.on)
    }

    #[test]
    fn the_hubs_switch_puts_the_program_into_the_menu_and_takes_it_out() {
        let dir = TempDirGuard::new("menu");
        let mut front = front(&dir);
        let entry = dir.0.join("applications/selkies-client.desktop");
        assert_eq!(press(&mut front), Some(true));
        assert!(entry.exists());
        assert_eq!(press(&mut front), Some(false));
        assert!(!entry.exists());
        front.mode = FrontMode::Streaming;
        assert!(front.menu_tools().is_empty(), "it is the hub's");
    }

    #[test]
    fn a_switch_that_could_not_turn_says_why() {
        let dir = TempDirGuard::new("menu-refused");
        let mut front = front(&dir);
        std::fs::write(dir.0.join("applications"), "").expect("a file in its place");
        let notices = front.ui.state.toasts.len();
        assert_eq!(press(&mut front), Some(false));
        assert_eq!(front.ui.state.toasts.len(), notices + 1);
    }
}
