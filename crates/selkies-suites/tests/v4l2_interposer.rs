/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The V4L2 interposer's hooks (addons/v4l2-interposer) under the conditions a host process puts
//! them in, built off the tree with the C compiler (libc only, without the PipeWire frame source)
//! and run under `LD_PRELOAD`.
//!
//! - Hooked calls a library makes from its own constructor, before the interposer's has run,
//!   succeed (`tests/tools/interposer_early_calls.c`), as libisc's does opening /dev/null for
//!   `dig` and `host`.
//!
//! It needs only a C compiler, which building the workspace needs anyway, so it runs with
//! `cargo test --workspace`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use selkies_suites::server::run_within;
use selkies_suites::{Checks, repo, workdir};

/// A scratch directory of this test's own under the work directory.
fn scratch(name: &str) -> PathBuf {
    let dir = workdir().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the scratch directory");
    dir
}

/// Compiles with the C compiler, failing the test with the compiler's errors.
fn cc(args: &[&str]) {
    let ran = run_within(Command::new("cc").args(args), Duration::from_secs(120))
        .unwrap_or_else(|e| panic!("cc {args:?}: {e}"));
    assert!(ran.status.success(), "cc {args:?} failed: {}", ran.stderr);
}

/// The interposer, built into `dir`.
fn interposer(dir: &Path) -> PathBuf {
    let lib = dir.join("selkies_v4l2_interposer.so");
    let source = repo().join("addons/v4l2-interposer/v4l2_interposer.c");
    cc(&[
        "-shared",
        "-fPIC",
        "-o",
        &lib.to_string_lossy(),
        &source.to_string_lossy(),
        "-ldl",
        "-pthread",
    ]);
    lib
}

/// `program` under the interposer's preload, its socket directory `dir`, within `limit`.
fn preloaded(
    program: &Path,
    lib: Option<&Path>,
    dir: &Path,
    limit: Duration,
) -> Result<(bool, String), String> {
    let mut command = Command::new(program);
    command.env_remove("LD_PRELOAD");
    if let Some(lib) = lib {
        command
            .env("LD_PRELOAD", lib)
            .env("SELKIES_WEBCAM_SOCKET_PATH", dir);
    }
    run_within(&mut command, limit)
        .map(|ran| (ran.status.success(), ran.stderr.trim().replace('\n', "; ")))
}

#[test]
fn hooked_calls_made_before_the_constructor_succeed() {
    let dir = scratch("v4l2-interposer-early-calls");
    let lib = interposer(&dir);
    let early = repo().join("tests/tools/interposer_early_calls.c");
    let early_lib = dir.join("libearly_calls.so");
    cc(&[
        "-shared",
        "-fPIC",
        "-DEARLY_CALLS_LIB",
        "-o",
        &early_lib.to_string_lossy(),
        &early.to_string_lossy(),
    ]);
    let tool = dir.join("interposer_early_calls");
    let rpath = format!("-Wl,-rpath,{}", dir.display());
    cc(&[
        "-o",
        &tool.to_string_lossy(),
        &early.to_string_lossy(),
        "-L",
        &dir.to_string_lossy(),
        "-l:libearly_calls.so",
        &rpath,
    ]);

    let mut checks = Checks::new("v4l2-interposer-early-calls");
    let plain = preloaded(&tool, None, &dir, Duration::from_secs(20));
    checks.check(
        "the calls succeed without the preload",
        plain.as_ref().is_ok_and(|r| r.0),
        format!("{plain:?}"),
    );
    let hooked = preloaded(&tool, Some(&lib), &dir, Duration::from_secs(20));
    checks.check(
        "hooked calls made before the constructor succeed",
        hooked.as_ref().is_ok_and(|r| r.0),
        format!("{hooked:?}"),
    );
    checks.finish("");
}

/// Without `SELKIES_WEBCAM_SOCKET_PATH` or `XDG_RUNTIME_DIR`, the camera socket is looked for in
/// this user's own directory under /tmp, where the server binds it, not in /tmp itself.
#[test]
fn without_a_named_directory_the_socket_is_in_the_users_own() {
    let dir = scratch("v4l2-interposer-fallback");
    let lib = interposer(&dir);
    let ran = run_within(
        Command::new("true")
            .env("LD_PRELOAD", &lib)
            .env("WEBCAM_LOG", "1")
            .env_remove("SELKIES_WEBCAM_SOCKET_PATH")
            .env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(20),
    );
    // SAFETY: geteuid has no preconditions and cannot fail.
    let expected = format!("/tmp/selkies-{}/selkies_webcam0.sock", unsafe {
        libc::geteuid()
    });
    let mut checks = Checks::new("v4l2-interposer-fallback");
    checks.check(
        &format!("the camera socket is looked for at {expected}"),
        ran.as_ref()
            .is_ok_and(|r| r.stderr.contains(&format!("-> {expected}."))),
        match &ran {
            Ok(r) => r.stderr.trim().replace('\n', "; "),
            Err(e) => e.clone(),
        },
    );
    checks.finish("");
}

/// `SELKIES_WEBCAM_INDEX` picks the device. `SELKIES_WEBCAM_DEVICE` is the server's setting for a
/// kernel device, which an application's environment holds too: only a number in it, as this
/// library once read it, picks one.
#[test]
fn the_index_picks_the_device_and_the_servers_device_setting_does_not() {
    let dir = scratch("v4l2-interposer-index");
    let lib = interposer(&dir);
    let mut checks = Checks::new("v4l2-interposer-index");
    for (index, device, expected) in [
        ("3", "", 3),
        ("", "", 0),
        ("", "2", 2),
        ("3", "2", 3),
        ("", "/dev/video10", 0),
        ("", "auto", 0),
        ("4x", "", 0),
    ] {
        let ran = run_within(
            Command::new("true")
                .env("LD_PRELOAD", &lib)
                .env("WEBCAM_LOG", "1")
                .env("SELKIES_WEBCAM_SOCKET_PATH", &dir)
                .env("SELKIES_WEBCAM_INDEX", index)
                .env("SELKIES_WEBCAM_DEVICE", device),
            Duration::from_secs(20),
        );
        let named = format!("/dev/video{expected} -> ");
        let socket = format!("/selkies_webcam{expected}.sock.");
        checks.check(
            &format!("index {index:?} and device {device:?} give {expected}"),
            ran.as_ref()
                .is_ok_and(|r| r.stderr.contains(&named) && r.stderr.contains(&socket)),
            ran.map_or_else(|e| e, |r| r.stderr),
        );
    }
    checks.finish("");
}
