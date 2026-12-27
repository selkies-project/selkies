/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The place of [`crate::aids`] on a phone. Files are picked in its own picker
//! ([`crate::picker_phone`]). Its wishes, media keys, and screen reader are asked for through its own
//! frameworks, which the client does not do yet: nothing is told.

use std::sync::mpsc::{Receiver, Sender, channel};

use selkies_ui::access::Words;
use selkies_ui::contract::UiCommand;
use selkies_ui::input::UiInput;
use selkies_ui::state::{FilePrompt, MediaPlayerInfo};
use tokio::runtime::Runtime;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::Window;

use crate::picked::PickedFile;
use crate::picker_phone::{Kind, pick};

/// What files are picked for.
pub enum Wanted {
    /// To go into this folder of the session.
    Folder(String),
    /// For an application's dialog.
    Dialog(FilePrompt),
    /// To open in the workspace, one alone.
    ToOpen,
}

/// What was picked, and what for.
type Picked = (Wanted, Vec<PickedFile>);

/// The phone's own picker of files. It has none for a folder, which is answered with nothing at once,
/// so that no application waits.
pub struct Picker {
    tx: Sender<Picked>,
    rx: Receiver<Picked>,
    wake: EventLoopProxy<()>,
}

impl Picker {
    /// A picker for the window's loop.
    pub fn new(wake: EventLoopProxy<()>) -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, wake }
    }

    /// Asks the user for files, or for a place to save one.
    pub fn ask(&self, wanted: Wanted, _title: &str, window: Option<&Window>, _runtime: &Runtime) {
        let (kind, name) = match &wanted {
            Wanted::Dialog(asked) if asked.save => (place(), asked.name.clone()),
            Wanted::Dialog(asked) if asked.directory => (None, String::new()),
            Wanted::Dialog(FilePrompt {
                multiple: false, ..
            })
            | Wanted::ToOpen => (Some(Kind::One), String::new()),
            Wanted::Dialog(_) | Wanted::Folder(_) => (Some(Kind::Several), String::new()),
        };
        let (tx, wake) = (self.tx.clone(), self.wake.clone());
        let answer = move |files| {
            let _ = tx.send((wanted, files));
            let _ = wake.send_event(());
        };
        match kind {
            Some(kind) => pick(kind, &name, window, answer),
            // A phone without a picker of places keeps the file among the downloads.
            None if !name.is_empty() => answer(vec![PickedFile::New(name)]),
            None => answer(Vec::new()),
        }
    }

    /// What was picked since the last time.
    pub fn take(&self) -> Option<Picked> {
        self.rx.try_recv().ok()
    }
}

/// The picker of a place to save a file, where the phone has one.
const fn place() -> Option<Kind> {
    #[cfg(target_os = "android")]
    let kind = Some(Kind::Place);
    #[cfg(target_os = "ios")]
    let kind = None;
    kind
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
