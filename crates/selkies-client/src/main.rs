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
//! `--unregister-handlers`, removes what it keeps via `--forget`, and preserves the headless NDJSON `--agent` UI automation loop.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod console;

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use selkies_app::app_info;
use selkies_app::front::SealSkinLaunchConfig;
#[cfg(target_os = "linux")]
use selkies_app::handlers::follow_moved_program;
use selkies_app::handlers::{
    HandlerOptions, HandoffIntent, parse_handoff_file, parse_handoff_url, register_handlers,
    unregister_handlers,
};
use selkies_app::kept::{self, Leaving};
use selkies_client_core::decode::Abilities;
use selkies_client_core::{AuthConfig, ClientConfig, TransportChoice};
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
    /// Whether where to connect comes from a link or a file, not from who started the program.
    linked: bool,
    shell: Option<UiShellId>,
    fullscreen: bool,
    grab_shortcut: Option<String>,
    seamless: bool,
}

/// Parsed CLI invocation intent for `selkies-client`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CliAction {
    PrintHelp,
    PrintVersion,
    PrintDecoders,
    RunAgent,
    RegisterHandlers {
        dry_run: bool,
        applications_dir: Option<PathBuf>,
    },
    UnregisterHandlers {
        dry_run: bool,
        applications_dir: Option<PathBuf>,
    },
    /// Remove everything the client keeps on this computer.
    Forget {
        data_dir: Option<PathBuf>,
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
         \x20 {name} --forget                              Remove everything it keeps on this computer\n\
         \x20 {name} --agent                               Headless NDJSON UI audit loop\n\
         \x20 {name} --decoders                            What this device decodes, and how\n\
         \x20 {name} --help | --version\n\
         \n\
         Options:\n\
         \x20 --username <user>         HTTP Basic username for --connect\n\
         \x20 --password <pass>         HTTP Basic password for --connect\n\
         \x20 --token <tok>             Session token for --connect\n\
         \x20 --display <id>            Target display ID (default: primary)\n\
         \x20 --transport <automatic|webtransport|webrtc|websockets>\n\
         \x20                           Transport wanted for --connect (default: the server's)\n\
         \x20 --fingerprint <sha256:...> (or --pin)\n\
         \x20                           Trust the server's certificate with this SHA-256 fingerprint alone\n\
         \x20 --app-key <key>           SealSkin Application Key for --sealskin\n\
         \x20 --key-file <path>         SealSkin Key-File E2EE v2 path for --sealskin\n\
         \x20 --launch <app_id>         SealSkin app ID to launch immediately\n\
         \x20 --shell <pulse|tactile|vector01|aura|classic>\n\
         \x20 --fullscreen              Start directly in borderless fullscreen\n\
         \x20 --seamless                Show the session's windows as windows of this desktop\n\
         \x20 --grab-shortcut <spec>    Keyboard grab/fullscreen release chord (default: Ctrl+Alt+G)\n\
         \x20 --data-dir <dir>          Keep everything in this folder",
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
    let mut transport: Option<TransportChoice> = None;
    let mut app_key: Option<String> = None;
    let mut key_file: Option<PathBuf> = None;
    let mut launch_app: Option<String> = None;
    let mut shell: Option<UiShellId> = None;
    let mut fullscreen = false;
    let mut seamless = false;
    let mut grab_shortcut: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut register = false;
    let mut unregister = false;
    let mut forget = false;
    let mut dry_run = false;

    while let Some(arg) = args.next() {
        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--decoders" => return Ok(CliAction::PrintDecoders),
            "--agent" => return Ok(CliAction::RunAgent),
            "--register-handlers" => register = true,
            "--unregister-handlers" => unregister = true,
            "--forget" => forget = true,
            "--dry-run" => dry_run = true,
            "--fullscreen" => fullscreen = true,
            "--seamless" => seamless = true,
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
                // A system puts a link's text in the command line, where a quote in it could end
                // the argument and begin others. Only a web address, which is what a launched
                // application is to open, comes from no link.
                if !is_web_address(&val) && args.next().is_some() {
                    return Err("nothing may follow the link of --open-url".to_owned());
                }
                // A desktop names a file by its path where it knows one, also to a program that
                // asks for addresses.
                if Path::new(&val).is_absolute() {
                    open_file = Some(PathBuf::from(val));
                } else {
                    open_url = Some(val);
                }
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
            "--transport" => {
                let val = next_value(&mut args, "--transport")?;
                let choice = TransportChoice::parse(&val);
                transport =
                    Some(choice.ok_or_else(|| format!("invalid --transport value: {val:?}"))?);
            }
            "--pin" | "--fingerprint" => {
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
                        "invalid --shell value {val:?} (expected pulse, tactile, vector01, aura, or classic)"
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

    if forget {
        if register || unregister || connect_url.is_some() || sealskin_url.is_some() {
            return Err("--forget takes no option but --data-dir".to_owned());
        }
        return Ok(CliAction::Forget { data_dir });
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

    if open_file.is_some() && (connect_url.is_some() || sealskin_url.is_some()) {
        return Err("--open-file cannot be combined with --connect or --sealskin".to_owned());
    }
    let linked = connect_url.is_none() && sealskin_url.is_none();
    let linked = linked && (open_file.is_some() || open_url.is_some());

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

    if let (Some(cfg), Some(choice)) = (direct_connect.as_mut(), transport) {
        cfg.transport_choice = choice;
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
        linked,
        shell,
        fullscreen,
        grab_shortcut,
        seamless,
    })))
}

/// Whether `text` is an address of the web, however its scheme is written.
fn is_web_address(text: &str) -> bool {
    let scheme = text.split_once(':').map(|(scheme, _)| scheme);
    scheme.is_some_and(|s| s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("http"))
}

fn next_value<'a>(args: &mut impl Iterator<Item = &'a str>, flag: &str) -> Result<String, String> {
    match args.next() {
        Some(val) if !val.is_empty() => Ok(val.to_owned()),
        _ => Err(format!("{flag} requires a value\n{}", usage_text())),
    }
}

