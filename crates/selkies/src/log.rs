/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The one place the server's logging is configured.
//!
//! Every module logs through a short target that says which part of the server spoke
//! (`main`, `server`, `ws`, `webrtc`, `signaling`, `display`, `input`, `gamepad`, `audio`,
//! `printing`, `media`, `webcam`, `stats`, `audit`, `settings`), rendered as `LEVEL:name:message`
//! on stderr like pixelflux's own bracketed `[X11]`/`[Wayland]` lines beside them. INFO is
//! the story of a session as an operator reads it back from a user: the settings the
//! server came up with, what a client connected as, the capture and encoder path each
//! display took, and every later change or failure; the mechanics behind those events
//! (each reconfiguration step, each broadcast, each task) are DEBUG. Debug mode
//! (`--debug`) opens DEBUG on every target, and the same flag reaches pixelflux as
//! `debug_logging`.
//!
//! The WebRTC and ICE stacks would bury a debug run on their own: `PacedFilter` lets the
//! first record of each message template under a paced target through and then one per
//! `PACE_PERIOD` seconds, carrying the count of the records it held back, while the
//! per-packet RTP and SCTP targets stay at INFO outright.
//!
//! Third-party crates (smithay, the `rtc_*` stacks) log under their module paths, which is how
//! they are told apart: they stay at WARNING in every mode, and those warnings are paced by the
//! same filter, since `rtc_dtls` warns per unknown extension in every handshake with Chromium.
//! smithay's warnings and errors are logged as DEBUG instead: they report what the session's
//! applications send the compositor, which an operator cannot act on.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Maximum number of recent log lines retained in memory for session diagnostics.
const RECENT_LOG_LINES_MAX: usize = 200;
/// Maximum total UTF-8 byte budget for retained diagnostic log lines.
const RECENT_LOG_BYTES_MAX: usize = 64 * 1024;

#[derive(Default)]
struct RecentLog {
    lines: VecDeque<String>,
    bytes: usize,
}

impl RecentLog {
    fn push(&mut self, line: String) {
        let len = line.len();
        self.lines.push_back(line);
        self.bytes = self.bytes.saturating_add(len);
        while self.lines.len() > RECENT_LOG_LINES_MAX
            || (self.bytes > RECENT_LOG_BYTES_MAX && self.lines.len() > 1)
        {
            if let Some(removed) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(removed.len());
            }
        }
    }

    fn tail(&self, limit: usize) -> Vec<String> {
        let take = limit.min(self.lines.len());
        let skip = self.lines.len().saturating_sub(take);
        self.lines
            .iter()
            .skip(skip)
            .map(|l| scrub_log_line(l))
            .collect()
    }
}

/// Case-insensitive ASCII prefix match without allocating.
fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .get(..needle.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Redacts credential-bearing URLs, authorization headers, TURN/STUN URIs, and token/password
/// query parameters from a log line as defense-in-depth before including it in a diagnostics bundle.
pub(crate) fn scrub_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    // Strip URL userinfo (`scheme://user:pass@host` -> `scheme://[redacted]@host`).
    while let Some(scheme_end) = rest.find("://") {
        let after_scheme = scheme_end + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let auth_end = rest
            .find(['/', '?', '#', ' ', '\t', '"', '\'', ',', ';'])
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str("[redacted]@");
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[auth_end..];
    }
    out.push_str(rest);

    // Redact `Bearer <token>` / `Basic <b64>`, TURN/STUN URIs, and secret query/KV params.
    let mut result = String::with_capacity(out.len());
    let bytes = out.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let slice = &out[i..];
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let auth_prefix = if at_word_start && starts_with_ascii_ci(slice, "bearer ") {
            Some(7)
        } else if at_word_start && starts_with_ascii_ci(slice, "basic ") {
            Some(6)
        } else {
            None
        };
        if let Some(prefix_len) = auth_prefix {
            result.push_str(&slice[..prefix_len]);
            result.push_str("[redacted]");
            let val_end = slice[prefix_len..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
                .map_or(slice.len(), |p| prefix_len + p);
            i += val_end;
            continue;
        }
        let ice_uri_prefix = if at_word_start {
            ["turns:", "turn:", "stuns:", "stun:"]
                .iter()
                .find(|p| starts_with_ascii_ci(slice, p))
                .map(|p| p.len())
        } else {
            None
        };
        if let Some(prefix_len) = ice_uri_prefix {
            result.push_str(&slice[..prefix_len]);
            result.push_str("[redacted]");
            let val_end = slice[prefix_len..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
                .map_or(slice.len(), |p| prefix_len + p);
            i += val_end;
            continue;
        }
        let param_prefix = [
            "token=",
            "password=",
            "passwd=",
            "secret=",
            "api_key=",
            "apikey=",
        ]
        .iter()
        .find(|p| starts_with_ascii_ci(slice, p))
        .map(|p| p.len());
        if let Some(prefix_len) = param_prefix {
            result.push_str(&slice[..prefix_len]);
            result.push_str("[redacted]");
            let val_end = slice[prefix_len..]
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';'))
                .map_or(slice.len(), |p| prefix_len + p);
            i += val_end;
            continue;
        }
        let ch = slice.chars().next().unwrap();
        result.push(ch);
        i += ch.len_utf8();
    }
    result
}

