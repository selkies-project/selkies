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
//!
//! Much of what a line quotes a server wrote, so each is one line with an end ([`Line`]), whoever
//! logs it, and a file that is full keeps how the program started and what came last ([`Kept`]).

use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// What one start of the program keeps in its file at most.
const FILE_BYTES: u64 = 4 << 20;
/// What a line takes at most.
const LINE_BYTES: usize = 4096;

/// The log's file, absent until [`start_log`] opened one.
static FILE: Mutex<Option<Kept>> = Mutex::new(None);

/// A log's file, which takes at most `most` bytes. Its first half stays; where the rest is full, that
/// is begun anew, so that nobody who has much written hides how the program started or ended.
struct Kept {
    file: File,
    most: u64,
    /// How much is written, and where the last line in the first half ends.
    size: u64,
    half: u64,
    /// Whether the rest was begun anew.
    is_begun_anew: bool,
}

impl Kept {
    const fn new(file: File, most: u64) -> Self {
        Self {
            file,
            most,
            size: 0,
            half: 0,
            is_begun_anew: false,
        }
    }

    /// Writes a line that ends in its break.
    fn write(&mut self, line: &str) -> std::io::Result<()> {
        if self.size + line.len() as u64 > self.most {
            self.file.set_len(self.half)?;
            self.file.seek(SeekFrom::Start(self.half))?;
            self.size = self.half;
            self.is_begun_anew = true;
            self.put("(lines are left out here)\n")?;
        }
        self.put(line)?;
        if !self.is_begun_anew && self.size <= self.most / 2 {
            self.half = self.size;
        }
        Ok(())
    }

    fn put(&mut self, line: &str) -> std::io::Result<()> {
        self.file.write_all(line.as_bytes())?;
        self.size += line.len() as u64;
        Ok(())
    }
}

/// One line of the log as it is written into: without what would begin another, drive the terminal
/// it is read on, or turn the order of its letters, each of which it has escaped; and cut at its end.
#[derive(Default)]
struct Line(String);

impl fmt::Write for Line {
    /// An error once the line is full, so that no more is put into words.
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for c in text.chars() {
            if self.0.len() >= LINE_BYTES {
                self.0.push('\u{2026}');
                return Err(fmt::Error);
            }
            let turns = matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if turns || (c.is_control() && c != '\t') {
                self.0.extend(c.escape_default());
            } else {
                self.0.push(c);
            }
        }
        Ok(())
    }
}

impl Line {
    fn of(words: fmt::Arguments<'_>) -> Self {
        let mut line = Self::default();
        let _ = line.write_fmt(words);
        line
    }

    /// Writes it to the standard error stream and the file. A line that finds no place in either is
    /// lost: the log never ends the program, not where nobody reads the stream any more either.
    fn write(mut self) {
        self.0.push('\n');
        let _ = std::io::stderr().write_all(self.0.as_bytes());
        let mut file = FILE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = file.as_mut() {
            let _ = kept.write(&self.0);
        }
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

/// The line of `record`, logged at `since` the epoch.
fn line_of(since: Duration, record: &Record<'_>) -> Line {
    Line::of(format_args!(
        "{} {:<5} {}: {}",
        time_of_day(since),
        record.level(),
        record.target(),
        record.args()
    ))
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
        line_of(now.unwrap_or_default(), record).write();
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
            *FILE.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(Kept::new(file, FILE_BYTES));
        }
        Some((folder, Err(err))) => log::warn!("no log is kept in {}: {err}", folder.display()),
        None => log::warn!("no log is kept, as this user has no folder for settings"),
    }
    std::panic::set_hook(Box::new(|panic| {
        let trace = std::backtrace::Backtrace::capture();
        Line::of(format_args!("PANIC {panic}")).write();
        for line in trace.to_string().lines() {
            Line::of(format_args!("{line}")).write();
        }
        if std::thread::current().name() == Some("main") {
            // One line, since what went wrong may quote a server.
            let what = format_args!("selkies-client stopped at a fault of its own: {panic}");
            fail(&Line::of(what).0);
        }
    }));
}

/// Closes the log's file, before the folder it is in goes.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub fn end_log() {
    *FILE.lock().unwrap_or_else(PoisonError::into_inner) = None;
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
    for line in what.lines() {
        Line::of(format_args!("{line}")).write();
    }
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
    fn no_words_of_a_server_make_a_line_of_their_own() {
        let written = |words: &str| {
            let mut record = Record::builder();
            let record = record.level(Level::Info).target("front");
            line_of(
                Duration::ZERO,
                &record.args(format_args!("mode: {words}")).build(),
            )
            .0
        };
        let begins = "00:00:00.000 INFO  front: mode: ";
        let plain = "h264\tDésktop \u{645}\u{631} \u{1f5a5}";
        assert_eq!(written(plain), format!("{begins}{plain}"));

        let faked = "a\r\n00:00:01.000 ERROR front: b\u{1b}[2J\u{85}\u{9b}\u{2028}\u{202e}\0";
        let line = written(faked);
        assert_eq!(line.lines().count(), 1, "{line}");
        assert!(!line.contains(char::is_control), "{line}");
        assert_eq!(
            line,
            format!(
                "{begins}a\\r\\n00:00:01.000 ERROR front: b\\u{{1b}}[2J\\u{{85}}\\u{{9b}}\\u{{2028}}\\u{{202e}}\\u{{0}}"
            )
        );
    }

    #[test]
    fn a_line_and_the_file_have_an_end_and_the_file_keeps_both_of_its() {
        let line = Line::of(format_args!("{}", "\u{1b}".repeat(1 << 20))).0;
        assert!(line.len() < LINE_BYTES + 16 && line.ends_with('\u{2026}'));

        let folder =
            std::env::temp_dir().join(format!("selkies-client-full-{}", std::process::id()));
        let mut kept = Kept::new(open_file(&folder).unwrap(), 10_000);
        let path = folder.join("client.log");
        for n in 0..5_000 {
            kept.write(&format!("line {n}\n")).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= 10_000, "{n}");
        }
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_dir_all(folder).unwrap();
        assert!(text.starts_with("line 0\nline 1\n"));
        assert!(text.ends_with("line 4998\nline 4999\n"));
        let gaps = text.lines().filter(|line| !line.starts_with("line "));
        assert_eq!(gaps.count(), 1, "what is missing is said once");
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
