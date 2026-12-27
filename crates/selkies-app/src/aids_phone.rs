/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The place of [`crate::aids`] on a phone, whose picker, wishes, media keys, and screen reader are asked for
//! through its own frameworks, which the client does not do yet: nothing is picked, and nothing is
//! told.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use selkies_ui::access::Words;
use selkies_ui::contract::UiCommand;
use selkies_ui::input::UiInput;
use selkies_ui::state::{FilePrompt, MediaPlayerInfo};
use tokio::runtime::Runtime;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::Window;

/// What files are picked for.
pub enum Wanted {
    /// To go into this folder of the session.
    Folder(String),
    /// For an application's dialog.
    Dialog(FilePrompt),
    /// To open in the workspace, one alone.
    ToOpen,
}

/// Answers every question at once with nothing, so that no application waits.
pub struct Picker {
    tx: Sender<Wanted>,
    rx: Receiver<Wanted>,
    wake: EventLoopProxy<()>,
}

impl Picker {
    /// A picker for the window's loop.
    pub fn new(wake: EventLoopProxy<()>) -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, wake }
    }

    /// Takes a question.
    pub fn ask(&self, wanted: Wanted, _window: Option<&Window>, _runtime: &Runtime) {
        let _ = self.tx.send(wanted);
        let _ = self.wake.send_event(());
    }

    /// Its answer.
    pub fn take(&self) -> Option<(Wanted, Vec<PathBuf>)> {
        self.rx.try_recv().ok().map(|wanted| (wanted, Vec::new()))
    }
}

/// How the user asked the system to go easy on them.
#[derive(Clone, Copy, Debug)]
pub struct Wish {
    /// Whether nothing is to move that need not.
    pub less_motion: bool,
    /// Whether there is to be more contrast.
    pub more_contrast: bool,
    /// Whether less is to be seen through.
    pub less_glass: bool,
}

/// Hears of no wishes.
pub struct Wishes;

impl Wishes {
    /// For the window's loop.
    pub fn new(_wake: EventLoopProxy<()>) -> Self {
        Self
    }

    /// Nothing.
    pub const fn take(&self) -> Option<Wish> {
        None
    }
}

/// Shows no player.
pub struct MediaKeys;

impl MediaKeys {
    /// For the window's loop.
    pub fn new(_wake: EventLoopProxy<()>) -> Self {
        Self
    }

    /// Shows nothing.
    pub const fn show(&self, _: Option<&MediaPlayerInfo>, _: Option<&Window>) {}

    /// Asks for nothing.
    pub const fn take(&self) -> Vec<UiCommand> {
        Vec::new()
    }
}

/// Tells nobody.
pub struct Voice;

impl Voice {
    /// For a window.
    pub fn new(_: &ActiveEventLoop, _: &Window, _: &EventLoopProxy<()>) -> Self {
        Self
    }

    /// Passes on nothing.
    pub const fn window_event(&self, _: &Window, _: &WindowEvent) {}

    /// Asks for nothing.
    pub fn exchange(&self, _: &Window, _: &str, _: impl FnOnce() -> Words) -> Vec<UiInput> {
        Vec::new()
    }
}
