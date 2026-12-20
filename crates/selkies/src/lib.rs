/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! # selkies
//!
//! The Selkies streaming server: a Linux desktop captured and encoded by `pixelflux`, its
//! sound by `pcmflux`, and streamed to a browser over WebSockets or WebRTC, with the
//! browser's keyboard, mouse, touch, gamepads, clipboard, camera, and microphone carried
//! back. The crate links both capture libraries directly as Rust, with no interpreter in
//! the process, and `main.rs` is the `selkies` executable.
//!
//! The suites under `tests/` drive this server over its public interfaces.

#![allow(
    clippy::disallowed_methods,
    reason = "denied in the modules that handle requests, where a path goes through files::confine"
)]

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod commands;
pub mod core;
pub mod display;
pub mod files;
pub mod gamepad;
pub mod http;
pub mod input;
pub mod log;
pub mod media;
#[cfg(target_os = "linux")]
pub mod pelorus;
#[cfg(not(target_os = "linux"))]
pub mod pelorus {
    /*
     * This Source Code Form is subject to the terms of the Mozilla Public
     * License, v. 2.0. If a copy of the MPL was not distributed with this
     * file, You can obtain one at https://mozilla.org/MPL/2.0/.
     */

    //! The accessibility routes where no compositor or window manager runs: the router is empty, so
    //! a caller keeps one interface on every platform.

    /// The apps runner has no accessibility routes to install into on this platform.
    pub mod apps {
        use std::sync::Arc;

        use crate::session_screens::AppsRunner;

        /// No-op where there are no accessibility routes.
        pub fn install(_runner: Arc<AppsRunner>) {}
    }

    /// No accessibility API routes are mounted where no desktop is held.
    pub fn is_api_route(_route: &str) -> bool {
        false
    }

    /// No accessibility routes where no desktop is held.
    pub fn routes() -> crate::http::access::Routes {
        crate::http::access::Routes::new()
    }
}

#[cfg(target_os = "linux")]
pub mod quarantine;
#[cfg(not(target_os = "linux"))]
pub mod quarantine {
    /*
     * This Source Code Form is subject to the terms of the Mozilla Public
     * License, v. 2.0. If a copy of the MPL was not distributed with this
     * file, You can obtain one at https://mozilla.org/MPL/2.0/.
     */

    //! The quarantine where the session has no XDG homes to write behind the user's back: nothing is
    //! redirected, so a caller keeps one interface on every platform.

    use std::path::{Path, PathBuf};

    /// The variable a quarantined session carries, named the same on every platform.
    pub const QUARANTINE_VAR: &str = "SELKIES_QUARANTINE";
    /// The service a session bus must activate before its daemons are redirected.
    pub const PROBE_NAME: &str = "org.selkies.QuarantineProbe";
    /// The settings daemons a quarantine would wrap.
    pub const SETTINGS_DAEMONS: &[&str] = &["ca.desrt.dconf", "org.xfce.Xfconf"];

    /// What the quarantine takes in, named the same as the platform that quarantines.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Mode {
        /// No quarantine.
        Off,
        /// What Selkies writes for the desktop, the applications keeping the user's homes.
        Targeted,
        /// The session's homes entire.
        Full,
    }

    impl Mode {
        /// The mode a `--quarantine-xdg` value names, [`Mode::Off`] for any other.
        pub fn parse(value: &str) -> Mode {
            match value {
                "targeted" => Mode::Targeted,
                "full" => Mode::Full,
                _ => Mode::Off,
            }
        }

        /// The mode's name, as `--quarantine-xdg` takes it.
        pub fn name(self) -> &'static str {
            match self {
                Mode::Off => "off",
                Mode::Targeted => "targeted",
                Mode::Full => "full",
            }
        }
    }

    /// No quarantine root where no homes are redirected.
    pub fn root(_get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
        None
    }

    /// No variables to quarantine an environment with.
    pub fn env(_mode: Mode, _get: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Nothing to prepare where no directories are redirected.
    pub fn prepare(
        _vars: &[(String, String)],
        _get: impl Fn(&str) -> Option<String>,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// The root itself, where no settings home is carved out of it.
    pub fn settings_home(root: &Path) -> PathBuf {
        root.to_path_buf()
    }

    /// No user configuration home where no home is the user's to read beneath a session's.
    pub fn user_config_home(_get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
        None
    }

    /// The user's own XFCE settings beneath a session's, named as the platform that reads
    /// them names it; no session reads them where no bus is redirected.
    pub struct UserBeneath<'a> {
        /// The shell the daemon is run through.
        pub sh: &'a Path,
        /// The configuration home read beneath the session's.
        pub config: &'a Path,
    }

    /// No service files to write where no session bus is redirected.
    pub fn write_daemon_services(
        _runtime_dir: &Path,
        _root: &Path,
        _data_dirs: &[PathBuf],
        _env: Option<&Path>,
        _beneath: Option<&UserBeneath<'_>>,
    ) -> std::io::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// No XFCE configuration to seed where no settings home is quarantined.
    pub fn seed_xfconf(_user_config: &Path, _root: &Path) -> std::io::Result<bool> {
        Ok(false)
    }

    /// No variables to point daemons at a quarantined settings home.
    pub fn settings_env(
        _root: &Path,
        _daemons: &[String],
        _activatable: &[String],
        _get: impl Fn(&str) -> Option<String>,
    ) -> std::io::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    /// No activatable names where no session bus is redirected.
    pub fn activatable_names(_address: &str) -> Vec<String> {
        Vec::new()
    }

    /// Nothing to quarantine in this process's own environment.
    pub fn apply_to_process(_mode: Mode) -> Option<PathBuf> {
        None
    }
}

