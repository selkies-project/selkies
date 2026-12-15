/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What each X11 desktop takes besides the X resources, from settings files (`docs/native.md`
//! documents the format).
//!
//! A file is YAML named `NN-name.yaml`, read from `selkies/desktops` under the user's
//! configuration home, then each of `XDG_CONFIG_DIRS` and `XDG_DATA_DIRS`, then the ones built
//! in; the first readable, valid file of a name wins and the rest of that name are passed over,
//! and the files act in name order. A file that is not valid is logged with its path and the
//! field and skipped, so the next one of its name stands; one owned by another user, or one its
//! group or others may write, is skipped too, since a file chooses programs this process runs.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use log::warn;
use regex::Regex;
use serde::Deserialize;

/// `(name, text)` of each file Selkies ships, so a binary without a data directory behaves alike.
macro_rules! built_in {
    ($($name:literal),*) => { [$(($name, include_str!(concat!("../../desktops/", $name)))),*] };
}
const BUILT_IN: [(&str, &str); 5] = built_in![
    "20-xfce.yaml",
    "30-mate.yaml",
    "40-gnome.yaml",
    "50-lxqt.yaml",
    "60-openbox.yaml"
];

/// The placeholders a `dpi` command may carry.
const DPI_VALUES: [&str; 4] = ["dpi", "scale", "ratio", "cursor"];

/// The placeholders a `cursor` command may carry.
const CURSOR_VALUES: [&str; 1] = ["size"];

/// One desktop's settings file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Desktop {
    /// The file's name, for the log.
    #[serde(skip)]
    pub name: String,
    /// Names the session declares when it runs this desktop (`declared_desktop`).
    pub desktop: Vec<String>,
    /// The session process on this display whose environment, and so whose bus, the commands
    /// run with.
    pub process: Option<String>,
    /// Whether the X resources take the density as well; false where the desktop's own store
    /// would scale it a second time.
    pub x_resources: Option<bool>,
    /// Commands that give the desktop a density.
    pub dpi: Vec<Vec<String>>,
    /// Commands that give the desktop a cursor size.
    pub cursor: Vec<Vec<String>>,
    /// A Qt configuration, under the session's configuration home, whose `[Qt]` font is resolved
    /// to pixels at each density.
    pub qt_font: Option<PathBuf>,
    /// Where the desktop persists its density, read back at startup.
    pub dpi_file: Option<DpiFile>,
    /// Window managers, by the name they advertise, that read the monitor set only as they start.
    pub restart_for_monitors: Vec<String>,
}

/// A file under the desktop's settings home and the pattern whose first group is the density.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DpiFile {
    pub path: PathBuf,
    pub pattern: String,
}

impl Desktop {
    /// Parse and check one file's text; the error names the field.
    pub fn parse(name: &str, text: &str) -> Result<Desktop, String> {
        let mut d: Desktop = serde_saphyr::from_str(text).map_err(|e| e.to_string())?;
        d.name = name.to_string();
        let placeholder = Regex::new(r"\{([a-z_]+)\}").expect("regex");
        for (field, commands, allowed) in [
            ("dpi", &d.dpi, &DPI_VALUES[..]),
            ("cursor", &d.cursor, &CURSOR_VALUES[..]),
        ] {
            for (i, command) in commands.iter().enumerate() {
                if command
                    .first()
                    .is_none_or(|p| p.trim_start_matches('-').is_empty())
                {
                    return Err(format!("{field}[{i}]: a command needs a program"));
                }
                let mut found = command.iter().flat_map(|a| placeholder.captures_iter(a));
                if let Some(bad) = found.find(|c| !allowed.contains(&&c[1])) {
                    return Err(format!(
                        "{field}[{i}]: unknown placeholder {}, expected one of {allowed:?}",
                        &bad[0]
                    ));
                }
            }
        }
        let acts = !d.dpi.is_empty() || !d.cursor.is_empty() || d.qt_font.is_some();
        if acts && d.process.as_deref().is_none_or(str::is_empty) {
            return Err("process: required by dpi, cursor, and qt_font".into());
        }
        let relative = |p: &Path| p.components().all(|c| matches!(c, Component::Normal(_)));
        let paths = [
            ("qt_font", d.qt_font.as_deref()),
            (
                "dpi_file.path",
                d.dpi_file.as_ref().map(|f| f.path.as_path()),
            ),
        ];
        if let Some((field, _)) = paths
            .iter()
            .find(|(_, p)| p.is_some_and(|p| p.as_os_str().is_empty() || !relative(p)))
        {
            return Err(format!("{field}: a relative path without `..`"));
        }
        if let Some(f) = &d.dpi_file {
            let re = Regex::new(&f.pattern).map_err(|e| format!("dpi_file.pattern: {e}"))?;
            if re.captures_len() < 2 {
                return Err("dpi_file.pattern: needs a group around the density".into());
            }
        }
        Ok(d)
    }

