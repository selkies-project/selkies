/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Programs without a window, and where they are.

use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use windows::Win32::Foundation::{ERROR_NO_TOKEN, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Security::{
    DuplicateTokenEx, RevertToSelf, SecurityImpersonation, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE,
    TOKEN_IMPERSONATE, TOKEN_QUERY, TokenPrimary,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentThread,
    GetExitCodeProcess, INFINITE, OpenThreadToken, PROCESS_INFORMATION, STARTUPINFOW,
    SetThreadToken, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR};

/// What went wrong, for the installer's log.
pub type Done = Result<(), String>;

/// How long a program of the user's may take, in milliseconds. Its user can halt it, and Windows
/// carries out no other installation until this one ends.
const PATIENCE: u32 = 120_000;

/// The folder of the machine's programs.
pub fn programs() -> Result<PathBuf, String> {
    known(&FOLDERID_ProgramFiles)
}

/// The programs in the Start menu of all users.
pub fn menu() -> Result<PathBuf, String> {
    known(&FOLDERID_CommonPrograms)
}

fn known(folder: &GUID) -> Result<PathBuf, String> {
    // SAFETY: the name is the callee's allocation, read and freed here.
    unsafe {
        let name = SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None)
            .map_err(|error| format!("no folder of the programs: {error}"))?;
        let folder = PathBuf::from(std::ffi::OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(folder)
    }
}

/// Windows' own folder of programs.
pub fn system() -> Result<PathBuf, String> {
    // SAFETY: the buffer is as long as the call is told.
    named(|name| unsafe { GetSystemDirectoryW(Some(name)) })
}

/// The folder of Windows.
pub fn windows() -> Result<PathBuf, String> {
    // SAFETY: as above.
    named(|name| unsafe { GetSystemWindowsDirectoryW(Some(name)) })
}

fn named(ask: impl Fn(&mut [u16]) -> u32) -> Result<PathBuf, String> {
    let mut name = [0; 260];
    let length = ask(&mut name) as usize;
    match name.get(..length) {
        Some(name) if length > 0 => Ok(PathBuf::from(std::ffi::OsString::from_wide(name))),
        _ => Err("no folder of the system".to_owned()),
    }
}

/// How a program ended, as a step has it.
fn ended(program: &Path, code: Option<u32>) -> Done {
    match code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("{} ended with {code}", program.display())),
        None => Err(format!("{} did not end in time", program.display())),
    }
}

/// The exit code of `process`, or `None` where it runs on after `limit` milliseconds, which ends it.
fn wait(process: HANDLE, limit: u32) -> windows::core::Result<Option<u32>> {
    let mut code = 0;
    // SAFETY: the caller has the handle open, and the number is this function's.
    unsafe {
        match WaitForSingleObject(process, limit) {
            WAIT_OBJECT_0 => {
                GetExitCodeProcess(process, &mut code)?;
                Ok(Some(code))
            }
            WAIT_TIMEOUT => {
                TerminateProcess(process, 1)?;
                Ok(None)
            }
            _ => Err(windows::core::Error::from_thread()),
        }
    }
}

/// Run `program` as the installer itself, and wait for it to end well.
pub fn run(program: &Path, arguments: &[&str]) -> Done {
    run_within(program, arguments, INFINITE)
}

/// Start `program`, which has windows of its own, and do not wait for it.
pub fn open(program: &Path, arguments: &[&str]) -> Done {
    Command::new(program)
        .args(arguments)
        .current_dir(system()?)
        .spawn()
        .map(drop)
        .map_err(|error| format!("{} did not start: {error}", program.display()))
}

fn run_within(program: &Path, arguments: &[&str], limit: u32) -> Done {
    let started = Command::new(program)
        .args(arguments)
        .current_dir(system()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .map_err(|error| format!("{} did not start: {error}", program.display()))?;
    let code = wait(HANDLE(started.as_raw_handle()), limit)
        .map_err(|error| format!("{}: {error}", program.display()))?;
    ended(program, code)
}

/// Run `program`, whose arguments are single words, as the user this thread speaks for, and wait for
/// it to end well, two minutes at most. Without one the process is the user's already.
pub fn run_as_user(program: &Path, arguments: &[&str]) -> Done {
    let mut spoken = HANDLE::default();
    // SAFETY: the token is this function's.
    let found = unsafe {
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_DUPLICATE | TOKEN_IMPERSONATE | TOKEN_QUERY,
            true,
            &mut spoken,
        )
    };
    match found {
        Ok(()) => {
            // SAFETY: the call gave this handle, which nothing else has.
            let spoken = unsafe { OwnedHandle::from_raw_handle(spoken.0) };
            let code = start_as(&spoken, program, arguments)
                .map_err(|error| format!("{} as the user: {error}", program.display()))?;
            ended(program, code)
        }
        Err(error) if error.code() == ERROR_NO_TOKEN.to_hresult() => {
            run_within(program, arguments, PATIENCE)
        }
        Err(error) => Err(format!("no token of the user: {error}")),
    }
}

