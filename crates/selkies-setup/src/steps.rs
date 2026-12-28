/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What Windows Installer calls, each by its name in `infra/windows/selkies.wxs`, which says when and
//! what follows from a step that fails.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_INSTALL_FAILURE, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE, INSTALLMESSAGE_ERROR, INSTALLMESSAGE_INFO, INSTALLMESSAGE_WARNING, MSIHANDLE,
    MsiCloseHandle, MsiCreateRecord, MsiGetPropertyW, MsiProcessMessage, MsiRecordSetInteger,
    MsiRecordSetStringW, MsiSetPropertyW,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, DeleteService, OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_CONNECT,
    StartServiceW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::keep::{folder, keep, wanted};
use crate::links::drop_links;
use crate::run::{Done, menu, open, programs, run, run_as_user, system};

/// The errors of the installer's own that `infra/windows/msi.sh` gives their texts.
const UNFINISHED: i32 = 25001;
const NOT_KEPT: i32 = 25002;
const OTHER_NAME: i32 = 25003;
/// `SERVICE_START` and `DELETE`, the one right each step asks for.
const START: u32 = 0x10;
const DELETE: u32 = 0x1_0000;

const SERVED: &str = "Selkies";
const PUBLIC: &str = "Selkies in public networks";
const REFUSED: &str = "Selkies from other computers";

/// Write to the installer's log, and with [`INSTALLMESSAGE_ERROR`] or [`INSTALLMESSAGE_WARNING`] tell
/// the user, whose text is the one of the error `number`.
fn say(install: MSIHANDLE, kind: INSTALLMESSAGE, number: Option<i32>, words: [&str; 2]) {
    // SAFETY: the record is this function's, and the strings outlive the calls.
    unsafe {
        let record = MsiCreateRecord(3);
        match number {
            Some(number) => MsiRecordSetInteger(record, 1, number),
            None => MsiRecordSetStringW(record, 0, w!("Step [2]: [3]")),
        };
        for (field, text) in (2..).zip(words) {
            MsiRecordSetStringW(record, field, &HSTRING::from(text));
        }
        MsiProcessMessage(install, kind, record);
        MsiCloseHandle(record);
    }
}

/// End the step `name`. One that failed is in the log with its reason, and as `told` also before the
/// user, which one that the installer passes over is not.
fn end(install: MSIHANDLE, name: &str, told: bool, done: Done) -> u32 {
    let Err(error) = done else {
        return ERROR_SUCCESS.0;
    };
    say(install, INSTALLMESSAGE_INFO, None, [name, &error]);
    if told {
        say(
            install,
            INSTALLMESSAGE_ERROR,
            Some(UNFINISHED),
            [name, &error],
        );
    }
    ERROR_INSTALL_FAILURE.0
}

/// What `infra/windows/selkies.wxs` hands the step that is running.
fn handed(install: MSIHANDLE) -> Result<String, String> {
    property(install, w!("CustomActionData"))
}

fn property(install: MSIHANDLE, name: PCWSTR) -> Result<String, String> {
    let mut length = 0;
    let mut data = [0; 1];
    // SAFETY: the buffer is as long as the call is told, here and below.
    let known = unsafe {
        MsiGetPropertyW(
            install,
            name,
            Some(PWSTR(data.as_mut_ptr())),
            Some(&mut length),
        )
    };
    if known != ERROR_MORE_DATA.0 && known != ERROR_SUCCESS.0 {
        return Err(format!("no property: error {known}"));
    }
    length += 1;
    let mut data = vec![0; length as usize];
    // SAFETY: as above.
    let read = unsafe {
        MsiGetPropertyW(
            install,
            name,
            Some(PWSTR(data.as_mut_ptr())),
            Some(&mut length),
        )
    };
    if read != ERROR_SUCCESS.0 {
        return Err(format!("no property: error {read}"));
    }
    Ok(String::from_utf16_lossy(&data[..length as usize]))
}

fn selkies() -> Result<PathBuf, String> {
    Ok(programs()?.join("Selkies").join("selkies.exe"))
}

fn itself(arguments: &[&str]) -> Done {
    run(&selkies()?, arguments)
}

