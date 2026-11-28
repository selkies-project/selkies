/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Global and command-local help reach their respective handlers.

use std::process::Command;
use std::time::Duration;

use selkies_suites::{Checks, server_binary};

/// What the server's own help opens with, which a command's help must not print.
const SERVER_HELP: &str = "Selkies WebSocket Streaming Server";

/// The output of the server run with `args`, both streams, when it exits zero within its bound.
fn help(args: &[&str]) -> Result<String, String> {
    use std::io::Read;
    let mut child = Command::new(server_binary())
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("{} did not start: {e}", server_binary().display()))?;
    // Both pipes are drained while the command runs: a help text past the pipe's buffer
    // would otherwise hold its writer, and the command, until the deadline.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("still running after 30s".to_owned());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&stdout.join().unwrap_or_default()),
        String::from_utf8_lossy(&stderr.join().unwrap_or_default())
    );
    if status.success() {
        Ok(text)
    } else {
        Err(format!("{status}: {text}"))
    }
}

#[test]
#[ignore = "needs a built selkies server (SELKIES_TEST_SERVER)"]
fn each_help_flag_reaches_the_handler_of_its_own_command() {
    let mut checks = Checks::new("commands");
    for (label, args, wanted, unwanted) in [
        ("global", &["--help"][..], SERVER_HELP, None),
        (
            "session",
            &["session", "--help"][..],
            "Start a desktop session and Selkies streaming it",
            Some(SERVER_HELP),
        ),
        (
            "resize",
            &["resize", "--help"][..],
            "usage: selkies resize <WxH>",
            Some(SERVER_HELP),
        ),
    ] {
        let output = help(args);
        let ok = output.as_ref().is_ok_and(|text| {
            text.contains(wanted) && unwanted.is_none_or(|other| !text.contains(other))
        });
        let shown = match &output {
            Ok(text) => text.lines().next().unwrap_or_default().to_owned(),
            Err(why) => why.clone(),
        };
        checks.check(&format!("{label} help uses the local handler"), ok, shown);
    }
    checks.finish("");
}
