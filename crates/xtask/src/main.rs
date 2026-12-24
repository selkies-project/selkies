/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The repository's own tooling, run as `cargo xtask <task>` from anywhere in the tree.
//!
//! Each task keeps a committed file in step with the source it is derived from, and fails
//! under `--check` (or, for the license gate, by default) when the two differ:
//!
//! - `settings-doc` renders `docs/settings.md` from the server's setting table
//!   ([`settings_doc`]);
//! - `file-index` writes the nginx fancyindex fragments from the file index the server
//!   serves ([`file_index`]);
//! - `logo-assets` regenerates every image from the logo artwork ([`logo_assets`]);
//! - `licenses` audits the crate graphs and the web packages' lockfiles and holds the
//!   generated tables of `docs/licensing.md` to them, and with `--crate` audits pixelflux's
//!   own graph, as its wheels build it ([`licenses`]);
//! - `wheel`, on Unix, repackages a release bundle as the selkies wheel of its platform;
//! - `executable`, on Linux, makes a release bundle one file that runs on its own;
//! - `suites`, on Unix, runs the test suites, by tier, expression and shard.
//!
//! The sources are read as text and the crate graph through `cargo metadata`, so the tool
//! depends on no crate of the workspace and builds without the native libraries they link.

use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod executable;
mod file_index;
mod licenses;
mod logo_assets;
mod settings_doc;
#[cfg(unix)]
mod suites;
#[cfg(unix)]
mod wheel;

/// The repository root, two directories above this crate.
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate lives under crates/")
        .to_path_buf()
}

/// A scratch directory of the task's own, removed when it goes out of scope.
struct Scratch(PathBuf);

impl Scratch {
    fn new(prefix: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        if !(path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)) {
            return Err(format!(
                "{}: not an absolute path without '..'",
                path.display()
            ));
        }
        std::fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Link a scratch path back to its source, using the platform's directory and file forms.
#[cfg(unix)]
fn symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

/// Windows reports that the caller lacks the symbolic-link privilege with this error code.
#[cfg(windows)]
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

/// Whether Windows refused a symbolic link because the caller lacked the link privilege.
#[cfg(windows)]
fn needs_link_privilege(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
        || error.kind() == std::io::ErrorKind::PermissionDenied
}

/// Link a scratch path back to its source. Windows directories fall back to junctions and files
/// to hard links or copies when ordinary symlink creation needs an unavailable privilege.
#[cfg(windows)]
fn symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    let directory = source.is_dir();
    let result = if directory {
        std::os::windows::fs::symlink_dir(source, target)
    } else {
        std::os::windows::fs::symlink_file(source, target)
    };
    let Err(error) = result else {
        return Ok(());
    };
    if !needs_link_privilege(&error) {
        return Err(error);
    }
    if !directory {
        return match std::fs::hard_link(source, target) {
            Ok(()) => Ok(()),
            Err(error) if std::fs::symlink_metadata(target).is_ok() => Err(error),
            Err(_) => std::fs::copy(source, target).map(|_| ()),
        };
    }
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or_else(|| std::io::Error::other("SystemRoot must name the Windows directory"))?;
    let powershell = root.join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    if !powershell.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the system PowerShell needed for a directory junction is missing",
        ));
    }
    let status = std::process::Command::new(powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "New-Item -ItemType Junction -Path $env:SELKIES_CHECKOUT_TARGET -Target $env:SELKIES_CHECKOUT_SOURCE -ErrorAction Stop | Out-Null",
        ])
        .env("SELKIES_CHECKOUT_TARGET", target)
        .env("SELKIES_CHECKOUT_SOURCE", source)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "directory junction creation failed with {status}"
        )))
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let task = args.next().unwrap_or_default();
    let args: Vec<String> = args.collect();
    let outcome = match task.as_str() {
        "settings-doc" => check_flag(&args).and_then(settings_doc::run),
        "file-index" => check_flag(&args).and_then(file_index::run),
        "logo-assets" => check_flag(&args).and_then(logo_assets::run),
        "licenses" => licenses::run(&args),
        #[cfg(unix)]
        "wheel" => wheel::run(&args),
        #[cfg(target_os = "linux")]
        "executable" => executable::run(&args),
        #[cfg(unix)]
        "suites" => suites::main(&args),
        _ => Err(format!(
            "usage: cargo xtask settings-doc [--check] | file-index [--check] | logo-assets [--check] | licenses \
                  [--crate DIR] [--write | --markdown] [--set gpl|non-gpl] [--metadata FILE] \
                  [--target TRIPLE] [--page FILE] [--quiet] | wheel <bundle.tar.gz> <out-dir> | \
                  executable <bundle.tar.gz> <selkies> <out-dir> | suites [--tier T]... \
                  [--match EXPR] [--shard K/N] [--junit FILE] [--list]{}",
            if cfg!(windows) {
                " (wheel, executable, and suites are unavailable on Windows)"
            } else if cfg!(target_os = "linux") {
                ""
            } else {
                " (wheel and suites are available on Unix; executable is unavailable on this platform)"
            }
        )),
    };
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
    }
}

/// Whether a generator was asked to check its output rather than write it.
fn check_flag(args: &[String]) -> Result<bool, String> {
    match args {
        [] => Ok(false),
        [flag] if flag == "--check" => Ok(true),
        _ => Err(format!("unexpected arguments: {}", args.join(" "))),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn checkout_links_resolve_from_their_targets() {
        let scratch = Scratch::new("selkies-checkout-link-test").unwrap();
        let source = scratch.0.join("source & metadata-%TEMP%");
        let target = scratch.0.join("linked & crate");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("manifest"), b"crate").unwrap();
        symlink(&source, &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("manifest")).unwrap(),
            "crate"
        );
    }

    #[test]
    fn the_windows_link_privilege_error_takes_the_fallback() {
        let privilege = std::io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD);
        assert!(needs_link_privilege(&privilege));
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        assert!(!needs_link_privilege(&missing));
    }

    #[test]
    fn checkout_files_resolve_from_their_sources() {
        let scratch = Scratch::new("selkies-checkout-file-test").unwrap();
        let source = scratch.0.join("source & metadata-%TEMP%.toml");
        let target = scratch.0.join("linked & crate.toml");
        std::fs::write(&source, b"crate").unwrap();
        symlink(&source, &target).unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "crate");
    }
}