/// `netsh advfirewall firewall`, with the rule's program last.
fn firewall(arguments: &[&str]) -> Done {
    let program = format!("program={}", selkies()?.display());
    let mut line = vec!["advfirewall", "firewall"];
    line.extend_from_slice(arguments);
    line.push(&program);
    run(&system()?.join("netsh.exe"), &line)
}

fn add_rule(name: &str, does: &[&str]) -> Done {
    let name = format!("name={name}");
    for protocol in ["protocol=TCP", "protocol=UDP"] {
        let mut line = vec!["add", "rule", &name, "dir=in", protocol];
        line.extend_from_slice(does);
        firewall(&line)?;
    }
    Ok(())
}

fn delete_rules(name: &str) -> Done {
    firewall(&["delete", "rule", &format!("name={name}")])
}

/// Have `act` do something with the service, which is opened with `right`.
fn with_service(right: u32, act: impl Fn(SC_HANDLE) -> windows::core::Result<()>) -> Done {
    // SAFETY: both handles are this function's and closed once.
    let done = unsafe {
        OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).and_then(|manager| {
            let done = OpenServiceW(manager, w!("Selkies"), right).and_then(|service| {
                let done = act(service);
                let _ = CloseServiceHandle(service);
                done
            });
            let _ = CloseServiceHandle(manager);
            done
        })
    };
    done.map_err(|error| error.to_string())
}

/// `selkies service install`, with the arguments handed over before those every service has.
#[unsafe(no_mangle)]
pub extern "system" fn InstallService(install: MSIHANDLE) -> u32 {
    let done = handed(install).and_then(|more| {
        let mut line = vec!["service", "install"];
        line.extend(more.split_whitespace());
        line.extend([
            "--basic-auth-password-file",
            r"AppData\Local\Selkies\password.txt",
        ]);
        itself(&line)
    });
    end(install, "InstallService", true, done)
}

/// `selkies service uninstall`.
#[unsafe(no_mangle)]
pub extern "system" fn RemoveService(install: MSIHANDLE) -> u32 {
    let done = itself(&["service", "uninstall"]);
    end(install, "RemoveService", true, done)
}

/// What takes [`InstallService`] back, where there may be nothing to take.
#[unsafe(no_mangle)]
pub extern "system" fn UndoService(install: MSIHANDLE) -> u32 {
    let done = itself(&["service", "uninstall"]);
    end(install, "UndoService", false, done)
}

/// Start the service, by Windows' own call and no program.
#[unsafe(no_mangle)]
pub extern "system" fn StartService(install: MSIHANDLE) -> u32 {
    // SAFETY: the handle is open while the call runs.
    let done = with_service(START, |service| unsafe { StartServiceW(service, None) });
    end(install, "StartService", false, done)
}

/// Remove the service from Windows, likewise.
#[unsafe(no_mangle)]
pub extern "system" fn DropService(install: MSIHANDLE) -> u32 {
    // SAFETY: as in StartService.
    let done = with_service(DELETE, |service| unsafe { DeleteService(service) });
    end(install, "DropService", false, done)
}

/// Let private networks in and keep public ones out.
#[unsafe(no_mangle)]
pub extern "system" fn AddRules(install: MSIHANDLE) -> u32 {
    let done = add_rule(SERVED, &["action=allow", "profile=private"])
        .and_then(|()| add_rule(PUBLIC, &["action=block", "profile=public"]));
    end(install, "AddRules", true, done)
}

/// Remove every rule for the program, whoever made it.
#[unsafe(no_mangle)]
pub extern "system" fn DropRules(install: MSIHANDLE) -> u32 {
    end(install, "DropRules", false, delete_rules("all"))
}

/// Keep every other computer out.
#[unsafe(no_mangle)]
pub extern "system" fn RefuseOthers(install: MSIHANDLE) -> u32 {
    let done = add_rule(REFUSED, &["action=block"]);
    end(install, "RefuseOthers", false, done)
}

/// Take back what [`RefuseOthers`] made.
#[unsafe(no_mangle)]
pub extern "system" fn StopRefusing(install: MSIHANDLE) -> u32 {
    end(install, "StopRefusing", false, delete_rules(REFUSED))
}

