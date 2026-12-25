/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display agent binary: `status`, `use-virtual`, `restore`, `serve`, and
//! `send` for talking to a serving agent.
//!
//! `use-virtual` snapshots the current layout once and promotes the Virtual
//! Display Driver output to primary; `restore` puts the snapshot back. `serve`
//! holds the same operations on the agent pipe for one account, `--user`'s, and
//! SYSTEM. All of it needs Windows; elsewhere every command says so.

#![warn(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;

const USAGE: &str = "usage: selkies-display-agent [--state <path>] [--user <account>] <command>
commands:
  status       list outputs and the saved snapshot state
  use-virtual  snapshot the layout, then make the Virtual Display Driver output primary
  restore      put the saved layout back and clear the snapshot
  serve        serve status/use-virtual/restore/quit on \\\\.\\pipe\\selkies-display-agent
  send <cmd>   send one command to a serving agent and print its reply
--state <path>    snapshot file (default: %LOCALAPPDATA%\\Selkies\\display-layout.txt)
--user <account>  who may send commands beside SYSTEM, by name or SID (default: this user)";

/// Run `command`, one of [`USAGE`]'s, with the options and the text that came with it.
#[cfg(target_os = "windows")]
fn run_command(
    command: &str,
    text: Option<&str>,
    state: Option<PathBuf>,
    user: Option<&str>,
) -> Result<String, String> {
    use selkies_display_agent::win;
    if let ("send", Some(text)) = (command, text) {
        return win::send_command(text);
    }
    let state = match state {
        Some(state) => state,
        None => win::default_state_path()?,
    };
    match command {
        "use-virtual" => win::use_virtual(&state),
        "restore" => win::restore(&state),
        "serve" => win::serve(&state, user).map(|()| "serving stopped".to_string()),
        _ => Ok(win::status(&state)),
    }
}

/// The displays are Windows'.
#[cfg(not(target_os = "windows"))]
fn run_command(
    _command: &str,
    _text: Option<&str>,
    _state: Option<PathBuf>,
    _user: Option<&str>,
) -> Result<String, String> {
    Err("display operations require Windows".to_string())
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut state_path: Option<PathBuf> = None;
    let mut user: Option<&str> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--state" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("selkies-display-agent: --state needs a path\n{USAGE}");
                    return 2;
                };
                state_path = Some(PathBuf::from(value));
                index += 2;
            }
            "--user" => {
                let Some(value) = args.get(index + 1) else {
                    eprintln!("selkies-display-agent: --user needs an account\n{USAGE}");
                    return 2;
                };
                user = Some(value);
                index += 2;
            }
            "--help" | "-h" | "help" => {
                println!("{USAGE}");
                return 0;
            }
            other => {
                positional.push(other.to_string());
                index += 1;
            }
        }
    }
    let command = positional.first().map_or("status", String::as_str);
    let text = positional.get(1).map(String::as_str);
    if !matches!(
        command,
        "status" | "use-virtual" | "restore" | "serve" | "send"
    ) {
        eprintln!("selkies-display-agent: unknown command '{command}'\n{USAGE}");
        return 2;
    }
    if command == "send" && text.is_none() {
        eprintln!("selkies-display-agent: send needs a command\n{USAGE}");
        return 2;
    }
    match run_command(command, text, state_path, user) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            eprintln!("selkies-display-agent: {err}");
            1
        }
    }
}

fn main() {
    std::process::exit(run());
}
