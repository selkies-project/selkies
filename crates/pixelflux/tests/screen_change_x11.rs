/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

#![cfg(target_os = "linux")]

//! The agent's change-driven wait on X11, against an X server of its own. One test, since the
//! process keeps one watcher of the root, on the display it first saw.

mod common;

use std::thread;
use std::time::Duration;

use pixelflux::computer_use::wait_for_screen_change;
use pixelflux::screen_change::{ChangeRect, WaitOutcome};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, WindowClass,
};

/// A window mapped on a still root ends the wait with the window's area, well before the wait's
/// timeout; while it keeps drawing, each wait in turn sees the screen move past the counter the
/// last one returned.
#[test]
#[ignore = "starts an X server"]
fn the_wait_sees_a_window_drawn_and_each_change_after_it() {
    let (_server, display) = common::xvfb(640, 480);
    let runtime = common::runtime_dir("screen-change-x11");
    // SAFETY: no thread has started yet.
    unsafe { common::isolate(&runtime, Some(&display)) };
    let drawer = thread::spawn(|| {
        thread::sleep(Duration::from_millis(500));
        let (conn, screen_num) = x11rb::connect(None).expect("the test's X server");
        let screen = &conn.setup().roots[screen_num];
        let window = conn.generate_id().unwrap();
        conn.create_window(
            0,
            window,
            screen.root,
            50,
            50,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(screen.white_pixel),
        )
        .unwrap();
        conn.map_window(window).unwrap();
        conn.flush().unwrap();
        thread::sleep(Duration::from_millis(1500));
        for i in 0..60u32 {
            let pixel = if i % 2 == 0 {
                screen.black_pixel
            } else {
                screen.white_pixel
            };
            let background = ChangeWindowAttributesAux::new().background_pixel(pixel);
            conn.change_window_attributes(window, &background).unwrap();
            conn.clear_area(false, window, 0, 0, 0, 0).unwrap();
            conn.flush().unwrap();
            thread::sleep(Duration::from_millis(50));
        }
    });
    let mapped =
        wait_for_screen_change(0, None, Duration::from_secs(6), Duration::from_millis(200));
    assert_eq!(mapped.outcome, WaitOutcome::Changed, "{mapped:?}");
    assert!(mapped.elapsed < Duration::from_secs(3), "{mapped:?}");
    let window = ChangeRect {
        x: 50,
        y: 50,
        width: 200,
        height: 200,
    };
    assert_eq!(
        mapped.region,
        Some(window),
        "the window's area, not the whole root"
    );
    let mut since = mapped.counter;
    for turn in 0..8 {
        let result = wait_for_screen_change(
            0,
            Some(since),
            Duration::from_secs(3),
            Duration::from_millis(20),
        );
        assert!(
            result.outcome != WaitOutcome::Unchanged && result.counter > since,
            "turn {turn}: {result:?}"
        );
        since = result.counter;
    }
    drawer.join().unwrap();
}
