/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The keyboard goes back to a window that is still shown when the one holding it leaves: its
//! screen is removed, it closes, or it unmaps. Without a window policy a window otherwise takes
//! the keyboard only as it maps or is pressed, so typing would go nowhere until the next press.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_keyboard_focus -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::observer::Observer;
use common::{Results, wait_until};
use pixelflux::{ScreenCapture, ensure_wayland_display};

const WIDTH: i32 = 640;
const HEIGHT: i32 = 360;
const ANSWER: Duration = Duration::from_secs(5);

/// Checks that `holder` has the keyboard and `other` has not.
fn holds(res: &mut Results, label: &str, holder: &Observer, other: &Observer) {
    let settled = wait_until(ANSWER, || holder.has_keyboard() && !other.has_keyboard());
    res.check(
        label,
        settled,
        (holder.has_keyboard(), other.has_keyboard()),
    );
}

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn the_keyboard_returns_to_a_window_still_shown() {
    let runtime = common::runtime_dir("keyboard-focus");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    let socket = ensure_wayland_display(WIDTH, HEIGHT, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let path = runtime.0.join(&socket);
    let screens = ScreenCapture::new();
    let mut res = Results::default();

    let first = Observer::start(path.clone(), 0);
    assert!(first.ready(ANSWER).is_some(), "the first window maps");
    res.check(
        "a window takes the keyboard as it maps",
        wait_until(ANSWER, || first.has_keyboard()),
        first.has_keyboard(),
    );

    assert!(
        screens
            .create_output(2, WIDTH, HEIGHT, WIDTH, 0, 1.0)
            .unwrap_or(false),
        "a second screen"
    );
    let second = first.beside(1);
    assert!(second.ready(ANSWER).is_some(), "the second window maps");
    holds(
        &mut res,
        "so does its client's on a second screen",
        &second,
        &first,
    );
    assert!(screens.destroy_output(2).unwrap_or(false), "it goes away");
    holds(
        &mut res,
        "with its screen gone, the first has it back",
        &first,
        &second,
    );

    let over = Observer::start(path.clone(), 0);
    assert!(over.ready(ANSWER).is_some(), "a third window maps");
    holds(&mut res, "another client's window takes it", &over, &first);
    over.hide();
    holds(&mut res, "unmapped, it gives it back", &first, &over);

    let closed = Observer::start(path, 0);
    assert!(closed.ready(ANSWER).is_some(), "a fourth window maps");
    holds(&mut res, "the next one takes it", &closed, &first);
    drop(closed);
    res.check(
        "closed, it gives it back",
        wait_until(ANSWER, || first.has_keyboard()),
        first.has_keyboard(),
    );
    res.finish();
}
