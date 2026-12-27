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
//! The log goes to the standard error stream and to `client.log` in the program's folder, the one
//! of the start before it kept as `client.log.old`, from the level `SELKIES_LOG` names (`off`,
//! `error`, `warn`, `info`, `debug`, or `trace`), `info` without it. Each line opens with its time in
//! UTC. The libraries below this program are heard from a warning on, and wholly at `trace` alone.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// What one start of the program writes into its file at most.
const FILE_BYTES: usize = 4 << 20;

/// The log's file and what it still takes, absent until [`start_log`] opened one.
static FILE: Mutex<Option<(File, usize)>> = Mutex::new(None);

/// Writes a line to the standard error stream and the file. A line that finds no place in either
/// is lost: the log never ends the program, not where nobody reads the stream any more either.
fn write_line(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
    let mut file = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((file, left)) = file.as_mut()
        && line.len() < *left
    {
        *left -= line.len() + 1;
        let _ = writeln!(file, "{line}");
    }
}

/// Opens `client.log` in `folder`, for the user alone, and keeps the one that is there as the old.
fn open_file(folder: &Path) -> std::io::Result<File> {
    fs::create_dir_all(folder)?;
    let path = folder.join("client.log");
    let _ = fs::rename(&path, folder.join("client.log.old"));
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Whether a line of `level` from `target` is one of a log kept at `most`.
///
/// A target of this program is a short word or a module of its own crates. `tracing` hands its spans
/// on whatever the level, and the PulseAudio library calls every connection that ends, one for each
/// look at the devices, an error: what fails there `cpal` tells as well.
fn is_kept(target: &str, level: Level, most: LevelFilter) -> bool {
    let own = target.starts_with("selkies") || !target.contains("::");
    level <= most
        && (own
            || most == LevelFilter::Trace
            || level <= Level::Warn && !target.starts_with("pulseaudio"))
}

/// The time of day in UTC at `since` the epoch, to the millisecond.
fn time_of_day(since: Duration) -> String {
    let (seconds, millis) = (since.as_secs() % 86_400, since.subsec_millis());
    let (hours, minutes) = (seconds / 3_600, seconds / 60 % 60);
    format!("{hours:02}:{minutes:02}:{:02}.{millis:03}", seconds % 60)
}

struct Lines;

impl Log for Lines {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        is_kept(meta.target(), meta.level(), log::max_level())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        write_line(&format!(
            "{} {:<5} {}: {}",
            time_of_day(now.unwrap_or_default()),
            record.level(),
            record.target(),
            record.args()
        ));
    }

    fn flush(&self) {}
}

/// Starts the log, its file in `folder`, and has a panic of the main thread shown as what ends the
/// program.
pub fn start_log(folder: Option<&Path>) {
    let level = std::env::var("SELKIES_LOG").ok();
    let level = level.and_then(|level| level.trim().parse().ok());
    if log::set_logger(&Lines).is_ok() {
        log::set_max_level(level.unwrap_or(LevelFilter::Info));
    }
    match folder.map(|folder| (folder, open_file(folder))) {
        Some((_, Ok(file))) => {
            *FILE.lock().unwrap_or_else(PoisonError::into_inner) = Some((file, FILE_BYTES));
        }
        Some((folder, Err(err))) => log::warn!("no log is kept in {}: {err}", folder.display()),
        None => log::warn!("no log is kept, as this user has no folder for settings"),
    }
    std::panic::set_hook(Box::new(|panic| {
        let trace = std::backtrace::Backtrace::capture();
        write_line(&format!("PANIC {panic}\n{trace}"));
        if std::thread::current().name() == Some("main") {
            fail(&format!(
                "selkies-client stopped at a fault of its own: {panic}"
            ));
        }
    }));
}

/// Takes the console of the program that started this one, where it has one.
// The library Android loads has none to take
#[cfg_attr(target_os = "android", allow(dead_code))]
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
    write_line(what);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_the_programs_story_and_not_its_libraries() {
        let info = LevelFilter::Info;
        for own in ["front", "decode", "selkies_client_core::carrier"] {
            assert!(is_kept(own, Level::Info, info), "{own}");
            assert!(!is_kept(own, Level::Debug, info), "{own}");
        }
        for other in ["zbus::connection", "tracing::span", "rtc_ice::agent"] {
            assert!(!is_kept(other, Level::Info, info), "{other}");
            assert!(!is_kept(other, Level::Debug, LevelFilter::Debug), "{other}");
            assert!(is_kept(other, Level::Warn, info), "{other}");
            assert!(is_kept(other, Level::Trace, LevelFilter::Trace), "{other}");
        }
        assert!(!is_kept("tracing::span", Level::Trace, info));
        assert!(!is_kept("pulseaudio::client", Level::Error, info));
    }

    #[test]
    fn a_line_has_the_time_of_day() {
        let at = Duration::from_millis(86_400_000 * 3 + 3_600_000 * 7 + 60_000 * 5 + 9_042);
        assert_eq!(time_of_day(at), "07:05:09.042");
    }

    #[test]
    fn the_log_of_the_start_before_is_kept_once() {
        let folder =
            std::env::temp_dir().join(format!("selkies-client-log-{}", std::process::id()));
        for start in ["first", "second", "third"] {
            writeln!(open_file(&folder).unwrap(), "{start}").unwrap();
        }
        let read = |name: &str| fs::read_to_string(folder.join(name)).unwrap();
        assert_eq!(
            (read("client.log").as_str(), read("client.log.old").as_str()),
            ("third\n", "second\n")
        );
        fs::remove_dir_all(folder).unwrap();
    }
}
