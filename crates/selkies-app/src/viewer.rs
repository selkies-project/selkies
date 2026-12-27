/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The system's own program for a document, by which it is shown and printed.
//!
//! Only a file that begins as a PDF and is called one is opened, by the system's opener, which no
//! shell reads the name for. An opener that finds no program says so by how it ends, so it is waited
//! for a moment; one that is still there then has become the viewer.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How many documents are opened in how long: a session that prints without end fills no screen.
const MOST_OPENED: usize = 5;
const OPENED_IN: Duration = Duration::from_secs(30);
/// How long an opener has to say that it opened nothing.
#[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
const SAYS_WITHIN: Duration = Duration::from_secs(10);

/// Whether a file is called a PDF, by which the opener picks what reads it, and begins as one.
fn is_pdf(path: &Path) -> io::Result<bool> {
    let end = path.extension().unwrap_or_default();
    if !end.eq_ignore_ascii_case("pdf") {
        return Ok(false);
    }
    let mut start = [0; 5];
    let read = File::open(path)?.read_exact(&mut start);
    Ok(read.is_ok() && &start == b"%PDF-")
}

/// Opens a document in the system's viewer, unless too many were opened just now. Blocking, for as long
/// as the system takes to say whether it did.
///
/// # Errors
///
/// Where the file is no document, or no program opened it.
pub fn open_document(path: &Path) -> io::Result<()> {
    static OPENED: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
    if !is_pdf(path)? {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "it is no PDF"));
    }
    let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    opened.retain(|at| at.elapsed() < OPENED_IN);
    if opened.len() >= MOST_OPENED {
        return Ok(());
    }
    opened.push(Instant::now());
    drop(opened);
    open(path)
}

#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::kept_phone::open;

/// Hands a file to the program the system opens such files with.
#[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
fn open(path: &Path) -> io::Result<()> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(opener);
    command.arg(path).stdin(Stdio::null());
    begin(command.stdout(Stdio::null()).stderr(Stdio::null()))
}

/// Runs an opener, and returns once it ended or stays.
#[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
fn begin(opener: &mut std::process::Command) -> io::Result<()> {
    let mut child = opener.spawn()?;
    let until = Instant::now() + SAYS_WITHIN;
    while Instant::now() < until {
        match child.try_wait()? {
            None => std::thread::sleep(Duration::from_millis(50)),
            Some(ended) if ended.success() => return Ok(()),
            Some(ended) => return Err(io::Error::other(format!("the opener ended with {ended}"))),
        }
    }
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Hands a file to the program the system opens such files with.
#[cfg(windows)]
fn open(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows_sys::w;

    /// What is returned up to here is an error.
    const LAST_ERROR: isize = 32;
    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let none = std::ptr::null();
    let apartment = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
    // SAFETY: the strings end in a zero and outlive the call, and what is left out may be. Some viewers
    // are opened through COM, which is begun on this thread and ended on it where it was.
    let told = unsafe {
        let begun = CoInitializeEx(std::ptr::null(), apartment as u32) >= 0;
        let told = ShellExecuteW(
            std::ptr::null_mut(),
            w!("open"),
            file.as_ptr(),
            none,
            none,
            SW_SHOWNORMAL,
        );
        if begun {
            CoUninitialize();
        }
        told
    };
    if told as isize > LAST_ERROR {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecute answered {}",
            told as isize
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_pdf_that_is_called_one_is_opened() {
        let folder = std::env::temp_dir().join(format!("selkies-viewer-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("made");
        for (content, is) in [("%PDF-1.7", true), ("%PD", false), ("#!/bin/sh", false)] {
            let path = folder.join("a.pdf");
            std::fs::write(&path, content).expect("written");
            assert_eq!(is_pdf(&path).expect("read"), is, "{content}");
        }
        let script = folder.join("a.bat");
        std::fs::write(&script, "%PDF-1.7").expect("written");
        assert!(!is_pdf(&script).expect("read"));
        std::fs::remove_dir_all(&folder).expect("removed");
    }

    #[cfg(not(any(windows, target_os = "android", target_os = "ios")))]
    #[test]
    fn an_opener_that_opens_nothing_is_an_error() {
        let ends = |code: &str| {
            let mut opener = std::process::Command::new("sh");
            begin(opener.args(["-c", &format!("exit {code}")]))
        };
        assert!(ends("0").is_ok());
        let why = ends("3").expect_err("no program was found").to_string();
        assert!(why.ends_with("exit status: 3"), "{why}");
        let mut none = std::process::Command::new("/no/such/opener");
        assert!(begin(&mut none).is_err());
        let script = std::env::temp_dir().join(format!("selkies-no-{}.pdf", std::process::id()));
        std::fs::write(&script, "#!/bin/sh").expect("written");
        assert!(open_document(&script).is_err());
        std::fs::remove_file(script).expect("removed");
    }
}
