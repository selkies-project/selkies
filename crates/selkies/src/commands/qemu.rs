// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies qemu`: stream a running QEMU D-Bus VM through Selkies in one command.
//!
//! By default (`selkies qemu --qmp ...` or `--dbus-addr ...`), this subcommand probes QEMU for
//! its active graphic consoles, D-Bus audio, and `qemu-vdagent` clipboard, applies the tailored
//! `SELKIES_*` defaults (without overriding settings the user explicitly passed), brings up
//! Selkies' embedded Wayland streaming server, and runs the `selkies-qemu` D-Bus ↔ Wayland
//! bridge in the same process with unified signal shutdown.
//!
//! Passing `--attach` or an explicit `--wayland-display NAME` attaches the bridge to an
//! already-running Wayland compositor instead of starting the embedded streaming server. Passing
//! `--print-selkies-env` prints the resolved `SELKIES_*` profile and exits.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use log::{error, info, warn};
use selkies_qemu::agent;
use selkies_qemu::config::{Action, Config, Transport, USAGE};
use selkies_qemu::profile::{
    DetectedCapabilities, ProfileRequest, render_selkies_env, resolve_capabilities,
    selkies_env_pairs,
};
use selkies_qemu::qmp;
use tokio::sync::{mpsc, oneshot, watch};

use crate::http;
use crate::machine;
use crate::quarantine;
use crate::server::{self, RunHooks};
use crate::settings::{self, Settings};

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
        // SAFETY: called single-threaded before creating the Tokio runtime.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", runtime_dir) };
    }

    // Validate user-supplied server configuration before waiting on QEMU or bringing up the
    // compositor so missing credentials, listen settings, or `--wayland=false` fail fast.
    let preflight = resolve_integrated_settings(
        selkies_args,
        &DetectedCapabilities {
            graphic_consoles: config.consoles,
            audio_out: config.audio_mode.plays_output(),
            audio_in: config.audio_mode.captures_input() && config.microphone,
            clipboard: config.clipboard,
            webcam: false,
            agent: false,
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
    let probe_outcome = probe_runtime.block_on(async {
        let (probe_shutdown_tx, probe_shutdown_rx) = watch::channel(false);
        tokio::select! {
            res = resolve_capabilities(&profile_req, probe_shutdown_rx) => Ok(res),
            name = server::shutdown_signal() => {
                let _ = probe_shutdown_tx.send(true);
                info!(target: "main", "Received {name}, shutting down");
                Err(())
            }
        }
    });
    drop(probe_runtime);

    let caps = match probe_outcome {
        Err(()) => return 0,
        Ok(Ok(caps)) => caps,
        Ok(Err(error)) => {
            error!(target: "qemu", "capability probe failed: {error}");
            eprintln!("{prog}: {error}");
            return 1;
        }
    };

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
            recipient: None,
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

        let (_, files) = agent::files();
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
            clipboard: true,
            webcam: false,
            agent: false,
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
}
