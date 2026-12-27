/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Opens and closes a sound device beside the window's thread.
//!
//! A system may take long for either, or never answer where its sound server stands still, and the
//! window would stand still with it. What is asked for is done in its order, as many a device is
//! open but once.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::Duration;

/// How long one that is let go of is waited for, before the next is opened beside it: a sound
/// server that dropped a stream may never say that it is closed.
const LETS_GO: Duration = Duration::from_millis(300);

type Work = Box<dyn FnOnce() + Send>;

/// The thread that does it, which begins with the first and ends as this is dropped.
#[derive(Default)]
pub struct Aside(Option<Sender<Work>>);

impl Aside {
    /// Does `work` after what was asked for before.
    pub fn run(&mut self, work: impl FnOnce() + Send + 'static) {
        let to = self.0.get_or_insert_with(|| {
            let (to, works) = channel::<Work>();
            let thread = std::thread::Builder::new().name("selkies-sound-opens".to_owned());
            if let Err(err) = thread.spawn(move || works.into_iter().for_each(|work| work())) {
                log::warn!(target: "audio", "no thread opens sound devices: {err}");
            }
            to
        });
        if let Err(back) = to.send(Box::new(work)) {
            (back.0)();
        }
    }

    /// Lets go of `held` before what is asked for next, unless that takes long.
    pub fn let_go(&mut self, held: impl Send + 'static) {
        self.run(move || {
            let (tells, told) = channel::<()>();
            let thread = std::thread::Builder::new().name("selkies-sound-ends".to_owned());
            let ends = thread.spawn(move || {
                drop(held);
                drop(tells);
            });
            if ends.is_ok() {
                let _ = told.recv_timeout(LETS_GO);
            }
        });
    }

    /// Has `make` made, whose outcome comes to what is returned.
    pub fn make<T: Send + 'static>(
        &mut self,
        make: impl FnOnce() -> T + Send + 'static,
    ) -> Making<T> {
        let (tells, told) = channel();
        self.run(move || {
            // One that nobody waits for any more is let go of here.
            drop(tells.send(make()));
        });
        Making(told)
    }
}

/// What is being made.
pub struct Making<T>(Receiver<T>);

impl<T> Making<T> {
    /// What was made, or none as long as it is not. It is an error where nothing comes any more.
    pub fn take(&self) -> Result<Option<T>, &'static str> {
        match self.0.try_recv() {
            Ok(made) => Ok(Some(made)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("the thread that opens it is gone"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn what_is_asked_for_is_done_in_its_order_and_holds_up_nobody() {
        let (go, goes) = channel::<()>();
        let (done, order) = channel();
        let mut aside = Aside::default();
        let first = done.clone();
        aside.run(move || {
            goes.recv().expect("the word to go");
            first.send(1).expect("the test listens");
        });
        let made = aside.make(move || {
            done.send(2).expect("the test listens");
            "open"
        });
        assert_eq!(made.take(), Ok(None), "the first is not done");
        go.send(()).expect("the thread waits");
        let long = Duration::from_secs(10);
        assert_eq!(order.recv_timeout(long), Ok(1));
        assert_eq!(order.recv_timeout(long), Ok(2));
        let outcome = std::iter::repeat_with(|| {
            std::thread::sleep(Duration::from_millis(1));
            made.take()
        });
        let outcome = outcome.take(10_000).find(|outcome| *outcome != Ok(None));
        assert_eq!(outcome, Some(Ok(Some("open"))));
    }

    #[test]
    fn one_that_does_not_let_go_does_not_hold_up_the_next() {
        struct Stuck(std::sync::Mutex<Receiver<()>>);
        impl Drop for Stuck {
            fn drop(&mut self) {
                let _ = self.0.lock().expect("one drops it").recv();
            }
        }
        let (go, goes) = channel::<()>();
        let (done, is_done) = channel();
        let mut aside = Aside::default();
        aside.let_go(Stuck(std::sync::Mutex::new(goes)));
        aside.run(move || done.send(()).expect("the test listens"));
        let said = is_done.recv_timeout(Duration::from_secs(10));
        assert_eq!(said, Ok(()), "the next has its turn");
        drop(go);
    }

    #[test]
    fn what_nobody_waits_for_any_more_is_let_go_of() {
        let held = std::sync::Arc::new(());
        let mut aside = Aside::default();
        let given = std::sync::Arc::clone(&held);
        drop(aside.make(move || given));
        let (done, is_done) = channel();
        aside.run(move || done.send(()).expect("the test listens"));
        is_done.recv_timeout(Duration::from_secs(10)).expect("done");
        assert_eq!(std::sync::Arc::strong_count(&held), 1);
    }
}
