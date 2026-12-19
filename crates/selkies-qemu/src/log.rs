// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Minimal stderr logger matching Selkies' target conventions without extra subscriber crates.
//!
//! Only `selkies-qemu`'s short targets (`main`, `qemu`, `wayland`, `input`, `audio`, `clipboard`,
//! `qmp`) follow the configured level; dependency crates stay at `WARN` so D-Bus and Wayland
//! internals never flood session output.

use std::io::Write;

use log::{Level, LevelFilter, Log, Metadata, Record};

const OWN_TARGETS: &[&str] = &[
    "main",
    "qemu",
    "qmp",
    "wayland",
    "input",
    "audio",
    "clipboard",
    "selkies_qemu",
];

struct StderrLogger {
    level: LevelFilter,
}

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        let own = OWN_TARGETS
            .iter()
            .any(|prefix| target == *prefix || target.starts_with(&format!("{prefix}::")));
        let limit = if own {
            self.level
        } else {
            self.level.min(LevelFilter::Warn)
        };
        metadata.level() <= limit
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        let _ = writeln!(
            std::io::stderr().lock(),
            "{level} [{}] {}",
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

/// Installs the process-wide stderr logger at the validated level name.
pub fn init(level: &str) {
    let filter = match level {
        "error" => LevelFilter::Error,
        "warn" => LevelFilter::Warn,
        "debug" => LevelFilter::Debug,
        _ => LevelFilter::Info,
    };
    let logger = Box::leak(Box::new(StderrLogger { level: filter }));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(filter.max(LevelFilter::Warn));
    }
}
