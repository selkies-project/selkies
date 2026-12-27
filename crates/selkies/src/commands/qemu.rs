// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies qemu`: stream a running QEMU D-Bus VM through Selkies in one command.
//!
//! By default (`selkies qemu --qmp ...` or `--dbus-addr ...`), this subcommand probes QEMU for
//! its active graphic consoles, D-Bus audio, and the device of the guest's agent, applies the tailored
//! `SELKIES_*` defaults (without overriding settings the user explicitly passed), brings up
//! Selkies' embedded Wayland streaming server, and runs the `selkies-qemu` D-Bus ↔ Wayland
//! bridge in the same process with unified signal shutdown. Uploads into the server's file-manager
//! root, a private folder here, are handed to the guest's agent ([`ToGuest`]).
//!
//! Passing `--attach` or an explicit `--wayland-display NAME` attaches the bridge to an
//! already-running Wayland compositor instead of starting the embedded streaming server. Passing
//! `--print-selkies-env` prints the resolved `SELKIES_*` profile and exits.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use log::{error, info, warn};
use selkies_qemu::agent::{self, FileSender};
use selkies_qemu::config::{Action, AudioMode, Config, Transport, USAGE};
use selkies_qemu::profile::{
    DetectedCapabilities, ProfileRequest, missing_for_sound, render_selkies_env,
    resolve_capabilities, selkies_env_pairs,
};
use selkies_qemu::qmp;
use tokio::sync::{mpsc, oneshot, watch};

use crate::files::{FileRoot, Recipient};
use crate::http;
use crate::machine;
use crate::quarantine;
use crate::server::{self, RunHooks};
use crate::settings::{self, Settings};

use super::bundle::{self, Bundle};
use super::session::Session;

/// QEMU flags that take a single value (`--flag VALUE` or `--flag=VALUE`).
const QEMU_VALUE_FLAGS: &[&str] = &[
    "dbus-addr",
    "dbus-dest",
    "qmp",
    "dbus-fd",
    "wayland-display",
    "runtime-dir",
    "consoles",
    "audio-mode",
    "audio-sink",
    "audio-source",
    "pulse-server",
    "webcam-socket",
    "env-format",
    "fixed-resolution",
];

/// QEMU boolean flags (`--flag` or `--flag=BOOL`).
const QEMU_BOOL_FLAGS: &[&str] = &[
    "p2p",
    "wait",
    "reconnect",
    "microphone",
    "no-clipboard",
    "no-dmabuf",
    "no-shm",
    "print-selkies-env",
];

/// A folder of this process's own that uploads wait in until the guest's agent has them.
struct UploadsFolder {
    folder: tempfile::TempDir,
    /// Locked for as long as the folder is in use.
    _in_use: fs::File,
}

impl UploadsFolder {
    /// Makes one under `state`, which no other user can look into, and removes those of
    /// processes that ended without doing so.
    fn new(state: &Path) -> io::Result<Self> {
        let all = state.join("vm-uploads");
        fs::create_dir_all(&all)?;
        fs::set_permissions(&all, fs::Permissions::from_mode(0o700))?;
        let one_at_a_time = fs::File::open(&all)?;
        one_at_a_time.lock()?;
        for left in fs::read_dir(&all)?.flatten() {
            let unused = left.file_type().is_ok_and(|kind| kind.is_dir())
                && fs::File::open(left.path()).is_ok_and(|folder| folder.try_lock().is_ok());
            if unused {
                fs::remove_dir_all(left.path())?;
            }
        }
        let folder = tempfile::Builder::new()
            .prefix("vm-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&all)?;
        let in_use = fs::File::open(folder.path())?;
        in_use.lock()?;
        Ok(Self {
            folder,
            _in_use: in_use,
        })
    }
}

/// Hands the uploads to the guest's agent.
struct ToGuest {
    /// Where the upload route leaves them.
    root: FileRoot,
    /// Whether they are removed from there, as from a folder of this process's own.
    removes: bool,
    guest: FileSender,
}

impl Recipient for ToGuest {
    fn ready(&self) -> Result<(), String> {
        if self.guest.is_taken() {
            Ok(())
        } else {
            Err(machine::NO_AGENT.to_owned())
        }
    }

    fn deliver<'a>(
        &'a self,
        name: &'a str,
        begun: oneshot::Sender<()>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (root, removes, path) = (self.root.clone(), self.removes, name.to_owned());
            // From here on the guest's copy is read by descriptor, whatever becomes of the name.
            let opened = tokio::task::spawn_blocking(move || {
                let upload = root.resolve_file_path(&path)?;
                let upload = root.pin(&upload).ok()?;
                let file = upload.open().ok().filter(|_| upload.is_file())?;
                if removes && let Err(error) = upload.remove_file() {
                    warn!(target: "qemu", "an upload stays in its folder: {error}");
                }
                Some((file, upload.size()))
            });
            let (file, size) = opened
                .await
                .ok()
                .flatten()
                .ok_or("the upload is no longer there")?;
            self.guest.send(name.to_owned(), file, size, begun).await
        })
    }
}

