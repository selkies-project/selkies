/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the desktop image's apps runner (addons/desktop/selkies-proot) links into a home
//! directory, run by sh over a stand-in for proot.
//!
//! proot stands in for bubblewrap by a link that a session finds before the system's `bwrap`,
//! so the link belongs only where proot runs. An application can do without a sandbox the
//! kernel refuses, as GTK's image loader does, but not with one that does not start, and
//! Firefox goes down with that loader.
//!
//! This needs only a shell, so it runs with `cargo test --workspace`.

use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use selkies_suites::{Checks, repo, script, workdir};

#[test]
fn proot_is_linked_as_bwrap_only_where_it_runs() {
    let mut checks = Checks::new("apps-runner");
    let dir = workdir().join("apps-runner");
    let shipped = std::fs::read_to_string(repo().join("addons/desktop/selkies-proot"))
        .expect("the apps runner");
    // The runner with an /opt of its own
    let staged = shipped.replace("\"/opt/", &format!("\"{}/", dir.display()));
    assert_ne!(staged, shipped, "the runner names its staging directory");
    let runner = dir.join("selkies-proot");
    script(&runner, &staged);

    let own = "/usr/bin/true";
    for (case, status, held, left) in [
        ("proot runs", 0, None, Some("proot")),
        (
            "proot runs, linked by an earlier start",
            0,
            Some("proot"),
            Some("proot"),
        ),
        ("proot cannot run", 1, None, None),
        (
            "proot cannot run, linked by an earlier start",
            1,
            Some("proot"),
            None,
        ),
        (
            "proot cannot run, a bwrap of the user's own",
            1,
            Some(own),
            Some(own),
        ),
    ] {
        script(
            &dir.join("proot-apps/proot"),
            &format!("#!/bin/sh\nexit {status}\n"),
        );
        let home = dir.join("home");
        let _ = std::fs::remove_dir_all(&home);
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).expect("a home directory");
        let bwrap = bin.join("bwrap");
        if let Some(target) = held {
            symlink(target, &bwrap).expect("the link it holds");
        }
        let ran = Command::new("sh")
            .arg(&runner)
            .arg("link")
            .env("HOME", &home)
            .status()
            .expect("a shell");
        let found = std::fs::read_link(&bwrap).ok();
        checks.check(
            case,
            ran.success() && found.as_deref() == left.map(Path::new),
            format!("bwrap is {found:?}"),
        );
    }
    checks.finish("");
}
