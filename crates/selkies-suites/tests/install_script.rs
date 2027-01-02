/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! scripts/install.sh installs the release it is asked for, whatever that release calls its
//! files and whatever is installed already.
//!
//! A pre-release is tagged with a commit and its files carry `0.0.0.dev0`, so the file is found
//! in the release's `SHA256SUMS`, never spelled from the tag. The script runs under `sh` with
//! `curl` and the package manager replaced by stand-ins on `PATH`: the first answers from a
//! folder, the second writes down how it was called.
//!
//! What it prints at the end starts what it installed: a program in `~/.local/bin` is found before
//! a package's where the user's profile puts that folder first, as Debian's and Ubuntu's do.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use selkies_suites::{Checks, repo, workdir};

/// The files a release holds beside its packages, which no format may take for one.
const OTHERS: [&str; 4] = [
    "pixelflux-VERSION-cp311-abi3-manylinux_2_28_aarch64.whl",
    "selkies-VERSION-x86_64-linux-gnu.tar.gz",
    "selkies-VERSION-reference.tar.gz",
    "selkies-client-VERSION-x86_64.AppImage",
];

fn program(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write a stand-in");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A release `tag` whose files carry `version`, as GitHub serves it below `site`.
fn release(site: &Path, tag: &str, version: &str) {
    let dir = site.join(tag);
    std::fs::create_dir_all(&dir).expect("a release's folder");
    let packages = [
        "selkies-VERSION-amd64.deb",
        "selkies-VERSION-x86_64.AppImage",
    ];
    for name in OTHERS.iter().chain(&packages) {
        let name = name.replace("VERSION", version);
        std::fs::write(dir.join(&name), format!("{tag} {name}")).expect("a release's file");
    }
    let sums = Command::new("sh")
        .args(["-c", "sha256sum -- *"])
        .current_dir(&dir)
        .output()
        .expect("sha256sum");
    std::fs::write(dir.join("SHA256SUMS"), sums.stdout).expect("SHA256SUMS");
}

/// What a run printed, whether it succeeded, and the package manager's calls. An empty `format`
/// leaves the choice to the script; `~/.local/bin` comes first on the `PATH`.
fn install(root: &Path, version: Option<&str>, format: &str) -> (String, bool, String) {
    let calls = root.join("calls");
    std::fs::write(&calls, "").expect("the calls");
    let mut run = Command::new("sh");
    run.arg(repo().join("scripts/install.sh"))
        .env(
            "PATH",
            format!("{0}/home/.local/bin:{0}/bin:/usr/bin:/bin", root.display()),
        )
        .env("HOME", root.join("home"))
        .env("SITE", root.join("site"))
        .env("CALLS", &calls)
        .env("SELKIES_FORMAT", format)
        .env_remove("SELKIES_VERSION");
    if let Some(version) = version {
        run.env("SELKIES_VERSION", version);
    }
    let out = run.output().expect("run install.sh");
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    let calls = std::fs::read_to_string(&calls).expect("the calls");
    (text, out.status.success(), calls)
}

fn stand_ins(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    std::fs::create_dir_all(root.join("home")).expect("home");
    program(
        &bin.join("uname"),
        r#"case "$1" in -m) echo x86_64 ;; *) echo Linux ;; esac"#,
    );
    program(&bin.join("sudo"), r#"exec "$@""#);
    // Bare images of openSUSE Tumbleweed have none
    program(&bin.join("awk"), "exit 127");
    program(&bin.join("apt-get"), r#"echo "$*" >> "$CALLS""#);
    // `-w` asks for the page the newest release redirects to; else `-o FILE URL`
    program(
        &bin.join("curl"),
        r#"for a; do case "$a" in -w) newest=1 ;; esac; url=$a; done
[ -z "${newest:-}" ] || { echo https://github.com/selkies-project/selkies/releases/tag/2.3.1; exit; }
while [ "$1" != -o ]; do shift; done
exec cp "$SITE/${url##*/releases/download/}" "$2""#,
    );
}

#[test]
fn the_installer_takes_the_release_it_is_told() {
    let root: PathBuf = workdir().join("install-script");
    let _ = std::fs::remove_dir_all(&root);
    stand_ins(&root);
    release(&root.join("site"), "2.3.1", "2.3.1");
    release(&root.join("site"), "1253b04", "0.0.0.dev0");
    let mut checks = Checks::new("install-script");

    let (text, ok, calls) = install(&root, None, "deb");
    checks.check(
        "the newest release is installed, and never over a newer one",
        ok && calls.contains("/selkies-2.3.1-amd64.deb") && !calls.contains("--allow-downgrades"),
        format!("{calls}{text}"),
    );
    let (text, ok, calls) = install(&root, Some("1253b04"), "deb");
    checks.check(
        "a pre-release is found by its tag",
        ok && calls.contains("/selkies-0.0.0.dev0-amd64.deb"),
        format!("{calls}{text}"),
    );
    checks.check(
        "a release that is named replaces a newer one and one of the same version",
        calls.contains("--allow-downgrades --reinstall"),
        &calls,
    );
    let (text, ok, _) = install(&root, Some("1253b04"), "appimage");
    let installed = std::fs::read_to_string(root.join("home/.local/bin/selkies"));
    checks.check(
        "the AppImage is the server's, not the client's",
        ok && installed.as_deref().ok() == Some("1253b04 selkies-0.0.0.dev0-x86_64.AppImage"),
        format!("{installed:?} {text}"),
    );
    program(
        &root.join("bin/install"),
        r#"for a; do to=$a; done; printf x > "$to"; exit 1"#,
    );
    let (text, ok, _) = install(&root, None, "appimage");
    let kept = std::fs::read_to_string(root.join("home/.local/bin/selkies"));
    checks.check(
        "a full disk leaves the AppImage that is there",
        !ok && kept.as_deref().ok() == Some("1253b04 selkies-0.0.0.dev0-x86_64.AppImage"),
        format!("{kept:?} {text}"),
    );
    let (text, ok, calls) = install(&root, Some("1253b04"), "rpm");
    checks.check(
        "a release without the format is refused in words",
        !ok && calls.is_empty() && text.contains("release 1253b04 has no selkies-*-x86_64.rpm"),
        &text,
    );
    let password = root.join("home/.config/selkies/password");
    std::fs::write(&password, "").expect("an empty password");
    std::fs::set_permissions(&password, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let (text, ok, _) = install(&root, None, "deb");
    let (written, mode) = std::fs::metadata(&password)
        .map(|file| (file.len(), file.permissions().mode() & 0o777))
        .expect("the password");
    checks.check(
        "a password written over an empty file is for its user alone",
        ok && written > 0 && mode == 0o600,
        format!("{written} bytes, {mode:o} {text}"),
    );
    std::fs::write(root.join("site/2.3.1/selkies-2.3.1-amd64.deb"), "another").expect("tamper");
    let (text, ok, calls) = install(&root, None, "deb");
    checks.check(
        "a file the release does not list is not installed",
        !ok && calls.is_empty() && text.contains("is not the file the release lists"),
        &text,
    );
    checks.finish("");
}

#[test]
fn the_command_it_prints_starts_what_it_installed() {
    let root: PathBuf = workdir().join("install-script-again");
    let _ = std::fs::remove_dir_all(&root);
    stand_ins(&root);
    release(&root.join("site"), "2.3.1", "2.3.1");
    let mine = root.join("home/.local/bin/selkies");
    std::fs::create_dir_all(mine.parent().expect("a folder")).expect("~/.local/bin");
    let mut checks = Checks::new("install-script-again");

    std::fs::write(&mine, b"\x7fELF\x02\x01\x01\0AI\x02 an older one").expect("an AppImage");
    std::fs::set_permissions(&mine, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let (text, ok, calls) = install(&root, None, "");
    let now = std::fs::read_to_string(&mine).unwrap_or_default();
    checks.check(
        "an AppImage that is there is replaced, and no package put behind it",
        ok && calls.is_empty() && now == "2.3.1 selkies-2.3.1-x86_64.AppImage",
        format!("{calls}{now} {text}"),
    );
    checks.check(
        "it is started by its name",
        text.contains(" selkies\n") && !text.contains("another one"),
        &text,
    );

    // As `pip install --user` leaves it
    program(&mine, "echo an older one");
    let (text, ok, calls) = install(&root, None, "deb");
    checks.check(
        "a package behind another program is started by its path, and that program is named",
        ok && calls.contains("selkies-2.3.1-amd64.deb")
            && text.contains(" /usr/bin/selkies\n")
            && text.contains(&format!("another one, {}", mine.display())),
        format!("{calls}{text}"),
    );
    checks.finish("");
}
