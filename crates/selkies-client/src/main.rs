/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Standalone native Selkies client executable.
//!
//! Launches the borderless multi-window native desktop Session Hub when invoked with no arguments,
//! connects directly to a Selkies server via `--connect <url>`, prepares a SealSkin workspace via
//! `--sealskin <url>`, parses `selkies://` URL or `.selkies` file handoffs via `--open-url` /
//! `--open-file`, registers or removes opt-in OS URL/MIME handlers via `--register-handlers` /
//! `--unregister-handlers`, and preserves the headless NDJSON `--agent` UI automation loop.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use log::{LevelFilter, Log, Metadata, Record};
use selkies_app::app_info;
use selkies_app::front::SealSkinLaunchConfig;
use selkies_app::handlers::{
    HandlerOptions, HandoffIntent, parse_handoff_file, parse_handoff_url, register_handlers,
    unregister_handlers,
};
use selkies_client_core::{AuthConfig, ClientConfig};
use selkies_sealskin::ServerProfile;
use selkies_ui::agent::{dispatch_line, format_reply_line};
use selkies_ui::contract::{UI_ABI_VERSION, UiShellId};
use selkies_ui::runtime::SelkiesUi;

/// Parameters for launching the interactive desktop window from the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchArgs {
    data_dir: Option<PathBuf>,
    direct_connect: Option<ClientConfig>,
    sealskin: Option<SealSkinLaunchConfig>,
    shell: Option<UiShellId>,
    fullscreen: bool,
    grab_shortcut: Option<String>,
}

/// Parsed CLI invocation intent for `selkies-client`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CliAction {
    PrintHelp,
    PrintVersion,
    RunAgent,
    RegisterHandlers {
        dry_run: bool,
        applications_dir: Option<PathBuf>,
    },
    UnregisterHandlers {
        dry_run: bool,
        applications_dir: Option<PathBuf>,
    },
    LaunchDesktop(Box<LaunchArgs>),
}

/// Formats the CLI usage banner for the native client executable.
fn usage_text() -> String {
    let info = app_info();
    format!(
        "{name} {version} (ui abi v{UI_ABI_VERSION})\n\
         Usage:\n\
         \x20 {name}                                       Launch native Session Hub window\n\
         \x20 {name} --connect <url> [options]             Connect directly to a Selkies server\n\
         \x20 {name} --sealskin <url> [options]            Launch SealSkin workspace / app\n\
         \x20 {name} --open-url <url> | --open-file <path> Open a selkies:// handoff intent\n\
         \x20 {name} --register-handlers [--dry-run]       Opt-in OS selkies:// handler registration\n\
         \x20 {name} --unregister-handlers [--dry-run]     Remove OS selkies:// handler registration\n\
         \x20 {name} --agent                               Headless NDJSON UI audit loop\n\
         \x20 {name} --help | --version\n\
         \n\
         Options:\n\
         \x20 --username <user>         HTTP Basic username for --connect\n\
         \x20 --password <pass>         HTTP Basic password for --connect\n\
         \x20 --token <tok>             Session token for --connect\n\
         \x20 --display <id>            Target display ID (default: primary)\n\
         \x20 --pin <sha256:...>        Pin exact server TLS certificate SHA-256 fingerprint\n\
         \x20 --app-key <key>           SealSkin Application Key for --sealskin\n\
         \x20 --key-file <path>         SealSkin Key-File E2EE v2 path for --sealskin\n\
         \x20 --launch <app_id>         SealSkin app ID to launch immediately\n\
         \x20 --shell <tactile|aura|vector01|pulse>\n\
         \x20 --fullscreen              Start directly in borderless fullscreen\n\
         \x20 --grab-shortcut <spec>    Keyboard grab/fullscreen release chord (default: Ctrl+Alt+G)\n\
         \x20 --data-dir <dir>          Override encrypted vault and preferences directory",
        name = info.name,
        version = info.version,
    )
}

/// Formats the `--version` line for the native client executable.
fn version_text() -> String {
    let info = app_info();
    format!("{} {} (ui abi v{UI_ABI_VERSION})", info.name, info.version)
}