pub mod server;
pub mod session_screens;
pub mod settings;
pub mod stats;
pub mod webcam;
pub mod webrtc;
#[cfg(target_os = "linux")]
pub mod wm;
#[cfg(not(target_os = "linux"))]
pub mod wm {
    /*
     * This Source Code Form is subject to the terms of the Mozilla Public
     * License, v. 2.0. If a copy of the MPL was not distributed with this
     * file, You can obtain one at https://mozilla.org/MPL/2.0/.
     */

    //! The window manager where no compositor or X server runs: every query reports its absence and
    //! every verb is a no-op, so a caller keeps one interface on every platform.

    use std::collections::HashMap;

    /// No desktop view where no window manager runs.
    pub fn desktop_view() -> Option<pixelflux::wm::DesktopView> {
        None
    }

    /// No window to act on where no window manager runs.
    pub fn window_request(_id: pixelflux::wm::WindowId, _request: pixelflux::wm::Request) -> bool {
        false
    }

    /// No session bus was started by a window manager that does not run.
    pub fn session_bus_address() -> Option<String> {
        None
    }

    /// No window manager bridges an X server into the session.
    pub fn owns_x11_session() -> bool {
        false
    }

    /// No window manager started an environment for programs to share.
    pub fn launch_env() -> Option<HashMap<String, String>> {
        None
    }

    /// No window manager to start, and no desktop shell to keep running.
    pub fn start(_is_wayland: bool) {}

    /// No desktop appearance is kept where no window manager runs.
    pub fn browser_color_scheme(_scheme: &str) {}

    /// The session's mode as a server without a window manager answers it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SessionMode {
        pub desktop: bool,
        pub switchable: bool,
        pub server_switch: bool,
        pub application: bool,
    }

    /// Why a switch of the session's mode was refused where no window manager runs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
    pub enum ModeRefusal {
        #[error("No window manager runs")]
        NoWindowManager,
        #[error("The session's mode is locked or no desktop shell is installed")]
        Locked,
        #[error("The window manager did not answer")]
        NoAnswer,
    }

    /// No session mode where no window manager runs.
    pub fn session_mode() -> Option<SessionMode> {
        None
    }

    /// No switch to make where no window manager runs.
    pub fn set_desktop_mode(_on: bool) -> Result<SessionMode, ModeRefusal> {
        Err(ModeRefusal::NoWindowManager)
    }
}

pub mod ws;

/// The pixelflux and pcmflux this build links, as `selkies --version` names them.
pub fn native_libraries() -> String {
    format!(
        "pixelflux {} (software {}), pcmflux {}",
        pixelflux_version(),
        software_encoders(),
        pcmflux_version()
    )
}

/// The pixelflux crate version compiled in.
fn pixelflux_version() -> &'static str {
    pixelflux::VERSION
}

/// The pcmflux crate version compiled in.
/// Linux alone: the audio stack links there, so off Linux no version is named.
#[cfg(target_os = "linux")]
fn pcmflux_version() -> &'static str {
    pcmflux::VERSION
}

#[cfg(not(target_os = "linux"))]
fn pcmflux_version() -> &'static str {
    ""
}

/// The software encoder behind each video codec of this build, `codec=library` joined by commas.
fn software_encoders() -> String {
    use pixelflux::encoders::{Codec, software_encoder};
    Codec::VIDEO
        .into_iter()
        .filter_map(|codec| {
            software_encoder(codec).map(|enc| format!("{}={}", codec.name(), enc.library))
        })
        .collect::<Vec<_>>()
        .join(",")
}
