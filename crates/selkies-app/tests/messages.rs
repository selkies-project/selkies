/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Every message of a session, in both directions, and what this client does about it.
//!
//! What a client may say stands in the server's own table (`crates/selkies/src/input/authority.rs`).
//! What the server says is read off the page, which takes all of it (`web/selkies-web-core`). A
//! message that is new in either place fails here until this list says what the client does: it has
//! code for it, which is looked for, or a reason not to.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// What the client does about a message.
enum Arm {
    /// It says it, or takes it.
    Does,
    /// It says it by this piece of its code, which puts the verb together.
    Makes(&'static str),
    /// It has no need of it, and why.
    Needless(&'static str),
    /// It lacks what the message is for.
    Missing(&'static str),
}
use Arm::{Does, Makes, Missing, Needless};

const SAID: &[(&str, Arm)] = &[
    ("CLIENT_FRAME_ACK", Does),
    ("DECODE_PACE", Does),
    ("LOST_FRAME", Does),
    ("PAGE_HIDDEN", Does),
    ("PAGE_SHOWN", Does),
    (
        "REQUEST_CLIPBOARD",
        Needless("the server sends each copy of the session's as it is made, and one at the start"),
    ),
    ("REQUEST_KEYFRAME", Does),
    ("SETTINGS", Does),
    ("SET_NATIVE_CURSOR_RENDERING", Does),
    ("START_AUDIO", Does),
    ("START_VIDEO", Does),
    ("STOP_AUDIO", Does),
    ("STOP_VIDEO", Does),
    ("_arg_fps", Does),
    ("_crf", Does),
    (
        "_ebc",
        Needless("SETTINGS says whether pictures are among the copies"),
    ),
    ("_f", Does),
    (
        "_l",
        Needless("the server has the round trip from the frames' acknowledgments"),
    ),
    (
        "_pointer_echo",
        Missing("the server draws the pointer for a trackpad, a round trip late"),
    ),
    ("_rc", Does),
    ("_stats", Does),
    (
        "_stats_audio",
        Needless("a browser's own reports, for whoever studies its WebRTC"),
    ),
    (
        "_stats_video",
        Needless("a browser's own reports, for whoever studies its WebRTC"),
    ),
    ("ab", Does),
    ("apps", Does),
    ("cb", Does),
    ("cbd", Makes("{kind}d,{id}")),
    ("cbe", Makes("{kind}e,{id}")),
    ("cbs", Does),
    ("cmd", Does),
    ("co", Does),
    (
        "cr",
        Needless("the server sends each copy of the session's as it is made, and one at the start"),
    ),
    ("cw", Does),
    ("cwd", Makes("{kind}d,{id}")),
    ("cwe", Makes("{kind}e,{id}")),
    ("cws", Does),
    ("js", Does),
    ("kd", Does),
    ("kh", Does),
    ("kr", Does),
    ("ku", Does),
    ("m", Does),
    ("m2", Does),
    ("media", Does),
    ("p", Does),
    ("pn", Does),
    ("pong", Does),
    ("r", Does),
    ("s", Does),
    ("sf", Does),
    ("sfe", Does),
    ("tc", Does),
    ("vb", Does),
    ("vm", Does),
    (
        "vnc",
        Missing("the word that a machine's screen is away, and the button that asks for it again"),
    ),
    (
        "vp",
        Needless("a drag crosses the program's windows by their places on the desktop"),
    ),
    ("wm", Does),
];

const HEARD: &[(&str, Arm)] = &[
    ("AUDIO_DISABLED", Does),
    ("AUDIO_STARTED", Does),
    ("AUDIO_STOPPED", Does),
    ("AUTH_SUCCESS", Does),
    ("CAPTURE_DEMAND", Does),
    (
        "CC_RATE",
        Missing("a restarted server begins at the rate the line last held"),
    ),
    ("CONNECTION", Does),
    ("DISPLAY_CONFIG_UPDATE", Does),
    ("DISPLAY_OWNER", Does),
    (
        "DISPLAY_SWITCHED",
        Needless(
            "each display has a window and a connection of its own, which never goes to another",
        ),
    ),
    ("KILL", Does),
    ("MICROPHONE_DISABLED", Does),
    ("MK_ACCESS", Does),
    ("MODE", Needless("server_settings names the mode")),
    ("PAGE_VISIBILITY", Does),
    ("PIPELINE_RESETTING", Does),
    ("ROLE_UPDATE", Does),
    ("VIDEO_STARTED", Does),
    ("VIDEO_STOPPED", Does),
    ("WEBCAM_DISABLED", Missing("the camera")),
    ("WEBCAM_KEYFRAME", Missing("the camera")),
    ("clipboard", Does),
    ("clipboard_binary", Does),
    (
        "clipboard_copied",
        Needless("a copy that only comes again is told by what it says"),
    ),
    ("clipboard_data", Does),
    ("clipboard_finish", Does),
    ("clipboard_reply", Does),
    ("clipboard_secret", Does),
    ("clipboard_start", Does),
    ("cursor", Does),
    ("system", Does),
    // Objects, by their type
    ("clipboard_files", Does),
    ("display_settings", Does),
    ("file_dialog", Does),
    ("media_player", Does),
    ("pipeline_status", Needless("no server sends it")),
    ("print_document", Does),
    ("server_apps", Needless("no server sends it")),
    ("server_settings", Does),
    ("stream_info", Does),
    ("stream_resolution", Does),
    ("stream_stats", Does),
    // The system's actions
    ("apps_", Does),
    ("auth_success", Does),
    ("capture_demand", Does),
    ("caret", Does),
    ("command_error", Does),
    ("light", Missing("the color of a gamepad's light")),
    ("mk_access", Does),
    (
        "pointer",
        Missing("the answer to _pointer_echo, which is not asked for"),
    ),
    ("resolution", Does),
    ("role_update", Does),
    ("rumble", Does),
    ("video_declined", Does),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The client's code in `folder`, without its tests.
fn code(folder: &Path, into: &mut String) {
    for entry in fs::read_dir(folder).expect("a folder of the client's") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            code(&path, into);
        } else if path.extension().is_some_and(|kind| kind == "rs")
            && path.file_stem().is_some_and(|name| name != "tests")
        {
            let text = read(&path);
            into.push_str(text.split("#[cfg(test)]\nmod tests").next().unwrap_or(""));
        }
    }
}

/// The words that follow `mark` in `text`, up to what ends a verb.
fn after<'a>(text: &'a str, mark: &'a str) -> impl Iterator<Item = &'a str> {
    text.split(mark).skip(1).map(|rest| {
        let end = rest.find([' ', ',', '\'', '"']).unwrap_or(rest.len());
        &rest[..end]
    })
}

/// Whether `code` has a string that is `word`, or begins with it as a verb.
fn says(code: &str, word: &str) -> bool {
    let quoted = format!("\"{word}");
    code.match_indices(&quoted).any(|(at, _)| {
        let next = code[at + quoted.len()..].chars().next();
        word.ends_with('_') || matches!(next, Some(' ' | ',' | '"'))
    })
}

fn compare(whose: &str, there: &BTreeSet<&str>, listed: &[(&str, Arm)], code: &str) {
    let names: BTreeSet<&str> = listed.iter().map(|(name, _)| *name).collect();
    assert_eq!(names.len(), listed.len(), "{whose}: one is listed twice");
    let new: Vec<_> = there.difference(&names).collect();
    assert!(
        new.is_empty(),
        "{whose}: say what the client does about {new:?}"
    );
    let gone: Vec<_> = names.difference(there).collect();
    assert!(gone.is_empty(), "{whose}: there is no {gone:?} any more");
    for (name, arm) in listed {
        match arm {
            Does => assert!(
                says(code, name),
                "{whose}: the client has no code for {name}"
            ),
            Makes(how) => assert!(
                code.contains(how),
                "{whose}: the client has no code for {name}"
            ),
            Needless(why) | Missing(why) => {
                assert!(
                    !why.is_empty() && !says(code, name),
                    "{whose}: the client has code for {name}"
                );
            }
        }
    }
}

#[test]
fn every_message_has_an_arm_or_a_reason() {
    let mut client = String::new();
    for name in ["selkies-app", "selkies-client-core"] {
        code(&root().join("crates").join(name).join("src"), &mut client);
    }

    let table = read(&root().join("crates/selkies/src/input/authority.rs"));
    let table = table.split("#[cfg(test)]").next().unwrap_or("");
    let verbs = ["    verb(\"", "    drives(\"", "    noise(\""];
    let verbs = verbs.iter().flat_map(|mark| after(table, mark)).collect();
    compare("what a client says", &verbs, SAID, &client);

    let core = root().join("web/selkies-web-core");
    let sockets = read(&core.join("selkies-ws-core.ts"));
    let rtc = read(&core.join("selkies-wr-core.ts"));
    let mut words: BTreeSet<&str> = ["event.data === '", "event.data.startsWith('"]
        .iter()
        .flat_map(|mark| after(&sockets, mark))
        .collect();
    let types = after_all(&sockets, "SERVER_MESSAGE_TYPES: readonly string[] = [", ']');
    words.extend(types.split('\'').skip(1).step_by(2));
    for page in [&sockets, &rtc] {
        words.extend(after(page, "ction.startsWith('"));
    }
    // What tells a text from bytes, and an object from a word
    words.retain(|word| !matches!(*word, "string" | "{"));
    compare("what the server says", &words, HEARD, &client);
}

/// What stands between `mark` and the next `end`.
fn after_all<'a>(text: &'a str, mark: &str, end: char) -> &'a str {
    let rest = text.split(mark).nth(1).expect("the page's list of types");
    rest.split(end).next().unwrap_or("")
}