/// Runs the headless NDJSON `--agent` loop against `SelkiesUi` over `input` and `output`.
fn run_agent_loop(
    mut ui: SelkiesUi,
    input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = dispatch_line(&mut ui, trimmed);
        let serialized = format_reply_line(&reply)
            .unwrap_or_else(|err| format!(r#"{{"ok":false,"error":"{err}"}}"#));
        writeln!(output, "{serialized}")?;
        output.flush()?;
    }
    Ok(())
}

/// Parses command-line arguments into a typed [`CliAction`] without performing side effects.
fn parse_cli<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<CliAction, String> {
    let mut connect_url: Option<String> = None;
    let mut sealskin_url: Option<String> = None;
    let mut open_url: Option<String> = None;
    let mut open_file: Option<PathBuf> = None;
    let mut username: Option<String> = None;
    let mut password: Option<String> = None;
    let mut token: Option<String> = None;
    let mut display_id: Option<String> = None;
    let mut tls_pin: Option<String> = None;
    let mut app_key: Option<String> = None;
    let mut key_file: Option<PathBuf> = None;
    let mut launch_app: Option<String> = None;
    let mut shell: Option<UiShellId> = None;
    let mut fullscreen = false;
    let mut grab_shortcut: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut register = false;
    let mut unregister = false;
    let mut dry_run = false;

    while let Some(arg) = args.next() {
        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--agent" => return Ok(CliAction::RunAgent),
            "--register-handlers" => register = true,
            "--unregister-handlers" => unregister = true,
            "--dry-run" => dry_run = true,
            "--fullscreen" => fullscreen = true,
            "--connect" => {
                let val = next_value(&mut args, "--connect")?;
                connect_url = Some(val);
            }
            "--sealskin" => {
                let val = next_value(&mut args, "--sealskin")?;
                sealskin_url = Some(val);
            }
            "--open-url" => {
                let val = next_value(&mut args, "--open-url")?;
                open_url = Some(val);
            }
            "--open-file" => {
                let val = next_value(&mut args, "--open-file")?;
                open_file = Some(PathBuf::from(val));
            }
            "--username" => {
                username = Some(next_value(&mut args, "--username")?);
            }
            "--password" => {
                password = Some(next_value(&mut args, "--password")?);
            }
            "--token" => {
                token = Some(next_value(&mut args, "--token")?);
            }
            "--display" => {
                let val = next_value(&mut args, "--display")?;
                if !selkies_client_core::valid_display_id(&val) {
                    return Err(format!("invalid --display value: {val:?}"));
                }
                display_id = Some(val);
            }
            "--pin" => {
                tls_pin = Some(next_value(&mut args, "--pin")?);
            }
            "--app-key" => {
                app_key = Some(next_value(&mut args, "--app-key")?);
            }
            "--key-file" => {
                key_file = Some(PathBuf::from(next_value(&mut args, "--key-file")?));
            }
            "--launch" => {
                launch_app = Some(next_value(&mut args, "--launch")?);
            }
            "--shell" => {
                let val = next_value(&mut args, "--shell")?;
                let parsed = UiShellId::parse(&val).ok_or_else(|| {
                    format!(
                        "invalid --shell value {val:?} (expected tactile, aura, vector01, or pulse)"
                    )
                })?;
                shell = Some(parsed);
            }
            "--grab-shortcut" => {
                grab_shortcut = Some(next_value(&mut args, "--grab-shortcut")?);
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(next_value(&mut args, "--data-dir")?));
            }
            other => {
                return Err(format!("unknown argument: {other}\n{}", usage_text()));
            }
        }
    }

    if register && unregister {
        return Err("--register-handlers and --unregister-handlers cannot be combined".to_owned());
    }
    if register {
        return Ok(CliAction::RegisterHandlers {
            dry_run,
            applications_dir: data_dir,
        });
    }
    if unregister {
        return Ok(CliAction::UnregisterHandlers {
            dry_run,
            applications_dir: data_dir,
        });
    }

    let mut direct_connect: Option<ClientConfig> = None;
    let mut sealskin: Option<SealSkinLaunchConfig> = None;

    // Resolve `--open-file` or `--open-url` handoff intent first when no explicit `--connect` or
    // `--sealskin` was given.
    if let Some(path) = open_file {
        match parse_handoff_file(&path).map_err(|e| e.to_string())? {
            HandoffIntent::DirectConnect {
                config,
                shell: h_shell,
                fullscreen: h_fs,
            } => {
                direct_connect = Some(config);
                if shell.is_none() {
                    shell = h_shell;
                }
                fullscreen |= h_fs;
            }
            HandoffIntent::SealSkinLaunch {
                server_url,
                app_id,
                open_url: h_open,
                app_key: h_key,
            } => {
                sealskin = Some(SealSkinLaunchConfig {
                    server_url,
                    app_key: app_key.clone().or(h_key),
                    key_file: key_file.clone(),
                    launch_app_id: launch_app.clone().or(app_id),
                    open_url: open_url.clone().or(h_open),
                });
            }
        }
    } else if let Some(ref raw_url) = open_url
        && connect_url.is_none()
        && sealskin_url.is_none()
    {
        match parse_handoff_url(raw_url).map_err(|e| e.to_string())? {
            HandoffIntent::DirectConnect {
                config,
                shell: h_shell,
                fullscreen: h_fs,
            } => {
                direct_connect = Some(config);
                if shell.is_none() {
                    shell = h_shell;
                }
                fullscreen |= h_fs;
            }
            HandoffIntent::SealSkinLaunch {
                server_url,
                app_id,
                open_url: h_open,
                app_key: h_key,
            } => {
                sealskin = Some(SealSkinLaunchConfig {
                    server_url,
                    app_key: app_key.clone().or(h_key),
                    key_file: key_file.clone(),
                    launch_app_id: launch_app.clone().or(app_id),
                    open_url: h_open,
                });
            }
        }
    }

    if let Some(url) = connect_url {
        let mut cfg = ClientConfig::new(url);
        if let Some(tok) = token {
            cfg.auth = AuthConfig::Token { token: tok };
        } else if let Some(user) = username {
            cfg.auth = AuthConfig::Basic {
                username: user,
                password: password.unwrap_or_default(),
            };
        }
        if let Some(disp) = display_id {
            cfg.display_id = disp;
        }
        cfg.tls_fingerprint = tls_pin;
        direct_connect = Some(cfg);
    } else if let Some(cfg) = direct_connect.as_mut() {
        if let Some(tok) = token {
            cfg.auth = AuthConfig::Token { token: tok };
        } else if let Some(user) = username {
            cfg.auth = AuthConfig::Basic {
                username: user,
                password: password.unwrap_or_default(),
            };
        }
        if let Some(disp) = display_id {
            cfg.display_id = disp;
        }
        if tls_pin.is_some() {
            cfg.tls_fingerprint = tls_pin;
        }
    }

    if let Some(url) = sealskin_url {
        let profile = ServerProfile::new("CLI", url);
        sealskin = Some(SealSkinLaunchConfig {
            server_url: profile.url,
            app_key,
            key_file,
            launch_app_id: launch_app,
            open_url,
        });
    }

    Ok(CliAction::LaunchDesktop(Box::new(LaunchArgs {
        data_dir,
        direct_connect,
        sealskin,
        shell,
        fullscreen,
        grab_shortcut,
    })))
}