/// Split result for `selkies qemu` command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Help,
    Version,
    Run(ParsedArgs),
    Error(String),
}

/// Separated QEMU bridge flags and forwarded Selkies server flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArgs {
    pub qemu_args: Vec<String>,
    pub selkies_args: Vec<String>,
    pub attach: bool,
    pub explicit_runtime_dir: bool,
}

/// Splits `selkies qemu` arguments into QEMU bridge options and Selkies server options.
///
/// Arguments after `--` are forwarded verbatim to Selkies' settings parser. Explicit `--attach`
/// or `--wayland-display` selects external-compositor attach mode, which rejects Selkies server
/// options and `--fixed-resolution`.
pub fn parse_args(argv: &[String]) -> Parsed {
    let mut qemu_args = Vec::new();
    let mut selkies_args = Vec::new();
    let mut attach_flag: Option<bool> = None;
    let mut explicit_wayland_display = false;
    let mut explicit_runtime_dir = false;
    let mut print_selkies_env = false;
    let mut has_fixed_resolution = false;
    let mut only_selkies = false;

    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;

        if only_selkies {
            selkies_args.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_selkies = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Parsed::Help;
        }
        if arg == "--version" {
            return Parsed::Version;
        }

        let Some(option) = arg.strip_prefix("--") else {
            selkies_args.push(arg.clone());
            continue;
        };
        let (name, inline) = option
            .split_once('=')
            .map_or((option, None), |(name, value)| (name, Some(value)));

        if name == "attach" {
            match parse_optional_bool(inline) {
                Ok(value) => attach_flag = Some(value),
                Err(error) => return Parsed::Error(error),
            }
            continue;
        }

        if QEMU_VALUE_FLAGS.contains(&name) {
            if name == "wayland-display" {
                explicit_wayland_display = true;
            } else if name == "runtime-dir" {
                explicit_runtime_dir = true;
            } else if name == "fixed-resolution" {
                has_fixed_resolution = true;
            }
            if inline.is_some() {
                qemu_args.push(arg.clone());
            } else if let Some(val) = argv.get(i) {
                qemu_args.push(arg.clone());
                qemu_args.push(val.clone());
                i += 1;
            } else {
                return Parsed::Error(format!("--{name} requires a value"));
            }
            continue;
        }

        if QEMU_BOOL_FLAGS.contains(&name) {
            if name == "print-selkies-env" {
                match parse_optional_bool(inline) {
                    Ok(value) => print_selkies_env = value,
                    Err(error) => return Parsed::Error(error),
                }
            }
            qemu_args.push(arg.clone());
            continue;
        }

        selkies_args.push(arg.clone());
    }

    if attach_flag == Some(false) && explicit_wayland_display {
        return Parsed::Error(
            "--wayland-display attaches to an external compositor and cannot be combined with --attach=false"
                .to_owned(),
        );
    }
    let attach = attach_flag.unwrap_or(false) || explicit_wayland_display;

    if print_selkies_env && attach {
        return Parsed::Error(
            "--attach / --wayland-display cannot be combined with --print-selkies-env".to_owned(),
        );
    }
    if attach && has_fixed_resolution {
        return Parsed::Error(
            "--fixed-resolution is only valid in integrated mode or with --print-selkies-env"
                .to_owned(),
        );
    }
    let server_option = selkies_args
        .iter()
        .find(|arg| *arg != "--debug" && !arg.starts_with("--debug="));
    if (attach || print_selkies_env)
        && let Some(option) = server_option
    {
        let mode = if print_selkies_env {
            "--print-selkies-env"
        } else {
            "--attach"
        };
        return Parsed::Error(format!(
            "unexpected option {option:?} (Selkies server options are only accepted in integrated mode, not with {mode})"
        ));
    }

    Parsed::Run(ParsedArgs {
        qemu_args,
        selkies_args,
        attach,
        explicit_runtime_dir,
    })
}

