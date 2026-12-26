/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where the program's words go on Windows.
//!
//! The program is of the windows subsystem, so that no console opens beside its window. Started
//! from a console it writes there ([`attach`]), and into a pipe or a file as any program does;
//! started from Explorer it has nowhere to write, so what ends it is shown in a dialog ([`fail`]),
//! a panic among it. Elsewhere both come down to the standard streams.
//!
//! The log goes to the standard error stream, from the level `SELKIES_LOG` names (`off`, `error`,
//! `warn`, `info`, `debug`, or `trace`), `info` without it.

use log::{LevelFilter, Log, Metadata, Record};

struct StandardError;

impl Log for StandardError {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        eprintln!(
            "{:<5} {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {}
}

/// Starts the log, and has a panic of the main thread shown as what ends the program.
pub fn start_log() {
    let level = std::env::var("SELKIES_LOG").ok();
    let level = level.and_then(|level| level.trim().parse().ok());
    if log::set_logger(&StandardError).is_ok() {
        log::set_max_level(level.unwrap_or(LevelFilter::Info));
    }
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        usual(panic);
        if std::thread::current().name() == Some("main") {
            fail(&format!(
                "selkies-client stopped at a fault of its own: {panic}"
            ));
        }
    }));
}

/// Takes the console of the program that started this one, where it has one.
pub fn attach() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: the call takes no pointer, and a parent without a console is an error it returns.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}

/// Says why the program ends, in a dialog where no console and no file would hold it.
pub fn fail(what: &str) {
    eprintln!("{what}");
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        if !std::io::stderr().as_raw_handle().is_null() {
            return;
        }
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (text, title) = (wide(what), wide("Selkies Client"));
        // SAFETY: both strings end in a zero and outlive the call, and a dialog needs no owner.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            )
        };
    }
}
