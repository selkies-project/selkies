/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The start of a program in the session, on Windows.
//!
//! The server runs as the user whose desktop it streams, in that user's session, also where the
//! service started it, so a program it starts is that user's on that desktop, and there is no
//! environment to look for: the server has the user's own. The program is in the job the server
//! is in (`server::platform`), so it ends with the server, however that ends, as a program of a
//! Linux session ends with its container or its unit.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Stdio;

use futures::FutureExt;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Globalization::{CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

/// What `cmd` exits with where a batch file names a program that is not there, and what a Unix
/// shell does.
const CMD_NOT_FOUND: i32 = 9009;
const NOT_FOUND: i32 = 127;

/// No D-Bus session to ask.
pub fn dbus_address_live(_address: &str) -> bool {
    false
}

/// No desktop's environment to adopt.
pub fn session_environment(
    _x11_display: Option<&str>,
    _wayland_display: Option<&str>,
) -> HashMap<String, String> {
    HashMap::new()
}

/// How a program ended.
pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    match status.code() {
        Some(CMD_NOT_FOUND) => NOT_FOUND,
        code => code.unwrap_or(1),
    }
}

/// `cmd` where Windows has it. By its bare name a file beside the server, or on the path, would be
/// run in its place.
fn cmd() -> PathBuf {
    let mut dir = [0; 260];
    // SAFETY: the buffer is a slice, and its length goes with it.
    let length = unsafe { GetSystemDirectoryW(Some(&mut dir)) };
    let dir = dir.get(..length as usize).unwrap_or_default();
    PathBuf::from(OsString::from_wide(dir)).join("cmd.exe")
}

/// `command` in the shell a client's command line is written for, its quoting left to `cmd`.
#[expect(
    clippy::disallowed_methods,
    reason = "the controller's command line, run where command_enabled allows it"
)]
pub fn shell(command: &str) -> tokio::process::Command {
    let mut shell = tokio::process::Command::new(cmd());
    shell
        .args(["/D", "/S", "/C"])
        .raw_arg(format!("\"{command}\""));
    shell
}

/// What a program printed, as text: UTF-8, or the encoding of this system's consoles, which its
/// own programs write to a pipe too.
pub fn printed(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    // No encoding has more UTF-16 units than bytes.
    let mut units = vec![0; bytes.len()];
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    // SAFETY: both buffers are slices, and their lengths go with them.
    let count = unsafe { MultiByteToWideChar(CP_OEMCP, flags, bytes, Some(&mut units)) };
    match usize::try_from(count) {
        Ok(count @ 1..) => Cow::Owned(String::from_utf16_lossy(&units[..count])),
        _ => String::from_utf8_lossy(bytes),
    }
}

/// Spawn `command` in `env` alone, from the user's folder, with no input, no console window, and
/// its stdout and stderr on one pipe, whose read end comes back: one stream keeps what a program
/// printed in the order it printed it. The pipe has a name because only one that has can be read
/// without a thread waiting on it; the name cannot be foreseen, it takes one writer, and that is
/// this process or the start fails.
pub fn spawn_merged(
    mut command: tokio::process::Command,
    env: &HashMap<String, String>,
) -> io::Result<(tokio::process::Child, NamedPipeServer)> {
    let name = format!(
        r"\\.\pipe\selkies-output-{}-{:016x}",
        std::process::id(),
        RandomState::new().hash_one(0)
    );
    let read = ServerOptions::new()
        .access_outbound(false)
        .first_pipe_instance(true)
        .max_instances(1)
        .create(&name)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "the other end of the pipe made above, not a file a request names"
    )]
    let write = std::fs::OpenOptions::new().write(true).open(&name)?;
    // Nothing is read before the pipe is told of the writer it has by now.
    read.connect()
        .now_or_never()
        .unwrap_or_else(|| Err(io::ErrorKind::NotConnected.into()))?;
    if let Some(home) = env.get("USERPROFILE").filter(|home| !home.is_empty()) {
        command.current_dir(home);
    }
    let child = command
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(write.try_clone()?)
        .stderr(write)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    Ok((child, read))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::command::{CommandOutcome, run_client_command};

    async fn outcome(command: &str) -> CommandOutcome {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let env = std::env::vars().collect();
        run_client_command(command.to_string(), env, move |outcome| {
            let _ = tx.send(outcome);
        })
        .await;
        rx.await.expect("the watch reports")
    }

    #[test]
    fn the_shell_is_the_one_of_windows() {
        let shell = shell("exit 0");
        let program = std::path::Path::new(shell.as_std().get_program());
        assert!(program.is_absolute() && program.is_file(), "{program:?}");
    }

    #[tokio::test]
    async fn a_clean_exit_is_done_and_a_failure_says_why() {
        assert_eq!(outcome("exit 0").await, CommandOutcome::Done);
        let failing = "echo hello& echo error: nope 1>&2& exit 3";
        let CommandOutcome::Error(text) = outcome(failing).await else {
            panic!("a nonzero exit is an error")
        };
        assert!(text.starts_with("exited with status 3 after "), "{text}");
        assert!(text.contains(" -- error: nope"), "{text}");
        assert!(text.ends_with("exit 3"), "the command is echoed: {text}");
        let CommandOutcome::Error(text) = outcome("exit 9009").await else {
            panic!("a missing program is an error")
        };
        assert!(text.contains("status 127 (command not found)"), "{text}");
    }

    #[tokio::test]
    async fn a_command_runs_in_its_environment_from_the_users_folder() {
        use tokio::io::AsyncReadExt;
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("a user");
        std::fs::create_dir(&folder).unwrap();
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("USERPROFILE".into(), folder.to_string_lossy().into_owned());
        env.insert("SELKIES_TEST_WORD".into(), "\u{d55c}".into());
        let command = shell(r#"cd > "it is here.txt"& if defined SELKIES_TEST_WORD echo ok"#);
        let (mut child, mut output) = spawn_merged(command, &env).unwrap();
        let mut said = Vec::new();
        // The pipe ends with the program that wrote to it.
        let _ = output.read_to_end(&mut said).await;
        assert!(child.wait().await.unwrap().success());
        assert_eq!(printed(&said).trim(), "ok");
        assert!(folder.join("it is here.txt").exists());
    }

    #[test]
    fn output_that_is_no_utf_8_is_the_consoles() {
        assert_eq!(printed("\u{d55c}".as_bytes()), "\u{d55c}");
        assert!(!printed(b"\x82t\x82").contains('\u{fffd}'));
    }
}