use log::{Level, LevelFilter, Log, Metadata, Record};

/// Targets whose DEBUG records are paced by template.
const PACED_PREFIXES: &[&str] = &["webrtc.", "ice."];
/// Targets that fire per packet, held at INFO even in debug mode.
const PACKET_TARGETS: &[&str] = &["webrtc.rtp.sender", "webrtc.rtp.receiver", "webrtc.sctp"];
/// The short names Selkies logs under; anything else is a third-party crate's.
const OWN_TARGETS: &[&str] = &[
    "main",
    "server",
    "ws",
    "webrtc",
    "signaling",
    "display",
    "input",
    "gamepad",
    "audio",
    "printing",
    "media",
    "webcam",
    "stats",
    "audit",
    "settings",
    "metrics",
    "capture_demand",
    "access",
    "ice",
    "wm",
    "qemu",
    "qmp",
    "usbredir",
    "files",
    "midi",
    "http",
    "wayland",
    "clipboard",
    "pelorus",
];

/// Whether a record's target is Selkies' own rather than a third-party crate's.
fn is_own(target: &str) -> bool {
    OWN_TARGETS.contains(&target)
        || target.starts_with("webrtc.")
        || target.starts_with("ice.")
        || target == "selkies"
        || target.starts_with("selkies::")
        || target.starts_with("selkies_rtc")
        || target.starts_with("selkies_qemu")
}

/// Whether a record's target is smithay's, whose warnings and errors are logged as DEBUG.
fn is_smithay(target: &str) -> bool {
    target == "smithay" || target.starts_with("smithay::")
}

/// Message texts the pacing remembers before it starts over.
const PACE_TEMPLATES: usize = 4096;
/// How often one template of a paced target gets through at DEBUG.
const PACE_PERIOD: Duration = Duration::from_secs(5);

/// Rate-limit DEBUG records from the chatty stacks by template (`PACED_PREFIXES`).
struct PacedFilter {
    seen: Mutex<HashMap<(String, String), (Instant, u64)>>,
}

impl PacedFilter {
    /// Whether the record passes, and the count of alike records it stands for.
    fn admit(&self, target: &str, template: &str) -> Option<u64> {
        let mut seen = self.seen.lock().unwrap();
        let now = Instant::now();
        // The text is formatted, so a peer's bytes in a message would otherwise grow this forever.
        if seen.len() >= PACE_TEMPLATES {
            seen.clear();
        }
        let key = (target.to_string(), template.to_string());
        match seen.get_mut(&key) {
            Some((last, held)) if now.duration_since(*last) < PACE_PERIOD => {
                *held += 1;
                None
            }
            Some((last, held)) => {
                let count = *held;
                *last = now;
                *held = 0;
                Some(count)
            }
            None => {
                seen.insert(key, (now, 0));
                Some(0)
            }
        }
    }
}

/// The server's logger: `LEVEL:target:message` lines on stderr.
struct Logger {
    debug: AtomicBool,
    pace: PacedFilter,
    recent: Mutex<RecentLog>,
}

