/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Standalone native Selkies client executable.
//!
//! Phase 0 skeleton: parses basic `--help` and `--version` flags and exits cleanly until the
//! native application shell, streaming core, and Sealskin launcher are wired together.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use selkies_app::app_info;
use selkies_client_core::ClientConfig;
use selkies_sealskin::ServerProfile;
use selkies_ui::agent::{dispatch_line, format_reply_line};
use selkies_ui::contract::UI_ABI_VERSION;
use selkies_ui::runtime::SelkiesUi;

/// Formats the CLI usage banner for the native client executable.
fn usage_text() -> String {
    let info = app_info();
    format!(
        "{name} {version} (ui abi v{UI_ABI_VERSION})\n\
         Usage: {name} [--help | --version | --agent | --connect <url> | --sealskin <url>]",
        name = info.name,
        version = info.version,
    )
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

/// Formats the `--version` line for the native client executable.
fn version_text() -> String {
    let info = app_info();
    format!("{} {} (ui abi v{UI_ABI_VERSION})", info.name, info.version)
}

/// Dispatches non-interactive CLI arguments and returns the text to print alongside the exit code.
fn run_cli<'a>(mut args: impl Iterator<Item = &'a str>) -> (String, ExitCode) {
    match args.next() {
        None | Some("-h" | "--help") => (usage_text(), ExitCode::SUCCESS),
        Some("-V" | "--version") => (version_text(), ExitCode::SUCCESS),
        Some("--connect") => match args.next() {
            Some(url) if !url.is_empty() => {
                let cfg = ClientConfig::new(url);
                (
                    format!(
                        "configured direct target {} ({:?}); native session loop lands in Phase 4",
                        cfg.endpoint, cfg.transport
                    ),
                    ExitCode::SUCCESS,
                )
            }
            _ => (
                format!("--connect requires a server URL\n{}", usage_text()),
                ExitCode::FAILURE,
            ),
        },
        Some("--sealskin") => match args.next() {
            Some(url) if !url.is_empty() => {
                let profile = ServerProfile::new("CLI", url);
                (
                    format!(
                        "configured SealSkin profile {} ({}); launcher lands in Phase 4",
                        profile.name, profile.url
                    ),
                    ExitCode::SUCCESS,
                )
            }
            _ => (
                format!("--sealskin requires a server URL\n{}", usage_text()),
                ExitCode::FAILURE,
            ),
        },
        Some(other) => (
            format!("unknown argument: {other}\n{}", usage_text()),
            ExitCode::FAILURE,
        ),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--agent")) {
        let stdin = io::stdin();
        let stdout = io::stdout();
        return match run_agent_loop(SelkiesUi::demo_desktop(), stdin.lock(), stdout.lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("agent loop error: {err}");
                ExitCode::FAILURE
            }
        };
    }
    let (message, code) = run_cli(args.iter().map(String::as_str));
    if code == ExitCode::SUCCESS {
        println!("{message}");
    } else {
        eprintln!("{message}");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_prints_help_and_version_and_rejects_unknown_flags() {
        let (help, code) = run_cli(["--help"].into_iter());
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(help.contains("Usage: selkies-client"));

        let (version, code) = run_cli(["--version"].into_iter());
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(version.starts_with("selkies-client "));

        let (err, code) = run_cli(["--bogus"].into_iter());
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("unknown argument: --bogus"));
    }
}