fn next_value<'a>(args: &mut impl Iterator<Item = &'a str>, flag: &str) -> Result<String, String> {
    match args.next() {
        Some(val) if !val.is_empty() => Ok(val.to_owned()),
        _ => Err(format!("{flag} requires a value\n{}", usage_text())),
    }
}

/// Writes what the program has to say of itself to the terminal it was started from: warnings of
/// every part, and its own notes as well where `RUST_LOG` names a level.
struct Terminal(LevelFilter);

impl Log for Terminal {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // The program's own parts name themselves by a word, the libraries by their path.
        let own = !metadata.target().contains("::");
        metadata.level()
            <= if own {
                self.0
            } else {
                self.0.min(LevelFilter::Warn)
            }
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            // A terminal that is gone is no reason to end.
            let _ = writeln!(
                io::stderr(),
                "{}:{}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }

    fn flush(&self) {}
}

/// Starts writing to the terminal.
fn start_log() {
    let asked = std::env::var("RUST_LOG").ok();
    let level = asked.and_then(|word| word.trim().parse().ok());
    let level = level.unwrap_or(LevelFilter::Warn);
    if log::set_boxed_logger(Box::new(Terminal(level))).is_ok() {
        log::set_max_level(level);
    }
}

fn main() -> ExitCode {
    start_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let action = match parse_cli(args.iter().map(String::as_str)) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    match action {
        CliAction::PrintHelp => {
            println!("{}", usage_text());
            ExitCode::SUCCESS
        }
        CliAction::PrintVersion => {
            println!("{}", version_text());
            ExitCode::SUCCESS
        }
        CliAction::RunAgent => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            match run_agent_loop(SelkiesUi::demo_desktop(), stdin.lock(), stdout.lock()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("agent loop error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliAction::RegisterHandlers {
            dry_run,
            applications_dir,
        } => {
            let opts = HandlerOptions {
                applications_dir,
                executable: None,
                dry_run,
            };
            match register_handlers(&opts) {
                Ok(report) => {
                    println!("{}", report.summary);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("handler registration failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliAction::UnregisterHandlers {
            dry_run,
            applications_dir,
        } => {
            let opts = HandlerOptions {
                applications_dir,
                executable: None,
                dry_run,
            };
            match unregister_handlers(&opts) {
                Ok(report) => {
                    println!("{}", report.summary);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("handler deregistration failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliAction::LaunchDesktop(launch) => {
            let LaunchArgs {
                data_dir,
                direct_connect,
                sealskin,
                shell,
                fullscreen,
                grab_shortcut,
            } = *launch;
            #[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
            {
                let cfg = selkies_app::desktop::DesktopLaunchConfig {
                    data_dir,
                    direct_connect,
                    sealskin,
                    shell,
                    fullscreen,
                    grab_shortcut,
                };
                match selkies_app::desktop::run_desktop_app(cfg) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("selkies-client error: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            #[cfg(any(target_os = "android", target_os = "ios", target_family = "wasm"))]
            {
                let _ = (
                    data_dir,
                    direct_connect,
                    sealskin,
                    shell,
                    fullscreen,
                    grab_shortcut,
                );
                eprintln!("desktop window runner is unavailable on mobile/wasm targets");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_help_version_agent_and_rejects_unknown_flags() {
        assert_eq!(
            parse_cli(["--help"].into_iter()).expect("help"),
            CliAction::PrintHelp
        );
        assert_eq!(
            parse_cli(["--version"].into_iter()).expect("version"),
            CliAction::PrintVersion
        );
        assert_eq!(
            parse_cli(["--agent"].into_iter()).expect("agent"),
            CliAction::RunAgent
        );
        assert!(usage_text().contains("Usage:"));
        assert!(version_text().starts_with("selkies-client "));

        let err = parse_cli(["--bogus"].into_iter()).expect_err("reject unknown");
        assert!(err.contains("unknown argument: --bogus"));
    }

    #[test]
    fn cli_no_args_launches_hub_and_parses_connect_sealskin_and_handler_flags() {
        match parse_cli(std::iter::empty()).expect("empty args launch hub") {
            CliAction::LaunchDesktop(args) => {
                assert!(args.direct_connect.is_none());
                assert!(args.sealskin.is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let direct = parse_cli(
            [
                "--connect",
                "https://10.0.0.5:3001",
                "--username",
                "abc",
                "--password",
                "pw",
                "--shell",
                "aura",
                "--fullscreen",
                "--grab-shortcut",
                "Right Ctrl",
                "--data-dir",
                "/tmp/selkies-test",
            ]
            .into_iter(),
        )
        .expect("parse --connect");
        match direct {
            CliAction::LaunchDesktop(args) => {
                let cfg = args.direct_connect.expect("direct config");
                assert_eq!(cfg.endpoint, "https://10.0.0.5:3001");
                assert_eq!(
                    cfg.auth,
                    AuthConfig::Basic {
                        username: "abc".to_owned(),
                        password: "pw".to_owned(),
                    }
                );
                assert_eq!(args.shell, Some(UiShellId::Aura));
                assert!(args.fullscreen);
                assert_eq!(args.grab_shortcut.as_deref(), Some("Right Ctrl"));
                assert_eq!(args.data_dir, Some(PathBuf::from("/tmp/selkies-test")));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let ss = parse_cli(
            [
                "--sealskin",
                "https://ss.example.com",
                "--app-key",
                "ak-test",
                "--launch",
                "firefox",
            ]
            .into_iter(),
        )
        .expect("parse --sealskin");
        match ss {
            CliAction::LaunchDesktop(args) => {
                let cfg = args.sealskin.expect("sealskin config");
                assert_eq!(cfg.server_url, "https://ss.example.com");
                assert_eq!(cfg.app_key.as_deref(), Some("ak-test"));
                assert_eq!(cfg.launch_app_id.as_deref(), Some("firefox"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        assert_eq!(
            parse_cli(["--register-handlers", "--dry-run"].into_iter()).expect("register"),
            CliAction::RegisterHandlers {
                dry_run: true,
                applications_dir: None,
            }
        );
        assert_eq!(
            parse_cli(["--unregister-handlers", "--dry-run"].into_iter()).expect("unregister"),
            CliAction::UnregisterHandlers {
                dry_run: true,
                applications_dir: None,
            }
        );
    }

    #[test]
    fn cli_parses_open_url_handoff_intent() {
        let action = parse_cli(
            [
                "--open-url",
                "selkies://connect?url=https%3A%2F%2F10.0.0.8%3A3001&token=t1&shell=pulse",
            ]
            .into_iter(),
        )
        .expect("parse --open-url");
        match action {
            CliAction::LaunchDesktop(args) => {
                let cfg = args.direct_connect.expect("direct config");
                assert_eq!(cfg.endpoint, "https://10.0.0.8:3001");
                assert_eq!(
                    cfg.auth,
                    AuthConfig::Token {
                        token: "t1".to_owned()
                    }
                );
                assert_eq!(args.shell, Some(UiShellId::Pulse));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