/// `selkies service forget`, as the user who removes the product.
#[unsafe(no_mangle)]
pub extern "system" fn ForgetUser(install: MSIHANDLE) -> u32 {
    let done = selkies().and_then(|program| run_as_user(&program, &["service", "forget"]));
    end(install, "ForgetUser", false, done)
}

/// `selkies printer uninstall`.
#[unsafe(no_mangle)]
pub extern "system" fn RemovePrinter(install: MSIHANDLE) -> u32 {
    end(
        install,
        "RemovePrinter",
        false,
        itself(&["printer", "uninstall"]),
    )
}

/// `selkies pads uninstall`.
#[unsafe(no_mangle)]
pub extern "system" fn RemovePads(install: MSIHANDLE) -> u32 {
    end(install, "RemovePads", false, itself(&["pads", "uninstall"]))
}

/// Keep the installer that is running, handed as its product's code and the path of the package. Where
/// that fails the user is told that Windows needs the file they opened.
#[unsafe(no_mangle)]
pub extern "system" fn KeepSetup(install: MSIHANDLE) -> u32 {
    let done = handed(install).and_then(|handed| {
        let (code, package) = handed.split_once('|').ok_or("no installer to keep")?;
        keep(code, Path::new(package))
    });
    if let Err(error) = &done {
        say(
            install,
            INSTALLMESSAGE_WARNING,
            Some(NOT_KEPT),
            ["KeepSetup", error],
        );
    }
    end(install, "KeepSetup", false, done)
}

/// Remove the folder in which installers are kept, where there is one.
#[unsafe(no_mangle)]
pub extern "system" fn RemoveSetup(install: MSIHANDLE) -> u32 {
    let done = folder().and_then(|folder| match std::fs::remove_dir_all(&folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{} stays: {error}", folder.display()))
        }
        _ => Ok(()),
    });
    end(install, "RemoveSetup", false, done)
}

/// Remove the links of an installation that broke off, where Windows Installer did not find them.
#[unsafe(no_mangle)]
pub extern "system" fn UndoLinks(install: MSIHANDLE) -> u32 {
    let done = menu().and_then(|menu| drop_links(&menu, &selkies()?));
    if let Ok(names) = &done
        && !names.is_empty()
    {
        let removed = format!("removed {}", names.join(", "));
        say(install, INSTALLMESSAGE_INFO, None, ["UndoLinks", &removed]);
    }
    end(install, "UndoLinks", false, done.map(drop))
}

/// The product that is changed, and what [`wanted`] says of the installer that was opened for it.
fn other_name(install: MSIHANDLE) -> Result<(String, Option<(String, bool)>), String> {
    let code = property(install, w!("ProductCode"))?;
    let opened = property(install, w!("OriginalDatabase"))?;
    let name = wanted(&code, Path::new(&opened))?;
    Ok((code, name))
}

/// Have Windows open the product as its settings do, by which it finds the installer that is kept, and
/// set `HandedOn`, with which this one ends before a dialog asks anything (`infra/windows/msi.sh`). Where
/// that cannot be, the dialogs come up as ever: a removal needs no installer, and [`NeedName`] says what
/// the rest does.
#[unsafe(no_mangle)]
pub extern "system" fn HandOn(install: MSIHANDLE) -> u32 {
    let done = other_name(install).and_then(|(code, name)| {
        if matches!(name, Some((_, true))) {
            open(&system()?.join("msiexec.exe"), &["/i", &code])?;
            // SAFETY: the strings are literals.
            unsafe { MsiSetPropertyW(install, w!("HandedOn"), w!("1")) };
        }
        Ok(())
    });
    end(install, "HandOn", false, done)
}

/// End before anything is changed where Windows would not find the files it needs, and say what helps.
#[unsafe(no_mangle)]
pub extern "system" fn NeedName(install: MSIHANDLE) -> u32 {
    match other_name(install) {
        Ok((_, None)) => ERROR_SUCCESS.0,
        Ok((_, Some((name, _)))) => {
            say(install, INSTALLMESSAGE_ERROR, Some(OTHER_NAME), [&name, ""]);
            ERROR_INSTALL_FAILURE.0
        }
        Err(error) => {
            say(install, INSTALLMESSAGE_INFO, None, ["NeedName", &error]);
            ERROR_SUCCESS.0
        }
    }
}