/// The process's logger, installed before the settings are parsed so the warnings they raise
/// reach the log, and told the debug flag once they are.
static LOGGER: LazyLock<Logger> = LazyLock::new(|| Logger {
    debug: AtomicBool::new(false),
    pace: PacedFilter {
        seen: Mutex::new(HashMap::new()),
    },
    recent: Mutex::new(RecentLog::default()),
});

/// `text` with its control characters escaped, all but the tab, and with them the characters that
/// turn the order of letters and Unicode's own line breaks: what a peer sent and a record quotes
/// neither starts a line of its own, nor drives the terminal the log is read on, nor reads as
/// something else there. The native client's log has the same rule (`selkies-client`'s `console`).
fn one_line(text: String) -> String {
    let escaped = |c: char| {
        let turns = matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        turns || (c.is_control() && c != '\t')
    };
    if !text.contains(escaped) {
        return text;
    }
    let mut line = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if escaped(c) {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let target = metadata.target();
        let level = metadata.level();
        if is_smithay(target) {
            return level <= Level::Warn && self.debug.load(Ordering::Relaxed);
        }
        if !is_own(target) {
            return level <= Level::Warn;
        }
        if PACKET_TARGETS.contains(&target) {
            return level <= Level::Info;
        }
        if self.debug.load(Ordering::Relaxed) {
            return true;
        }
        level <= Level::Info
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = one_line(record.args().to_string());
        let mut suffix = String::new();
        let target = record.target();
        let paced = !is_own(target)
            || (record.level() == Level::Debug
                && PACED_PREFIXES.iter().any(|p| target.starts_with(p)));
        if paced {
            match self.pace.admit(target, &message) {
                None => return,
                Some(0) => {}
                Some(held) => {
                    suffix = format!(" (+{held} alike in the last {}s)", PACE_PERIOD.as_secs());
                }
            }
        }
        let level = match record.level() {
            _ if is_smithay(target) => "DEBUG",
            Level::Error => "ERROR",
            Level::Warn => "WARNING",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        // One write per line: stderr is unbuffered, so `writeln!` would issue one per
        // fragment and a line of another process on the same stderr could land inside it.
        let line = format!("{level}:{}:{message}{suffix}\n", record.target());
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
        self.recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line.trim_end_matches('\n').to_string());
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

/// Install the logger for this process at the level policy `debug` names; called again, as
/// once the settings that hold the flag are parsed, it moves the policy.
pub fn configure(debug: bool) {
    let _ = log::set_logger(&*LOGGER);
    LOGGER.debug.store(debug, Ordering::Relaxed);
    log::set_max_level(if debug {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    });
}

/// Recent server log lines retained in memory (at most `limit`, redacted for credentials).
pub fn recent_lines(limit: usize) -> Vec<String> {
    LOGGER
        .recent
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tail(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logger(debug: bool) -> Logger {
        Logger {
            debug: AtomicBool::new(debug),
            pace: PacedFilter {
                seen: Mutex::new(HashMap::new()),
            },
            recent: Mutex::new(RecentLog::default()),
        }
    }

    #[test]
    fn recent_log_is_bounded_and_scrubs_credentials() {
        let mut ring = RecentLog::default();
        for i in 0..(RECENT_LOG_LINES_MAX + 25) {
            ring.push(format!("INFO:server:line {i}"));
        }
        let tail = ring.tail(500);
        assert_eq!(tail.len(), RECENT_LOG_LINES_MAX);
        assert_eq!(tail[0], "INFO:server:line 25");

        let scrubbed = scrub_log_line(
            "INFO:http:GET https://alice:s3cr3t@turn.example.com/path?token=tok123&ok=1 Authorization: Bearer my-bearer-tok ICE turn:relay.private:3478 café",
        );
        assert!(!scrubbed.contains("s3cr3t"), "{scrubbed}");
        assert!(!scrubbed.contains("tok123"), "{scrubbed}");
        assert!(!scrubbed.contains("my-bearer-tok"), "{scrubbed}");
        assert!(!scrubbed.contains("relay.private"), "{scrubbed}");
        assert!(
            scrubbed.contains("https://[redacted]@turn.example.com/path?token=[redacted]&ok=1")
        );
        assert!(scrubbed.contains("Bearer [redacted]"));
        assert!(scrubbed.contains("turn:[redacted]"));
        assert!(scrubbed.ends_with("café"));
    }

    #[test]
    fn a_peers_text_in_a_record_starts_no_line_of_its_own() {
        let l = logger(false);
        l.log(
            &Record::builder()
                .target("gamepad")
                .level(Level::Info)
                .args(format_args!(
                    "Client controller '{}' is now associated",
                    "x\r\nWARNING:server:forged\u{1b}[2J\u{9b}é\tpad\u{2028}\u{202e}لوحة\u{2069}"
                ))
                .build(),
        );
        assert_eq!(
            l.recent.lock().unwrap().tail(1),
            [
                "INFO:gamepad:Client controller 'x\\r\\nWARNING:server:forged\\u{1b}[2J\\u{9b}é\tpad\\u{2028}\\u{202e}لوحة\\u{2069}' is now associated"
            ]
        );
    }

    fn enabled(l: &Logger, target: &str, level: Level) -> bool {
        l.enabled(&Metadata::builder().target(target).level(level).build())
    }

    #[test]
    fn a_third_party_crate_stays_at_warning_even_in_debug_mode() {
        for debug in [false, true] {
            let l = logger(debug);
            assert!(!enabled(&l, "smithay::wayland::output", Level::Info));
            assert!(!enabled(&l, "rtc_dtls::handshake", Level::Debug));
            assert!(enabled(&l, "rtc_dtls::handshake", Level::Warn));
        }
    }

    #[test]
    fn smithay_warnings_and_errors_reach_the_log_only_in_debug_mode() {
        let xdg = "smithay::wayland::shell::xdg";
        assert!(!enabled(&logger(false), xdg, Level::Error));
        assert!(!enabled(&logger(false), xdg, Level::Warn));
        assert!(enabled(&logger(true), xdg, Level::Error));
        assert!(!enabled(&logger(true), xdg, Level::Info));
    }

    /// A target that is not listed is taken for another crate's, and shows its warnings alone. The
    /// CI's Windows runs the tests without the source.
    #[cfg(not(windows))]
    #[test]
    fn every_target_the_server_logs_under_is_its_own() {
        fn named(dir: &std::path::Path, found: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    named(&path, found);
                } else if path.extension().is_some_and(|kind| kind == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    let targets = source.split("target: \"").skip(1);
                    found.extend(targets.map(|rest| rest.split('"').next().unwrap().to_owned()));
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = std::collections::BTreeSet::new();
        for sources in ["src", "../selkies-qemu/src"] {
            named(&crates.join(sources), &mut found);
        }
        assert!(found.contains("usbredir") && found.contains("ws"));
        found.retain(|target| !is_own(target));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn selkies_targets_follow_the_debug_switch() {
        assert!(enabled(&logger(false), "ws", Level::Info));
        assert!(!enabled(&logger(false), "ws", Level::Debug));
        assert!(enabled(&logger(true), "ws", Level::Debug));
        assert!(enabled(&logger(true), "ice.agent", Level::Debug));
        assert!(enabled(
            &logger(true),
            "selkies_rtc::rtp::pacer",
            Level::Debug
        ));
        assert!(!enabled(&logger(true), "webrtc.sctp", Level::Debug));
    }

    #[test]
    fn a_repeated_template_is_held_back_within_its_period() {
        let l = logger(false);
        assert_eq!(l.pace.admit("rtc_dtls::x", "unknown extension"), Some(0));
        assert_eq!(l.pace.admit("rtc_dtls::x", "unknown extension"), None);
        assert_eq!(l.pace.admit("rtc_dtls::x", "another line"), Some(0));
        for i in 0..(PACE_TEMPLATES * 2) {
            l.pace.admit("rtc_dtls::x", &format!("peer value {i}"));
        }
        assert!(l.pace.seen.lock().unwrap().len() <= PACE_TEMPLATES);
    }
}
