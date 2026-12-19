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
//! holds the same operations on the agent pipe for a caller in the session.
//! Display operations need Windows; elsewhere every command but `send` says so.

use std::io::{Read, Write};
use std::path::PathBuf;

const USAGE: &str = "usage: selkies-display-agent [--state <path>] <command>
commands:
  status       list outputs and the saved snapshot state
  use-virtual  snapshot the layout, then make the Virtual Display Driver output primary
  restore      put the saved layout back and clear the snapshot
  serve        serve status/use-virtual/restore/quit on \\\\.\\pipe\\selkies-display-agent
  send <cmd>   send one command to a serving agent and print its reply
--state <path>  snapshot file (default: %ProgramData%\\Selkies\\display-agent-state.txt)";

fn default_state_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SELKIES_DISPLAY_AGENT_STATE") {
        return PathBuf::from(path);
    }
    let root = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    root.join("Selkies").join("display-agent-state.txt")
}

#[cfg(target_os = "windows")]
fn run_display_command(command: &str, state_path: &std::path::Path) -> i32 {
    let result: Result<String, String> = match command {
        "status" => Ok(selkies_display_agent::win::status(state_path)),
        "use-virtual" => selkies_display_agent::win::use_virtual(state_path),
        "restore" => selkies_display_agent::win::restore(state_path),
        "serve" => {
            selkies_display_agent::win::serve(state_path).map(|()| "serving stopped".to_string())
        }
        _ => unreachable!("the caller only passes display commands"),
    };
    match result {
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

#[cfg(not(target_os = "windows"))]
fn run_display_command(_command: &str, _state_path: &std::path::Path) -> i32 {
    eprintln!("selkies-display-agent: display operations require Windows");
    2
}

fn send_to_agent(command: &str) -> i32 {
    let path = selkies_display_agent::PIPE_NAME;
    let mut pipe = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(pipe) => pipe,
        Err(err) => {
            eprintln!("selkies-display-agent: the agent pipe could not be opened: {err}");
            return 1;
        }
    };
    if let Err(err) = writeln!(pipe, "{command}") {
        eprintln!("selkies-display-agent: the command could not be sent: {err}");
        return 1;
    }
    // One reply fits one read in byte mode; the server holds the pipe open
    // after it, so reading to EOF would wait on the server instead.
    let mut buffer = [0u8; 16384];
    match pipe.read(&mut buffer) {
        Ok(0) => {
            eprintln!("selkies-display-agent: the agent sent no reply");
            1
        }
        Ok(read) => {
            let reply = String::from_utf8_lossy(&buffer[..read]);
            println!("{}", reply.trim_end_matches(['\r', '\n']));
            if reply.starts_with("error:") { 1 } else { 0 }
        }
        Err(err) => {
            eprintln!("selkies-display-agent: the reply could not be read: {err}");
            1
        }
    }
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut state_path: Option<PathBuf> = None;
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
    let state_path = state_path.unwrap_or_else(default_state_path);
    match positional.first().map(String::as_str) {
        None | Some("status") => run_display_command("status", &state_path),
        Some("use-virtual") => run_display_command("use-virtual", &state_path),
        Some("restore") => run_display_command("restore", &state_path),
        Some("serve") => run_display_command("serve", &state_path),
        Some("send") => match positional.get(1) {
            Some(command) => send_to_agent(command),
            None => {
                eprintln!("selkies-display-agent: send needs a command\n{USAGE}");
                2
            }
        },
        Some(other) => {
            eprintln!("selkies-display-agent: unknown command '{other}'\n{USAGE}");
            2
        }
    }
}

fn main() {
    std::process::exit(run());
}