/// Resolves Selkies server settings for integrated `selkies qemu` mode.
///
/// Precedence matches `selkies`: explicit CLI flags > explicit environment variables >
/// QEMU-probed capability defaults (including `SELKIES_WAYLAND=true`).
pub fn resolve_integrated_settings(
    selkies_args: &[String],
    caps: &DetectedCapabilities,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Settings {
    let mut defaults = selkies_env_pairs(caps);
    if getenv("SELKIES_WAYLAND").is_none() && getenv("PIXELFLUX_WAYLAND").is_none() {
        defaults.push(("SELKIES_WAYLAND", "true".to_owned()));
    }
    Settings::parse(selkies_args, &|name| {
        getenv(name).or_else(|| {
            defaults
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        })
    })
}

/// Entry point for `selkies qemu`.
pub fn main(argv: &[String], prog: &str) -> i32 {
    let parsed = match parse_args(argv) {
        Parsed::Help => {
            print!("{USAGE}");
            return 0;
        }
        Parsed::Version => {
            println!(
                "selkies {} ({})",
                env!("CARGO_PKG_VERSION"),
                crate::native_libraries()
            );
            println!("{}", crate::http::embedded::summary());
            return 0;
        }
        Parsed::Error(error) => {
            eprintln!("{prog}: {error}");
            return 2;
        }
        Parsed::Run(parsed) => parsed,
    };

    let action = match Config::parse(&parsed.qemu_args, |key| std::env::var(key).ok()) {
        Ok(action) => action,
        Err(error) => {
            eprintln!("{prog}: {error}");
            return 2;
        }
    };

    offer_bundled_tools();
    match action {
        Action::Help => {
            print!("{USAGE}");
            0
        }
        Action::Version => {
            println!(
                "selkies {} ({})",
                env!("CARGO_PKG_VERSION"),
                crate::native_libraries()
            );
            println!("{}", crate::http::embedded::summary());
            0
        }
        Action::PrintSelkiesEnv(request) => {
            crate::log::configure(debug_wanted(&parsed.selkies_args));
            run_print_env(&request, prog)
        }
        Action::Run(config) if parsed.attach => {
            crate::log::configure(debug_wanted(&parsed.selkies_args));
            run_attach(&config, prog)
        }
        Action::Run(config) => run_integrated(
            config,
            &parsed.selkies_args,
            parsed.explicit_runtime_dir,
            prog,
        ),
    }
}

const UNHEARD: &str = "the guest's sound is not played";

/// Whether the command line and the environment leave it open where the guest's sound goes.
fn names_no_sound(config: &Config) -> bool {
    config.audio_mode == AudioMode::Pulse
        && config.pulse_server.is_none()
        && config.audio_sink.is_none()
        && config.audio_source.is_none()
}

/// Whether the settings leave it open which GPU the server uses.
fn names_no_gpu(settings: &Settings) -> bool {
    settings.render_dri().is_empty()
        && settings.encode_dri().is_empty()
        && settings.gpu_id().is_empty()
        && settings.auto_gpu() == "true"
}

/// `node`, the GPU of QEMU's display, where this user may use it as well: a compositor on another
/// one cannot show the guest's pictures.
fn shared_gpu(node: PathBuf) -> Option<PathBuf> {
    let opened = fs::OpenOptions::new().read(true).write(true).open(&node);
    match opened {
        Ok(_) => {
            info!(target: "qemu", "using the GPU of QEMU's display, {}", node.display());
            Some(node)
        }
        Err(error) => {
            let node = node.display();
            warn!(target: "qemu", "the GPU of QEMU's display cannot be used, {node}: {error}");
            None
        }
    }
}

/// A sound server for this process alone, as a session has one ([`Session::sound_server`]): the
/// server makes the sink it records there, and the guest plays into it. It ends with this, and
/// nothing else does: QEMU itself may be a child of this process, from the script that ran both.
struct OwnSound(Session);

impl OwnSound {
    fn start() -> Option<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let mut own = match Session::new_in(base.as_deref(), std::env::vars().collect()) {
            Ok(session) => Self(session),
            Err(error) => {
                warn!(target: "audio", "no directory for a sound server: {error}");
                return None;
            }
        };
        own.0.tied = true;
        own.0.sound_server()?;
        Some(own)
    }

    fn server(&self) -> Option<&str> {
        self.0.env.get("PULSE_SERVER").map(String::as_str)
    }
}

impl Drop for OwnSound {
    fn drop(&mut self) {
        self.0.stop_started();
    }
}

/// Lets the bridge find `pacat` and `pactl` in the bundle, where the host has none.
fn offer_bundled_tools() {
    let Some(bundle) = Bundle::locate() else {
        return;
    };
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    if !path.is_empty() {
        path.push(":");
    }
    path.push(bundle.libexec());
    // SAFETY: called single-threaded, before any runtime is made.
    unsafe { std::env::set_var("PATH", path) };
}

/// The server's own debug setting, for the modes that start no server.
fn debug_wanted(selkies_args: &[String]) -> bool {
    Settings::parse(selkies_args, &|name| std::env::var(name).ok())
        .debug()
        .on
}

fn run_print_env(request: &ProfileRequest, prog: &str) -> i32 {
    let runtime = match build_runtime(2) {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("{prog}: {error}");
            return 1;
        }
    };
    let result = runtime.block_on(async {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::select! {
            res = resolve_capabilities(request, shutdown_rx) => res,
            name = server::shutdown_signal() => {
                let _ = shutdown_tx.send(true);
                Err(format!("canceled by {name}"))
            }
        }
    });
    match result {
        Ok(caps) => {
            if let Some(mute) = caps.mute {
                warn!(target: "audio", "{UNHEARD}: {mute}");
            }
            print!("{}", render_selkies_env(&caps, request.format));
            0
        }
        Err(error) => {
            error!(target: "qemu", "probe failed: {error}");
            eprintln!("{prog}: {error}");
            1
        }
    }
}

