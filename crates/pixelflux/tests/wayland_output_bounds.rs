/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An output asked for past the capture size bound (16384 a side, as the capture settings hold
//! it) is refused with an error before the compositor sizes anything for it; one at the bound
//! comes up.
//!
//! A binary of its own, the compositor being one per process, and ignored where cargo runs every
//! test at once: `cargo test -p pixelflux --test wayland_output_bounds -- --include-ignored`.

#![cfg(target_os = "linux")]

mod common;

use pixelflux::{ScreenCapture, ensure_wayland_display};

#[test]
#[ignore = "starts the in-process Wayland compositor"]
fn an_output_past_the_capture_bound_is_refused_with_an_error() {
    let runtime = common::runtime_dir("wl-output-bounds");
    // SAFETY: the only test of this binary, before any capture or compositor thread starts.
    unsafe { common::isolate(&runtime, None) };
    ensure_wayland_display(640, 480, String::new(), String::new(), -1, None)
        .expect("the compositor starts");
    let capture = ScreenCapture::new();

    let wide = capture.create_output(2, 16385, 16, 640, 0, 1.0);
    println!("16385x16: {wide:?}");
    assert!(
        wide.as_ref()
            .is_err_and(|e| e.to_string().contains("16384")),
        "a width past the bound is an error naming it, got {wide:?}"
    );
    let tall = capture.create_output(3, 16, 16385, 640, 0, 1.0);
    println!("16x16385: {tall:?}");
    assert!(tall.is_err(), "so is a height, got {tall:?}");
    let ids: Vec<u32> = capture
        .list_outputs()
        .unwrap_or_default()
        .iter()
        .map(|o| o.0)
        .collect();
    assert!(
        !ids.contains(&2) && !ids.contains(&3),
        "no output came up for them: {ids:?}"
    );

    let edge = capture.create_output(4, 16384, 16, 640, 0, 1.0);
    println!("16384x16: {edge:?}");
    assert_eq!(edge.ok(), Some(true), "an output at the bound comes up");
}
