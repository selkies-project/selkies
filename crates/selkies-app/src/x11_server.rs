/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An X server for a test alone.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

/// A server without a screen anybody sees, which ends with this.
pub struct Server {
    process: Child,
    /// What it is reached by.
    pub name: String,
}

impl Server {
    /// None where the system has no such server.
    pub fn start() -> Option<Self> {
        let mut command = Command::new("Xvfb");
        command.args(["-displayfd", "1", "-nolisten", "tcp"]);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        let Ok(mut process) = command.spawn() else {
            eprintln!("not tried: there is no Xvfb here");
            return None;
        };
        let mut number = String::new();
        let mut said = BufReader::new(process.stdout.take()?);
        said.read_line(&mut number).ok()?;
        let name = format!(":{}", number.trim());
        Some(Self { process, name })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