/// Start `program` with the token and the environment of `user`, and give back its exit code.
fn start_as(
    user: &OwnedHandle,
    program: &Path,
    arguments: &[&str],
) -> windows::core::Result<Option<u32>> {
    let name = HSTRING::from(program);
    let folder = HSTRING::from(program.parent().unwrap_or(program));
    let mut line: Vec<u16> = [u16::from(b'"')]
        .into_iter()
        .chain(program.as_os_str().encode_wide())
        .chain(format!("\" {}\0", arguments.join(" ")).encode_utf16())
        .collect();
    // Empty and not absent: the user's own desktop, and not the one of the installer's service
    let mut desktop = [0];
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let user = HANDLE(user.as_raw_handle());
    let mut token = HANDLE::default();
    let mut block = std::ptr::null_mut();
    let mut started = PROCESS_INFORMATION::default();
    // SAFETY: every string, structure, and handle outlives the calls it is given to, the command line
    // ends with its NUL, and the block is freed once. The thread speaks for the user again before
    // anything else runs on it.
    unsafe {
        DuplicateTokenEx(
            user,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let token = HANDLE(token.as_raw_handle());
        CreateEnvironmentBlock(&mut block, Some(token), false)?;
        // The right to start a process for somebody is the installer's and not the user's
        let made = RevertToSelf().and_then(|()| {
            CreateProcessAsUserW(
                Some(token),
                &name,
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                Some(block),
                PCWSTR(folder.as_ptr()),
                &raw const startup,
                &raw mut started,
            )
        });
        let again = SetThreadToken(None, Some(user));
        let _ = DestroyEnvironmentBlock(block);
        let process = made.map(|()| {
            drop(OwnedHandle::from_raw_handle(started.hThread.0));
            OwnedHandle::from_raw_handle(started.hProcess.0)
        });
        // First: a thread that is still the installer's is worse than a program that did not start
        again?;
        wait(HANDLE(process?.as_raw_handle()), PATIENCE)
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Security::ImpersonateSelf;

    use super::*;

    #[test]
    fn a_program_hands_back_how_it_ended() {
        let cmd = system().expect("a system folder").join("cmd.exe");
        assert_eq!(run(&cmd, &["/d", "/c", "exit 0"]), Ok(()));
        let failed = run(&cmd, &["/d", "/c", "exit 3"]).expect_err("it ended with 3");
        assert!(failed.ends_with("cmd.exe ended with 3"), "{failed}");
        let missing = run(Path::new(r"C:\no such folder\none.exe"), &[]).expect_err("none");
        assert!(missing.contains("did not start"), "{missing}");
    }

    #[test]
    fn a_program_that_does_not_end_is_ended() {
        let ping = system().expect("a system folder").join("ping.exe");
        let begun = std::time::Instant::now();
        let failed = run_within(&ping, &["-n", "30", "127.0.0.1"], 500).expect_err("it runs on");
        assert!(failed.ends_with("ping.exe did not end in time"), "{failed}");
        assert!(begun.elapsed().as_secs() < 15);
    }

    #[test]
    fn a_program_of_the_user_has_their_environment() {
        let cmd = system().expect("a system folder").join("cmd.exe");
        let has = ["/d", "/c", "if", "defined", "LOCALAPPDATA", "exit", "4"];
        // SAFETY: the token is a copy of this process's own, and goes again below.
        unsafe { ImpersonateSelf(SecurityImpersonation) }.expect("a token of our own");
        let failed = run_as_user(&cmd, &has).expect_err("it ended with 4");
        let mut token = HANDLE::default();
        // SAFETY: the handle is this test's, and the thread is itself again at the end.
        unsafe {
            OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token)
                .expect("the thread speaks for the user still");
            drop(OwnedHandle::from_raw_handle(token.0));
            RevertToSelf().expect("the thread is itself again");
        }
        assert!(failed.ends_with("cmd.exe ended with 4"), "{failed}");
    }
}