    /// Whether the session runs this desktop: a session that names itself settles it, and an
    /// installed `process` answers for one that names nothing. False for a file naming no desktop.
    pub fn is_session(&self, declared: &str) -> bool {
        let declared = declared.to_lowercase();
        if self.desktop.is_empty() || declared.is_empty() {
            return !self.desktop.is_empty()
                && self.process.as_deref().is_some_and(super::xrandr::which);
        }
        self.desktop
            .iter()
            .any(|n| declared.contains(&n.to_lowercase()))
    }
}

/// `arg` with each placeholder replaced by its value.
pub fn fill(arg: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(arg.to_string(), |s, (k, v)| {
        s.replace(&format!("{{{k}}}"), v)
    })
}

/// Whether a settings file at `path` may choose programs this process runs: owned by root or by
/// this user, and writable by neither its group nor others.
fn read_trusted(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if ![0, nix::unistd::geteuid().as_raw()].contains(&meta.uid()) || meta.mode() & 0o022 != 0 {
        return Err("owned by another user, or writable by its group or others".into());
    }
    std::fs::read_to_string(path).map_err(|e| e.to_string())
}

/// Every desktop's file, in name order (see the module docblock).
pub fn desktops() -> Vec<Desktop> {
    use selkies_draw::dirs;
    let found = std::iter::once(dirs::config_home())
        .chain(dirs::config_dirs())
        .chain(dirs::data_dirs())
        .filter_map(|d| std::fs::read_dir(d.join("selkies/desktops")).ok())
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .map(|p| (p.clone(), read_trusted(&p)));
    let built_in = BUILT_IN
        .iter()
        .map(|(n, t)| (PathBuf::from(n), Ok(t.to_string())));
    let mut chosen: BTreeMap<String, Desktop> = BTreeMap::new();
    for (path, text) in found.chain(built_in) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if chosen.contains_key(&name) {
            continue;
        }
        match text.and_then(|t| Desktop::parse(&name, &t)) {
            Ok(d) => drop(chosen.insert(name, d)),
            Err(e) => {
                warn!(target: "display", "Desktop settings file {} skipped: {e}", path.display())
            }
        }
    }
    chosen.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_files_are_valid() {
        for (name, text) in BUILT_IN {
            Desktop::parse(name, text).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn an_invalid_file_names_the_field() {
        for (text, field) in [
            ("procss: x\n", "procss"),
            ("x_resources: 3\n", "x_resources"),
            (
                "process: x\ndpi: [[a, \"{dip}\"]]\n",
                "dpi[0]: unknown placeholder {dip}",
            ),
            (
                "process: x\ncursor: [[a, \"{dpi}\"]]\n",
                "cursor[0]: unknown placeholder",
            ),
            (
                "process: x\ndpi: [[\"-\"]]\n",
                "dpi[0]: a command needs a program",
            ),
            ("dpi: [[a]]\n", "process: required"),
            ("process: x\nqt_font: /etc/x\n", "qt_font: a relative path"),
            (
                "dpi_file: {path: a, pattern: 'x'}\n",
                "dpi_file.pattern: needs a group",
            ),
        ] {
            let err = Desktop::parse("t.yaml", text).expect_err(text);
            assert!(err.contains(field), "{text:?}: {err}");
        }
        assert!(
            Desktop::parse("t.yaml", "{}\n").is_ok(),
            "an empty file turns one off"
        );
        let gvariant = "process: x\ndpi: [[a, \"{'k': <1>}\", \"--v={dpi}\"]]\n";
        assert!(
            Desktop::parse("t.yaml", gvariant).is_ok(),
            "braces that are not placeholders pass"
        );
    }

    #[test]
    #[ignore = "run by files_override_by_name_and_a_bad_one_is_skipped, in a process of its own"]
    fn files_override_in_their_process() {
        use crate::session_screens::testing::isolated;
        use std::os::unix::fs::PermissionsExt;
        if !isolated() {
            return;
        }
        let dir =
            |var: &str| PathBuf::from(std::env::var(var).expect(var)).join("selkies/desktops");
        let (user, system) = (dir("XDG_CONFIG_HOME"), dir("XDG_CONFIG_DIRS"));
        for (d, name, text, mode) in [
            (
                &user,
                "20-xfce.yaml",
                "desktop: [XFCE]\nprocess: x\ndpi: [[a, \"{dip}\"]]\n",
                0o644,
            ),
            (
                &system,
                "20-xfce.yaml",
                "desktop: [XFCE]\nprocess: system-xfce\n",
                0o644,
            ),
            (&system, "60-openbox.yaml", "{}\n", 0o644),
            (
                &user,
                "70-shared.yaml",
                "restart_for_monitors: [shared]\n",
                0o664,
            ),
            (
                &system,
                "80-new.yaml",
                "restart_for_monitors: [new]\n",
                0o644,
            ),
        ] {
            std::fs::create_dir_all(d).expect("directory");
            std::fs::write(d.join(name), text).expect("file");
            std::fs::set_permissions(d.join(name), std::fs::Permissions::from_mode(mode))
                .expect("mode");
        }
        let found = desktops();
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "20-xfce.yaml",
                "30-mate.yaml",
                "40-gnome.yaml",
                "50-lxqt.yaml",
                "60-openbox.yaml",
                "80-new.yaml"
            ],
            "a file others may write is skipped and a new one joins in name order"
        );
        assert_eq!(
            found[0].process.as_deref(),
            Some("system-xfce"),
            "a bad file leaves the next of its name"
        );
        assert!(
            found[4].restart_for_monitors.is_empty(),
            "an empty file turns a built-in off"
        );
        assert_eq!(found[5].restart_for_monitors, ["new"]);
    }

    #[test]
    fn files_override_by_name_and_a_bad_one_is_skipped() {
        let root = crate::session_screens::testing::Scratch::new("desktops");
        crate::session_screens::testing::run_isolated(
            "display::desktops::tests::files_override_in_their_process",
            &[
                ("XDG_CONFIG_HOME", &root.path("user").display().to_string()),
                (
                    "XDG_CONFIG_DIRS",
                    &root.path("system").display().to_string(),
                ),
                ("XDG_DATA_DIRS", &root.path("data").display().to_string()),
            ],
        );
    }

    #[test]
    fn a_session_is_matched_by_what_it_declares() {
        let d = Desktop::parse("t", "desktop: [XFCE]\nprocess: selkies-no-such-binary\n")
            .expect("valid");
        assert!(d.is_session("XFCE"));
        assert!(d.is_session("xfce:custom"));
        assert!(!d.is_session("MATE"));
        assert!(
            !d.is_session(""),
            "an undeclared session needs the process installed"
        );
        assert!(!Desktop::default().is_session("XFCE"));
    }

    #[test]
    fn placeholders_fill() {
        let v = [("dpi", "144".to_string()), ("scale", "1".to_string())];
        assert_eq!(fill("--x={dpi}/{scale}", &v), "--x=144/1");
    }
}
