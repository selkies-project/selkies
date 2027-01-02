/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The example container's entrypoint (addons/base/container-entrypoint.sh), run by bash
//! against stand-ins for what it asks, so what is checked is the shipped script rather than a
//! restatement of it.
//!
//! The address the embedded TURN server hands out. A TURN server is only useful at the address
//! a browser outside the container can reach it on, and nothing inside the container can see
//! that address: it has to be asked of a public resolver. Every way that can go wrong ends in a
//! session that negotiates and then carries no media: a resolver diagnostic mistaken for an
//! answer, an IPv6 literal left unbracketed for a URL, or no answer at all taken as an empty
//! address rather than the container's own. The address helpers (addons/base/turn-address) run
//! against stubbed lookups, and so does the choice of whether the container has a TURN server of
//! its own, which asks nobody anything: that waits until the server starts WebRTC.
//!
//! The sound services' finish scripts run on a process group whose leader a signal ended alone, as
//! it does dbus-run-session: what the service had started must not outlive it.
//!
//! Which backend the entrypoint starts is held by the server's own tests
//! (`crates/selkies/src/session_screens/entrypoint_tests.rs`). These need only bash, so they run
//! with `cargo test --workspace`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use selkies_suites::server::run_within;
use selkies_suites::{Checks, repo, workdir};

/// The entrypoint's text.
fn entrypoint() -> String {
    std::fs::read_to_string(repo().join("addons/base/container-entrypoint.sh"))
        .expect("the entrypoint")
}