fn run_attach(config: &Config, prog: &str) -> i32 {
    let runtime = match build_runtime(2) {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("{prog}: {error}");
            return 1;
        }
    };
    let result = runtime.block_on(async {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_task = tokio::spawn(async move {
            let name = server::shutdown_signal().await;
            info!(target: "main", "Received {name}, shutting down");
            let _ = shutdown_tx.send(true);
        });
        let outcome = selkies_qemu::run(
            config,
            watch::channel([0; 2]).1,
            agent::files().1,
            shutdown_rx,
        )
        .await;
        signal_task.abort();
        outcome
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            error!(target: "qemu", "session ended with an error: {error}");
            eprintln!("{prog}: {error}");
            1
        }
    }
}

/// Creates the directory `--runtime-dir` names, for this user alone, where it is missing: the
/// compositor binds its socket there first of all.
fn make_runtime_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn run_integrated(
    mut config: Box<Config>,
    selkies_args: &[String],
    explicit_runtime_dir: bool,
    prog: &str,
) -> i32 {
    let Some(runtime_dir) = config.runtime_dir.as_deref() else {
        eprintln!(
            "{prog}: XDG_RUNTIME_DIR is required in integrated mode (or pass --runtime-dir PATH)"
        );
        return 1;
    };
    if explicit_runtime_dir {
        if let Err(error) = make_runtime_dir(runtime_dir) {
            eprintln!("{prog}: create {}: {error}", runtime_dir.display());
            return 1;
        }
        // SAFETY: called single-threaded before creating the Tokio runtime.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime_dir) };
    }
    if let Some(xkb) = Bundle::locate().and_then(|bundle| {
        bundle.xkb_fallback(
            bundle::host_xkb(),
            std::env::var_os(bundle::XKB_VAR).is_some(),
        )
    }) {
        // SAFETY: called single-threaded before creating the Tokio runtime.
        unsafe { std::env::set_var(bundle::XKB_VAR, xkb) };
    }

    // Validate user-supplied server configuration before waiting on QEMU or bringing up the
    // compositor so missing credentials, listen settings, or `--wayland=false` fail fast.
    let preflight = resolve_integrated_settings(
        selkies_args,
        &DetectedCapabilities {
            graphic_consoles: config.consoles,
            audio_out: config.audio_mode.plays_output(),
            audio_in: config.audio_mode.captures_input() && config.microphone,
            mute: None,
            render_node: None,
            clipboard: config.clipboard,
            webcam: false,
            agent: false,
            uploads: None,
            qmp: false,
            fixed_resolution: config.fixed_resolution,
        },
        &|name| std::env::var(name).ok(),
    );
    if !preflight.wayland().on {
        eprintln!(
            "{prog}: integrated mode requires Wayland; omit --wayland=false / SELKIES_WAYLAND=false"
        );
        return http::EXIT_CONFIG_ERROR;
    }
    if let Err(refused) = http::require_configured_credentials(&preflight) {
        eprintln!("{prog}: {refused}");
        return refused.exit_code();
    }
    if let Err(refused) = http::require_one_listen_setting(&preflight) {
        eprintln!("{prog}: {refused}");
        return refused.exit_code();
    }

    crate::log::configure(preflight.debug().on);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    server::configure_video_allocations();

    // Probe QEMU capabilities on a temporary current-thread runtime that exits completely
    // before we call `quarantine::apply_to_process` (which mutates process env vars and must
    // run single-threaded before the multi-threaded server runtime spawns workers).
    let probe_runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            error!(target: "main", "failed to create probe runtime: {error}");
            eprintln!("{prog}: {error}");
            return 1;
        }
    };
    let profile_req = config.profile_request();
    let wants_sound = preflight.audio_enabled().on && names_no_sound(&config);
    let mut sound = None;
    let probe_outcome = probe_runtime.block_on(async {
        let (probe_shutdown_tx, probe_shutdown_rx) = watch::channel(false);
        let resolved = async {
            let mut caps = resolve_capabilities(&profile_req, probe_shutdown_rx).await?;
            if caps.mute.is_some() && wants_sound {
                sound = OwnSound::start();
                // Where the tools are missing, they still are.
                if let Some(own) = &sound {
                    caps.mute = missing_for_sound(own.server()).await;
                    caps.audio_out = caps.mute.is_none();
                    caps.audio_in = caps.audio_out && profile_req.microphone;
                }
            }
            Ok::<_, String>(caps)
        };
        tokio::select! {
            res = resolved => Ok(res),
            name = server::shutdown_signal() => {
                let _ = probe_shutdown_tx.send(true);
                info!(target: "main", "Received {name}, shutting down");
                Err(())
            }
        }
    });
    drop(probe_runtime);

    let mut caps = match probe_outcome {
        Err(()) => return 0,
        Ok(Ok(caps)) => caps,
        Ok(Err(error)) => {
            error!(target: "qemu", "capability probe failed: {error}");
            eprintln!("{prog}: {error}");
            return 1;
        }
    };
    if let Some(mute) = caps.mute {
        warn!(target: "audio", "{UNHEARD}: {mute}");
        sound = None;
    }
    caps.render_node = caps
        .render_node
        .filter(|_| names_no_gpu(&preflight))
        .and_then(shared_gpu);
    if let Some(server) = sound.as_ref().and_then(OwnSound::server) {
        config.pulse_server = Some(server.to_owned());
        // SAFETY: called single-threaded, between the probe's runtime and the server's.
        unsafe { std::env::set_var("PULSE_SERVER", server) };
    }

    let uploads = caps.agent.then(|| {
        UploadsFolder::new(&selkies_draw::dirs::state_home().join("selkies")).inspect_err(|error| {
            warn!(target: "qemu", "no uploads to the guest, for want of a folder: {error}");
        })
    });
    let uploads = uploads.and_then(Result::ok);
    caps.uploads = uploads
        .as_ref()
        .map(|uploads| uploads.folder.path().to_string_lossy().into_owned());

    let resolved =
        resolve_integrated_settings(selkies_args, &caps, &|name| std::env::var(name).ok());
    if !resolved.wayland().on {
        eprintln!(
            "{prog}: integrated mode requires Wayland; omit --wayland=false / SELKIES_WAYLAND=false"
        );
        return http::EXIT_CONFIG_ERROR;
    }
    if let Err(refused) = http::require_configured_credentials(&resolved) {
        error!(target: "main", "{refused}");
        eprintln!("{prog}: {refused}");
        return refused.exit_code();
    }
    if let Err(refused) = http::require_one_listen_setting(&resolved) {
        error!(target: "main", "{refused}");
        eprintln!("{prog}: {refused}");
        return refused.exit_code();
    }

    crate::log::configure(resolved.debug().on);
    for token in &resolved.unknown_args {
        if token.starts_with('-') {
            warn!(
                target: "settings",
                "Ignoring unrecognized argument {}",
                token.split('=').next().unwrap_or(token)
            );
        }
    }
    config
        .webcam_socket
        .get_or_insert_with(|| crate::webcam::webcam_socket_path_in(&resolved).into());
    let (guest, files) = agent::files();
    if caps.agent {
        let agent = guest.presence();
        machine::watch_agent(move || agent.is_missing());
    }
    // Where the operator named a folder, the uploads are kept there as well.
    let recipient = caps.uploads.map(|own| {
        let root = crate::core::expand_user(resolved.file_manager_path());
        Arc::new(ToGuest {
            removes: root == Path::new(&own),
            root: FileRoot::new(selkies_confine::realpath(&root)),
            guest,
        }) as Arc<dyn Recipient>
    });
    let quarantine_mode = quarantine::Mode::parse(resolved.quarantine_xdg());
    settings::install(resolved);
    if let Some(root) = quarantine::apply_to_process(quarantine_mode) {
        info!(
            target: "main",
            "The session's writes are quarantined ({}) under {}",
            quarantine_mode.name(),
            root.display()
        );
    }

    // Uploads are only for as long as the server runs.
    let _uploads = uploads;
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            error!(target: "main", "failed to create async runtime: {error}");
            eprintln!("{prog}: {error}");
            return 1;
        }
    };

    runtime.block_on(async {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_received = Arc::new(AtomicBool::new(false));
        let signal_task = tokio::spawn({
            let shutdown_tx = shutdown_tx.clone();
            let signal_received = Arc::clone(&signal_received);
            async move {
                let name = server::shutdown_signal().await;
                info!(target: "main", "Received {name}, shutting down");
                signal_received.store(true, Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
            }
        });

        let (wayland_tx, wayland_rx) = oneshot::channel();
        let (densities_tx, densities) = watch::channel([0; 2]);
        let mut server_task = tokio::spawn(server::run_with_hooks(RunHooks {
            wayland_ready: Some(wayland_tx),
            shutdown: Some(shutdown_rx.clone()),
            densities: Some(densities_tx),
            recipient,
        }));

        let mut startup_shutdown_rx = shutdown_rx.clone();
        let wayland_socket = tokio::select! {
            ready = wayland_rx => match ready {
                Ok(Some(socket)) => socket,
                Ok(None) | Err(_) => {
                    let signaled = signal_received.load(Ordering::SeqCst);
                    let _ = shutdown_tx.send(true);
                    let server_res = server_task.await;
                    signal_task.abort();
                    if signaled {
                        return 0;
                    }
                    if let Ok(Err(error)) = server_res {
                        error!(target: "main", "Error in server: {error}");
                        eprintln!("{prog}: {error}");
                    } else {
                        eprintln!("{prog}: embedded Wayland compositor did not start");
                    }
                    return 1;
                }
            },
            res = &mut server_task => {
                let signaled = signal_received.load(Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
                signal_task.abort();
                return finish_server_exit(res, signaled, prog);
            }
            () = wait_shutdown(&mut startup_shutdown_rx) => {
                let signaled = signal_received.load(Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
                let server_res = server_task.await;
                signal_task.abort();
                return finish_server_exit(server_res, signaled, prog);
            }
        };

        config.wayland_display = wayland_socket;
        if config.microphone {
            // The host's default source may be a microphone in its room.
            let ours = || crate::audio::VIRTUAL_MIC_SOURCE.to_owned();
            config.audio_source.get_or_insert_with(ours);
        }
        if let Transport::Qmp { socket } = &config.transport
            && settings::settings().vm_controls().on
            && let Some(presses) = machine::buttons()
        {
            tokio::spawn(press_buttons(socket.clone(), presses));
        }
        info!(
            target: "qemu",
            "attaching QEMU bridge to embedded Wayland compositor {:?}",
            config.wayland_display
        );

        let mut bridge_task =
            tokio::spawn(
                async move { selkies_qemu::run(&config, densities, files, shutdown_rx).await },
            );

        let exit_code = tokio::select! {
            res = &mut bridge_task => {
                let signaled = signal_received.load(Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
                let _ = server_task.await;
                match res {
                    Ok(Ok(())) => 0,
                    Ok(Err(_)) if signaled => 0,
                    Ok(Err(error)) => {
                        error!(target: "qemu", "session ended with an error: {error}");
                        eprintln!("{prog}: {error}");
                        1
                    }
                    Err(error) => {
                        error!(target: "qemu", "bridge task panicked: {error}");
                        eprintln!("{prog}: {error}");
                        1
                    }
                }
            }
            res = &mut server_task => {
                let signaled = signal_received.load(Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
                if tokio::time::timeout(Duration::from_secs(5), &mut bridge_task)
                    .await
                    .is_err()
                {
                    bridge_task.abort();
                    let _ = bridge_task.await;
                }
                finish_server_exit(res, signaled, prog)
            }
        };
        signal_task.abort();
        exit_code
    })
}

/// Passes the presses of the machine's buttons on to QEMU.
async fn press_buttons(socket: PathBuf, mut presses: mpsc::Receiver<machine::Button>) {
    while let Some(button) = presses.recv().await {
        let command = match button {
            machine::Button::Reset => "system_reset",
            machine::Button::Power => "system_powerdown",
        };
        match qmp::run_command(&socket, command).await {
            Ok(()) => info!(target: "qemu", "QEMU took {command}"),
            Err(error) => warn!(target: "qemu", "{command} failed: {error}"),
        }
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

fn finish_server_exit(
    res: Result<Result<(), String>, tokio::task::JoinError>,
    signaled: bool,
    prog: &str,
) -> i32 {
    match res {
        Ok(Ok(())) => 0,
        Ok(Err(_)) if signaled => 0,
        Ok(Err(error)) => {
            error!(target: "main", "Error in server: {error}");
            eprintln!("{prog}: {error}");
            1
        }
        Err(error) => {
            error!(target: "main", "Server task failed: {error}");
            eprintln!("{prog}: {error}");
            1
        }
    }
}

fn build_runtime(worker_threads: usize) -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .map_err(|error| format!("create async runtime: {error}"))
}

fn parse_optional_bool(raw: Option<&str>) -> Result<bool, String> {
    let Some(raw) = raw else {
        return Ok(true);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        _ => Err(format!("boolean value {raw:?} must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn a_runtime_directory_that_is_missing_is_made_for_the_user_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("run/vm");
        for _ in 0..2 {
            make_runtime_dir(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        fs::write(home.path().join("file"), "").unwrap();
        assert!(make_runtime_dir(&home.path().join("file")).is_err());
    }

    #[test]
    fn splits_qemu_and_selkies_options_in_integrated_mode() {
        let parsed = parse_args(&argv(&[
            "--qmp",
            "/run/qemu.qmp",
            "--wait",
            "--port",
            "8080",
            "--enable-basic-auth=false",
            "--audio-sink=output",
            "--fixed-resolution",
            "1920x1080",
            "--",
            "--public",
            "--debug",
        ]));
        let Parsed::Run(args) = parsed else {
            panic!("expected Parsed::Run, got {parsed:?}");
        };
        assert!(!args.attach);
        assert_eq!(
            args.qemu_args,
            argv(&[
                "--qmp",
                "/run/qemu.qmp",
                "--wait",
                "--audio-sink=output",
                "--fixed-resolution",
                "1920x1080",
            ])
        );
        assert_eq!(
            args.selkies_args,
            argv(&[
                "--port",
                "8080",
                "--enable-basic-auth=false",
                "--public",
                "--debug"
            ])
        );
        let Action::Run(cfg) = Config::parse(&args.qemu_args, |_| None).unwrap() else {
            panic!("expected Action::Run");
        };
        assert!(cfg.wait_for_qemu);
        assert_eq!(cfg.audio_sink.as_deref(), Some("output"));
        assert_eq!(cfg.fixed_resolution, Some((1920, 1080)));
    }

    #[test]
    fn explicit_wayland_display_or_attach_selects_external_compositor_mode() {
        let Parsed::Run(via_flag) = parse_args(&argv(&["--attach", "--qmp", "/run/qemu.qmp"]))
        else {
            panic!("expected attach run");
        };
        assert!(via_flag.attach);

        let Parsed::Run(via_display) = parse_args(&argv(&[
            "--qmp",
            "/run/qemu.qmp",
            "--wayland-display",
            "wayland-1",
        ])) else {
            panic!("expected attach via wayland-display");
        };
        assert!(via_display.attach);

        // `--debug` is the log's in every mode; the server's other options need the server.
        let Parsed::Run(debugged) = parse_args(&argv(&["--print-selkies-env", "--debug"])) else {
            panic!("expected a profile run");
        };
        assert!(debug_wanted(&debugged.selkies_args));
        assert!(matches!(
            parse_args(&argv(&[
                "--attach",
                "--qmp",
                "/run/qemu.qmp",
                "--port=8080"
            ])),
            Parsed::Error(_)
        ));
        assert!(matches!(
            parse_args(&argv(&["--print-selkies-env", "--port=8080"])),
            Parsed::Error(_)
        ));
        assert!(matches!(
            parse_args(&argv(&[
                "--attach",
                "--qmp",
                "/run/qemu.qmp",
                "--fixed-resolution",
                "1920x1080",
            ])),
            Parsed::Error(_)
        ));
        assert!(matches!(
            parse_args(&argv(&[
                "--attach=false",
                "--wayland-display=wayland-0",
                "--qmp",
                "/run/qemu.qmp",
            ])),
            Parsed::Error(_)
        ));
    }

    #[test]
    fn integrated_settings_apply_qemu_profile_while_letting_user_override() {
        let caps = DetectedCapabilities {
            graphic_consoles: 1,
            audio_out: true,
            audio_in: false,
            mute: None,
            render_node: None,
            clipboard: true,
            webcam: false,
            agent: false,
            uploads: None,
            qmp: false,
            fixed_resolution: Some((1920, 1080)),
        };
        let env = env_map(&[("SELKIES_PORT", "9090")]);
        let settings = resolve_integrated_settings(
            &argv(&["--enable-basic-auth=false", "--framerate=120"]),
            &caps,
            &env,
        );
        assert!(settings.wayland().on);
        assert_eq!(settings.port(), 9090);
        assert!(!settings.enable_basic_auth().on);
        assert!(!settings.gamepad_enabled().on);
        assert!(settings.gamepad_enabled().locked);
        assert!(settings.audio_enabled().on);
        assert!(!settings.microphone_enabled().on);
        assert!(settings.microphone_enabled().locked);
        assert!(settings.webcam_enabled().locked && !settings.webcam_enabled().on);
        assert_eq!(settings.enable_clipboard(), "true");
        assert_eq!(settings.client_payload()["clipboard_crlf"]["value"], true);
        assert!(!settings.enable_binary_clipboard().on);
        assert!(settings.enable_binary_clipboard().locked);
        assert!(settings.manual_resolution().on);
        assert_eq!(settings.manual_width(), 1920);
        assert_eq!(settings.manual_height(), 1080);

        // User explicitly overriding a profile default wins.
        let user_env = env_map(&[
            ("SELKIES_ENABLE_CLIPBOARD", "false"),
            ("SELKIES_CLIPBOARD_CRLF", "false"),
        ]);
        let overridden = resolve_integrated_settings(&[], &caps, &user_env);
        assert_eq!(overridden.enable_clipboard(), "false");
        assert!(!overridden.clipboard_crlf().on);

        let caps = DetectedCapabilities {
            webcam: true,
            qmp: false,
            ..caps
        };
        let settings = resolve_integrated_settings(&[], &caps, &env);
        assert!(settings.webcam_enabled().on);
        assert_eq!(settings.webcam_pixel_format(), "MJPEG");
    }

    #[test]
    fn help_and_version_and_missing_value_return_expected_variants() {
        assert_eq!(parse_args(&argv(&["--help"])), Parsed::Help);
        assert_eq!(parse_args(&argv(&["-h"])), Parsed::Help);
        assert_eq!(parse_args(&argv(&["--version"])), Parsed::Version);
        assert!(matches!(parse_args(&argv(&["--qmp"])), Parsed::Error(_)));
    }

    #[test]
    fn a_folder_for_uploads_is_private_and_goes_with_its_process() {
        let state = tempfile::tempdir().unwrap();
        let left = state.path().join("vm-uploads/vm-left/dir");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("half"), "x").unwrap();
        let first = UploadsFolder::new(state.path()).unwrap();
        assert!(!left.exists(), "what a killed process left is removed");
        let second = UploadsFolder::new(state.path()).unwrap();
        let folder = first.folder.path().to_owned();
        assert!(folder.is_dir() && second.folder.path() != folder);
        for private in [&folder, folder.parent().unwrap()] {
            let mode = fs::metadata(private).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", private.display());
        }
        drop(first);
        assert!(!folder.exists() && second.folder.path().is_dir());
    }

    #[tokio::test]
    async fn an_upload_is_handed_over_by_descriptor_and_removed_from_its_folder() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        for (removes, name) in [(true, "dir/own"), (false, "dir/kept")] {
            fs::write(root.join(name), "data").unwrap();
            // Without a guest's agent nobody takes it.
            let (guest, _) = agent::files();
            let to_guest = ToGuest {
                root: FileRoot::new(root.clone()),
                removes,
                guest,
            };
            assert!(to_guest.ready().is_err());
            assert!(to_guest.deliver(name, oneshot::channel().0).await.is_err());
            assert_eq!(root.join(name).exists(), !removes);
            // Nor is what is no file, or no longer there, handed over.
            for other in ["dir", "gone", "../gone"] {
                assert!(to_guest.deliver(other, oneshot::channel().0).await.is_err());
            }
        }
        assert!(root.join("dir").is_dir());
    }

    #[test]
    fn the_gpu_of_qemus_display_is_used_unless_another_is_named() {
        let caps = DetectedCapabilities {
            graphic_consoles: 1,
            audio_out: false,
            audio_in: false,
            mute: None,
            render_node: Some("/dev/dri/renderD129".into()),
            clipboard: false,
            webcam: false,
            agent: false,
            uploads: None,
            qmp: false,
            fixed_resolution: None,
        };
        let settings = resolve_integrated_settings(&[], &caps, &env_map(&[]));
        assert_eq!(settings.render_dri(), "/dev/dri/renderD129");
        assert_eq!(settings.encode_dri(), "/dev/dri/renderD129");

        let caps = DetectedCapabilities {
            render_node: None,
            ..caps
        };
        let open = |args: &[&str], env: &[(&str, &str)]| {
            names_no_gpu(&resolve_integrated_settings(
                &argv(args),
                &caps,
                &env_map(env),
            ))
        };
        assert!(open(&[], &[]));
        assert!(!open(&["--gpu-id=1"], &[]));
        assert!(!open(&["--auto-gpu=intel"], &[]));
        assert!(!open(&["--auto-gpu=false"], &[]));
        assert!(!open(&["--encode-dri=/dev/dri/renderD128"], &[]));
        assert!(!open(&[], &[("SELKIES_RENDER_DRI", "/dev/dri/renderD128")]));
    }

    #[test]
    fn a_sound_server_of_its_own_is_for_who_named_none() {
        let open = |args: &[&str], env: &[(&str, &str)]| {
            let env = env_map(env);
            let args = [&["--qmp", "/tmp/qmp"], args].concat();
            match Config::parse(argv(&args), env) {
                Ok(Action::Run(config)) => names_no_sound(&config),
                other => panic!("{other:?}"),
            }
        };
        assert!(open(&[], &[]));
        assert!(open(&["--microphone"], &[]));
        assert!(!open(&["--audio-sink", "output"], &[]));
        assert!(!open(&["--audio-source", "mic"], &[]));
        assert!(!open(&["--pulse-server", "unix:/run/pulse"], &[]));
        assert!(!open(&[], &[("PULSE_SERVER", "unix:/run/pulse")]));
        assert!(!open(&["--audio-mode", "null"], &[]));
    }

    #[test]
    fn a_sound_server_of_its_own_that_never_came_up_takes_nothing_with_it() {
        let mut machine = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let session = Session::new_in(None, super::super::session::Env::new()).unwrap();
        drop(OwnSound(session));
        assert!(machine.try_wait().unwrap().is_none(), "it runs on");
        machine.kill().unwrap();
        machine.wait().unwrap();
    }

    #[test]
    fn a_sound_server_of_its_own_ends_with_what_holds_it() {
        use crate::commands::session::answers;
        if crate::core::which("pulseaudio").is_none() {
            return;
        }
        let mut machine = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let own = OwnSound::start().expect("it comes up");
        let server = own.server().unwrap().to_owned();
        let dir = own.0.runtime_dir.clone();
        assert_eq!(server, format!("unix:{}/pulse/native", dir.display()));
        let socket = dir.join("pulse/native");
        assert!(answers(&socket));
        drop(own);
        assert!(!dir.exists() && !answers(&socket));
        assert!(machine.try_wait().unwrap().is_none(), "it runs on");
        machine.kill().unwrap();
        machine.wait().unwrap();
    }
}
