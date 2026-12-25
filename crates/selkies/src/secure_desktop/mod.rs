/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The desktop Windows keeps for itself, shown to a remote user and answered by them.
//!
//! The lock screen, the sign-in, and the prompt for administrator rights are drawn on a desktop of
//! their own, `Winlogon`, that only SYSTEM sees and reaches. The server runs with the user's rights
//! and stays that way, since it reads the network. So the service (`commands::service`) starts a
//! second process beside each server where its arguments say so (`secure_desktop`): a helper that
//! runs as SYSTEM in the server's session, reads no network, and does three things for that one
//! server while that desktop has the input. It shows it, it injects what the user does there, and it
//! has Ctrl+Alt+Del pressed.
//!
//! | Module | Side | Purpose |
//! |--------|------|---------|
//! | `wire` | both | The messages, all of a fixed size |
//! | `guard` | helper | What the helper does for the server, and when |
//! | `helper` | helper | The process: its pipe, its desktop, its pictures |
//! | `client` | server | The connection, and what turns to the helper while that desktop is up |
//!
//! The two make sure of each other. The pipe is the helper's, lets in SYSTEM and the server's user
//! alone, and the helper hangs up on any process but the one server the service started; the server
//! speaks only to a pipe that SYSTEM owns, and lets its owner see who it is and not act as it. The
//! pictures go through memory without a name that the server may read (`pixelflux`'s
//! `windows::secure`).
//!
//! `wire` and `guard` call nothing of Windows, so they are tested on every platform.

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

#[cfg(windows)]
pub mod client;
pub mod guard;
#[cfg(windows)]
pub mod helper;
pub mod wire;

/// Whether `msg` presses Delete while Control and Alt are, as `held` knows keys by their keysym.
pub fn is_attention(msg: &str, held: impl Fn(u32) -> bool) -> bool {
    const DELETE: [&str; 2] = ["kd,65535", "kd,65439"];
    const CONTROL: [u32; 2] = [0xffe3, 0xffe4];
    const ALT: [u32; 2] = [0xffe9, 0xffea];
    DELETE.contains(&msg.trim_end())
        && [CONTROL, ALT]
            .iter()
            .all(|keys| keys.iter().any(|key| held(*key)))
}

/// Whose turn it is to ask for Ctrl+Alt+Del: one request is out at a time, and the next comes no
/// sooner than the helper would take it ([`guard::PAUSE`]), whatever became of the one before. A key
/// held down repeats, and each request waits on a thread.
#[derive(Default)]
pub struct Turn(Mutex<(bool, Option<Instant>)>);

impl Turn {
    pub const fn new() -> Self {
        Turn(Mutex::new((false, None)))
    }

    /// Take the turn at `now`; whether it was free. [`Turn::give_back`] ends it.
    pub fn take(&self, now: Instant) -> bool {
        let mut turn = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let soon = |last| now.saturating_duration_since(last) < guard::PAUSE;
        if turn.0 || turn.1.is_some_and(soon) {
            return false;
        }
        *turn = (true, Some(now));
        true
    }

    /// The request is answered.
    pub fn give_back(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0 = false;
    }
}

/// The pipe of the helper in `session`.
#[cfg(windows)]
fn pipe(session: u32) -> String {
    format!(r"\\.\pipe\selkies-secure-desktop-{session}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_alt_and_delete_are_all_there() {
        let with = |held: &'static [u32]| move |key| held.contains(&key);
        assert!(is_attention("kd,65535", with(&[0xffe3, 0xffe9])));
        assert!(is_attention("kd,65439", with(&[0x61, 0xffe4, 0xffea])));
        assert!(!is_attention("kd,65535", with(&[0xffe3, 0xffe4])));
        assert!(!is_attention("kd,65535", with(&[0xffe9])));
        assert!(!is_attention("ku,65535", with(&[0xffe3, 0xffe9])));
        assert!(!is_attention("kd,97", with(&[0xffe3, 0xffe9])));
    }

    #[test]
    fn one_request_is_out_at_a_time_and_the_next_waits() {
        let (turn, start) = (Turn::new(), Instant::now());
        assert!(turn.take(start));
        assert!(!turn.take(start + guard::PAUSE * 2), "one is out");
        turn.give_back();
        assert!(!turn.take(start + guard::PAUSE / 2), "too soon");
        assert!(turn.take(start + guard::PAUSE));
    }
}