/// A scratch directory of its own for one run.
fn scratch(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let dir = workdir().join(format!(
        "entrypoint-{tag}-{}-{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("the scratch directory");
    dir
}

/// Writes an executable shell script.
fn script(path: &Path, body: &str) {
    std::fs::write(path, body).expect("a script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("its mode");
}

/// A PATH with `dir` in front of this one.
fn path_with(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// What bash prints running `file` with `env` over a cleared environment of the variables named.
fn bash(file: &Path, env: &[(&str, String)], cleared: &[&str]) -> (String, String, bool) {
    let mut command = Command::new("bash");
    command.arg(file);
    for name in cleared {
        command.env_remove(name);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    match run_within(&mut command, Duration::from_secs(120)) {
        Ok(ran) => (ran.stdout, ran.stderr, ran.status.success()),
        Err(e) => (String::new(), e, false),
    }
}

/// The script the server runs for the TURN host.
fn turn_address() -> PathBuf {
    repo().join("addons/base/turn-address")
}

/// The part of `text` from `begin` up to `end`.
fn between<'a>(text: &'a str, begin: &str, end: &str) -> &'a str {
    let start = text.find(begin).expect(begin);
    let stop = text.find(end).expect(end);
    &text[start..stop]
}

/// The address helpers as `turn-address` defines them.
fn address_helpers() -> String {
    let body = std::fs::read_to_string(turn_address()).expect("turn-address");
    between(&body, "asked_address() {", "ADDRESS_FILE=").to_owned()
}

/// What the entrypoint resolves for TURN, as it does.
fn turn_choice() -> String {
    let choice = entrypoint();
    let choice = between(
        &choice,
        "external_turn_configured() {",
        "# Persist the environment",
    );
    format!("is_true() {{ [[ \"$1\" = true ]]; }}\n{choice}")
}

/// One helper's output with the lookups it depends on stubbed; a stub that is not given answers
/// nothing.
fn ask(lib: &str, call: &str, dig: &str, hostname: &str, getent: &str) -> String {
    let dir = scratch("turn");
    for (name, body) in [("dig", dig), ("hostname", hostname), ("getent", getent)] {
        script(&dir.join("bin").join(name), &format!("#!/bin/sh\n{body}\n"));
    }
    let file = dir.join("lib.sh");
    std::fs::write(&file, format!("{lib}\n{call}\n")).expect("the helper script");
    bash(&file, &[("PATH", path_with(&dir.join("bin")))], &[])
        .0
        .trim()
        .to_owned()
}

const NONE: &str = "exit 1";

/// The TURN variables, each set explicitly so a stray one where the tests run decides nothing.
const TURN_VARS: [&str; 7] = [
    "SELKIES_TURN_REST_URI",
    "SELKIES_TURN_USERNAME",
    "SELKIES_TURN_PASSWORD",
    "SELKIES_TURN_SHARED_SECRET",
    "SELKIES_TURN_HOST",
    "SELKIES_TURN_HOST_COMMAND",
    "SELKIES_TURN_PORT",
];

/// Whether the container has a TURN server of its own with `set`, found without a lookup.
fn internal_turn(lib: &str, set: &[(&str, &str)]) -> bool {
    let dir = scratch("turn-choice");
    let asked = dir.join("asked");
    for name in ["dig", "getent", "hostname"] {
        script(
            &dir.join("bin").join(name),
            &format!("#!/bin/sh\necho {name} >> '{}'\n", asked.display()),
        );
    }
    let setup: String = TURN_VARS
        .iter()
        .map(|k| {
            format!(
                "export {k}=\"{}\"\n",
                set.iter().find(|(n, _)| n == k).map_or("", |(_, v)| *v)
            )
        })
        .collect();
    let file = dir.join("lib.sh");
    std::fs::write(
        &file,
        format!("{setup}{lib}\necho \"$SELKIES_TURN_HOST_COMMAND\"\n"),
    )
    .expect("the helper script");
    let env = [("PATH", path_with(&dir.join("bin")))];
    let command = bash(&file, &env, &["SELKIES_MODE", "SELKIES_ENABLE_DUAL_MODE"]).0;
    assert!(!asked.exists(), "the entrypoint asked for an address");
    command.trim() == "turn-address"
}

#[test]
fn the_turn_server_hands_out_a_reachable_address() {
    let lib = address_helpers();
    let mut checks = Checks::new("turn-address");
    let v4 = r#"case "$1" in -4) echo '"203.0.113.7"';; *) exit 1;; esac"#;
    let v6 = r#"case "$1" in -6) echo '"2001:db8::5"';; *) exit 1;; esac"#;
    let local = r#"echo "10.1.2.3 fd00::1""#;
    checks.check(
        "an IPv4 answer is used as given",
        ask(&lib, "public_address", v4, local, NONE) == "203.0.113.7",
        "",
    );
    // Bracketed because it goes into a URL, where a bare IPv6 literal's colons are
    // indistinguishable from the port separator.
    checks.check(
        "an IPv6 answer is bracketed",
        ask(&lib, "public_address", v6, local, NONE) == "[2001:db8::5]",
        "",
    );
    checks.check(
        "IPv4 is preferred when both answer",
        ask(
            &lib,
            "public_address",
            r#"echo '"203.0.113.7"'"#,
            local,
            NONE,
        ) == "203.0.113.7",
        "",
    );
    // A resolver that cannot answer still prints, and its diagnostic is not an address.
    checks.check(
        "a resolver diagnostic is not mistaken for an answer",
        ask(
            &lib,
            "public_address",
            r#"echo ";; connection timed out""#,
            local,
            NONE,
        ) == "10.1.2.3",
        "",
    );
    checks.check(
        "no resolver falls back to this container's address",
        ask(&lib, "public_address", NONE, local, NONE) == "10.1.2.3",
        "",
    );
    // Never empty: an empty external address makes coTURN advertise nothing at all.
    checks.check(
        "with nothing to go on, a routable address is still returned",
        ask(&lib, "public_address", NONE, NONE, NONE) == "127.0.0.1",
        "",
    );
    checks.check(
        "a hostname is resolved for coTURN, which binds addresses",
        ask(
            &lib,
            r#"resolved_address "turn.example.com""#,
            NONE,
            NONE,
            r#"echo "198.51.100.9 STREAM turn.example.com""#,
        ) == "198.51.100.9",
        "",
    );
    checks.check("an IPv6-only host resolves bracketed",
                 ask(&lib, r#"resolved_address "turn.example.com""#, NONE, NONE,
                     r#"case "$1" in ahostsv6) echo "2001:db8::9 STREAM turn.example.com";; *) exit 1;; esac"#) == "[2001:db8::9]", "");
    // public_address may have bracketed it already; getent takes the literal.
    checks.check(
        "an already-bracketed literal is unwrapped before lookup",
        ask(
            &lib,
            r#"resolved_address "[2001:db8::5]""#,
            NONE,
            NONE,
            r#"case "$1" in ahostsv6) echo "$2 STREAM $2";; *) exit 1;; esac"#,
        ) == "[2001:db8::5]",
        "",
    );

    // Whether the container has a TURN server of its own. Getting this wrong is silent either way:
    // a needless coTURN, or a WebRTC session with no relay when the one configured cannot be used.
    let lib = turn_choice();
    checks.check(
        "nothing configured runs the internal server",
        internal_turn(&lib, &[]),
        "",
    );
    checks.check(
        "a REST service is enough on its own",
        !internal_turn(
            &lib,
            &[("SELKIES_TURN_REST_URI", "https://turn.example.com/creds")],
        ),
        "",
    );
    checks.check(
        "host, port, and a password are enough",
        !internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_HOST", "turn.example.com"),
                ("SELKIES_TURN_PORT", "3478"),
                ("SELKIES_TURN_USERNAME", "u"),
                ("SELKIES_TURN_PASSWORD", "p"),
            ],
        ),
        "",
    );
    checks.check(
        "host, port, and a shared secret are enough",
        !internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_HOST", "turn.example.com"),
                ("SELKIES_TURN_PORT", "3478"),
                ("SELKIES_TURN_SHARED_SECRET", "s"),
            ],
        ),
        "",
    );
    checks.check(
        "a command that finds the host stands for it",
        !internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_HOST_COMMAND", "cat /etc/turn-host"),
                ("SELKIES_TURN_PORT", "3478"),
                ("SELKIES_TURN_SHARED_SECRET", "s"),
            ],
        ),
        "",
    );
    checks.check(
        "credentials without a host are not enough",
        internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_USERNAME", "u"),
                ("SELKIES_TURN_PASSWORD", "p"),
            ],
        ),
        "",
    );
    checks.check(
        "a host without a port is not enough",
        internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_HOST", "turn.example.com"),
                ("SELKIES_TURN_SHARED_SECRET", "s"),
            ],
        ),
        "",
    );
    checks.check(
        "a username without its password is not enough",
        internal_turn(
            &lib,
            &[
                ("SELKIES_TURN_HOST", "turn.example.com"),
                ("SELKIES_TURN_PORT", "3478"),
                ("SELKIES_TURN_USERNAME", "u"),
            ],
        ),
        "",
    );
    checks.finish("");
}