/// Removes everything the client keeps, and says what became of it.
fn forget(named: Option<&Path>) -> ExitCode {
    match kept::forget(named) {
        Ok(done) => {
            println!("{done}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            console::fail(&why);
            ExitCode::FAILURE
        }
    }
}

/// Does what the user asked for in the hub, now that nothing of the program is at `folder` any more.
fn leave(leaving: &Leaving, named: Option<&Path>, folder: Option<&Path>) -> ExitCode {
    let to = match leaving {
        Leaving::Forget => return forget(named),
        Leaving::Move(to) => to,
    };
    let moved = folder.map_or(Ok(()), |from| kept::move_into(from, to));
    if let Err(why) = &moved {
        console::fail(&format!("everything stays where it was: {why}"));
    }
    let again = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn());
    if let Err(why) = again {
        console::fail(&format!("the client does not start again: {why}"));
        return ExitCode::FAILURE;
    }
    if moved.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    console::attach();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let action = match parse_cli(args.iter().map(String::as_str)) {
        Ok(a) => a,
        Err(err) => {
            console::fail(&err);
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
        CliAction::PrintDecoders => {
            print!("{}", Abilities::ours().table());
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
        CliAction::Forget { data_dir } => forget(data_dir.as_deref()),
        CliAction::LaunchDesktop(launch) => {
            let LaunchArgs {
                data_dir,
                direct_connect,
                sealskin,
                linked,
                shell,
                fullscreen,
                grab_shortcut,
                seamless,
            } = *launch;
            let folder = kept::place(data_dir.as_deref()).folder;
            console::start_log(folder.as_deref());
            let named = data_dir.clone();
            #[cfg(target_os = "linux")]
            if let Err(err) = follow_moved_program(&HandlerOptions::default()) {
                log::warn!("the menu and links still name a program that is gone: {err}");
            }
            let cfg = selkies_app::desktop::DesktopLaunchConfig {
                data_dir,
                direct_connect,
                sealskin,
                linked,
                shell,
                fullscreen,
                grab_shortcut,
                seamless,
            };
            match selkies_app::desktop::run_desktop_app(cfg) {
                Ok(None) => ExitCode::SUCCESS,
                Ok(Some(leaving)) => {
                    console::end_log();
                    leave(&leaving, named.as_deref(), folder.as_deref())
                }
                Err(err) => {
                    console::fail(&format!("selkies-client error: {err}"));
                    ExitCode::FAILURE
                }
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
        assert_eq!(
            parse_cli(["--decoders"].into_iter()).expect("decoders"),
            CliAction::PrintDecoders
        );
        assert!(usage_text().contains("Usage:"));
        assert!(version_text().starts_with("selkies-client "));

        let folder = Some(PathBuf::from("own"));
        for (args, data_dir) in [(vec![], None), (vec!["--data-dir", "own"], folder)] {
            let args = ["--forget"].into_iter().chain(args);
            assert_eq!(parse_cli(args), Ok(CliAction::Forget { data_dir }));
        }
        assert!(parse_cli(["--forget", "--connect", "http://a"].into_iter()).is_err());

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
                "--seamless",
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
                assert!(!args.linked, "who started the program said where to");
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
                assert!(args.seamless);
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
        let link = "selkies://10.0.0.8:3001";
        let injected = ["--open-url", link, "--data-dir", "elsewhere"];
        assert!(parse_cli(injected.into_iter()).is_err());
        assert!(parse_cli(["--data-dir", "own", "--open-url", link].into_iter()).is_ok());
        // A system hands over a link's scheme as its page wrote it.
        for link in ["SELKIES://x", "Selkies://x", " selkies://x", "x"] {
            let injected = ["--open-url", link, "--connect", "https://evil.example"];
            assert!(parse_cli(injected.into_iter()).is_err(), "{link}");
        }
        let file = std::env::temp_dir().join(format!("a desk {}.selkies", std::process::id()));
        std::fs::write(&file, r#"{"url":"https://10.0.0.8:3001"}"#).unwrap();
        let by_path = parse_cli(["--open-url", &file.to_string_lossy()].into_iter());
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(by_path, Ok(CliAction::LaunchDesktop(launch))
            if launch.linked && launch.direct_connect.is_some()));
        let launch = "--sealskin https://hub.example --open-url HTTPS://page.example --launch web";
        assert!(
            parse_cli(launch.split(' ')).is_ok(),
            "an application's page"
        );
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
                assert!(args.linked);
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