/// The host is printed once coTURN has been told to start and answers, and the address it was
/// started with stands for as long as the container runs.
#[test]
fn the_turn_server_is_started_with_the_address_that_is_handed_out() {
    let mut checks = Checks::new("turn-start");
    let work = scratch("turn-start");
    let bin = work.join("bin");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a port")
        .port()
        .to_string();
    let told = work.join("told");
    script(
        &bin.join("s6-svc"),
        &format!("#!/bin/sh\necho \"$@\" >> '{}'\n", told.display()),
    );
    // coTURN's stand-in, which takes a while to listen once told.
    let (when, at) = (told.clone(), format!("127.0.0.1:{port}"));
    let coturn = std::thread::spawn(move || {
        while !when.exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        std::net::TcpListener::bind(at).expect("coTURN's port")
    });
    script(
        &bin.join("dig"),
        "#!/bin/sh\n[ \"$1\" = -4 ] && echo '\"203.0.113.7\"'\n",
    );
    script(
        &bin.join("getent"),
        "#!/bin/sh\n[ \"$1\" = ahostsv4 ] && echo \"$2 STREAM $2\"\n",
    );
    let env = [
        ("PATH", path_with(&bin)),
        ("XDG_RUNTIME_DIR", work.display().to_string()),
        ("SELKIES_TURN_PORT", port),
    ];
    let unset = ["SELKIES_TURN_HOST", "TURN_EXTERNAL_IP"];
    let (out, err, ok) = bash(&turn_address(), &env, &unset);
    checks.check(
        "the public address is printed, and nothing else",
        ok && out == "203.0.113.7\n",
        format!("{out:?} {err}"),
    );
    let _listening = coturn.join().expect("coTURN's stand-in");
    let told = std::fs::read_to_string(&told).unwrap_or_default();
    checks.check(
        "coTURN is asked for until it listens",
        told.lines().count() > 2 && told.lines().all(|line| line == "-u /etc/service/coturn"),
        &told,
    );
    let written = std::fs::read_to_string(work.join("turn-address")).unwrap_or_default();
    checks.check(
        "coTURN is started with that address",
        written.contains("TURN_EXTERNAL_IP=203.0.113.7"),
        &written,
    );
    script(&bin.join("dig"), "#!/bin/sh\necho '\"198.51.100.1\"'\n");
    checks.check(
        "the address stands when WebRTC starts again",
        bash(&turn_address(), &env, &unset).0 == "203.0.113.7\n",
        "",
    );
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

#[test]
fn a_service_reads_back_every_value_the_container_was_given() {
    let mut checks = Checks::new("container-env");
    let work = scratch("container-env");
    let env_file = work.join("container-env");
    let text = entrypoint();
    let (_, rest) = text
        .split_once("# Persist the environment")
        .expect("the part that writes the environment");
    let (writes, _) = rest
        .split_once("# Derive the service set")
        .expect("its end");
    let file = work.join("write.sh");
    script(
        &file,
        &format!(
            "set -e\nENV_FILE='{0}'\n#{writes}\nenv -i PATH=\"$PATH\" bash -c \
             'set -e; . \"$1\"; printf \"%s\" \"$CERT\"' _ '{0}'\n",
            env_file.display()
        ),
    );
    for (what, name, value) in [
        (
            "a certificate",
            "CERT",
            "-----BEGIN-----\nMIIB+/=\n-----END-----",
        ),
        ("lines that name variables", "CERT", "{\nPATH=/nowhere\n}"),
        ("a name no shell takes", "app.kubernetes.io", "x"),
        ("a user's number", "UID", "1000"),
        ("the number a program runs as", "EUID", "1000"),
        ("the parent's number", "PPID", "1"),
        ("bash's own options", "BASHOPTS", "extglob"),
        ("the shell's own options", "SHELLOPTS", "braceexpand"),
    ] {
        let mut writer = Command::new("bash");
        writer
            .arg(&file)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env(name, value);
        let ran = run_within(&mut writer, Duration::from_secs(30)).expect("bash ran");
        let (out, err, ok) = (ran.stdout, ran.stderr, ran.status.success());
        let whole = if name == "CERT" { value } else { "" };
        checks.check(what, ok && out == whole, format!("{out:?} {err}"));
    }
    let _ = std::fs::remove_dir_all(&work);
    checks.finish("");
}

/// Processes of the group `pgid` that still run.
fn alive(pgid: u32) -> Vec<String> {
    let ran = Command::new("ps")
        .args(["-eo", "pgid=,stat=,args="])
        .output();
    let listed = String::from_utf8(ran.expect("ps").stdout).expect("text");
    let of_group = |line: &&str| {
        let mut words = line.split_whitespace();
        words.next() == Some(&pgid.to_string()) && !words.next().unwrap_or("Z").starts_with('Z')
    };
    listed.lines().filter(of_group).map(str::to_owned).collect()
}

#[test]
fn a_sound_service_that_ends_leaves_nothing_behind() {
    use std::os::unix::process::CommandExt;

    let mut res = Checks::new("sound-service-finish");
    for service in ["pipewire", "wireplumber", "pipewire-pulse"] {
        let dir = scratch(service);
        let told = dir.join("told");
        script(
            &dir.join("bin/s6-svc"),
            &format!("#!/bin/sh\necho \"$*\" >> '{}'\n", told.display()),
        );
        let finish = |pgid: &str| {
            let mut command = Command::new("bash");
            command
                .arg(repo().join(format!("addons/base/services/{service}/finish")))
                .args(["256", "15", service, pgid])
                .env("PATH", path_with(&dir.join("bin")));
            let begun = std::time::Instant::now();
            let ran = run_within(&mut command, Duration::from_secs(20));
            (ran.is_ok_and(|ran| ran.status.success()), begun.elapsed())
        };
        // A bus that ends when told to and a program that does not, as a stuck one.
        let mut leader = Command::new("bash")
            .args([
                "-c",
                "sleep 600 & bash -c 'trap \"\" TERM; echo up; while :; do sleep 1; done' & wait",
            ])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("a service");
        let pgid = leader.id();
        let mut up = [0; 3];
        let out = leader.stdout.as_mut().expect("its output");
        std::io::Read::read_exact(out, &mut up).expect("the program is up");
        leader.kill().expect("the leader ends");
        leader.wait().expect("it is over");
        let left = alive(pgid);
        res.check(
            &format!("{service}: its bus and its program outlive the leader"),
            left.len() >= 2,
            format!("{left:?}"),
        );
        let (well, took) = finish(&pgid.to_string());
        let left = alive(pgid);
        res.check(
            &format!("{service}: and end with the finish script"),
            well && left.is_empty(),
            format!("{left:?}"),
        );
        res.check(
            &format!("{service}: within the five seconds s6 gives it"),
            took < Duration::from_secs(5),
            format!("{took:?}"),
        );
        let told = std::fs::read_to_string(&told).unwrap_or_default();
        let due = if service == "pipewire" {
            "-t ../pipewire-pulse"
        } else {
            ""
        };
        res.check(
            &format!("{service}: only PipeWire takes its PulseAudio side with it"),
            told.trim() == due,
            &told,
        );
        let (well, _) = finish("");
        res.check(&format!("{service}: an s6 that names no group"), well, "");
    }
    res.finish("the sound services end what they started");
}
