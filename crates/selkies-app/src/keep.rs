/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Files the client puts on this device: what is downloaded from a session, and the diagnostics.
//!
//! The names come from a server, so only their last part is used, without what a file system or a
//! shell could take for something else, and nothing that is there is overwritten.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

/// The longest name a file is given, in bytes.
const LONGEST_NAME: usize = 200;

/// The folder downloads go in.
pub fn downloads() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

/// The name a file from a server is given here.
pub fn local_name(remote: &str) -> String {
    let last = remote.rsplit(['/', '\\']).next().unwrap_or_default();
    let kept: String = last
        .chars()
        .map(|c| {
            let odd = c.is_control()
                || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if odd { '_' } else { c }
        })
        .collect();
    let kept = kept.trim().trim_matches('.');
    let end = (0..=kept.len().min(LONGEST_NAME))
        .rev()
        .find(|&at| kept.is_char_boundary(at))
        .unwrap_or(0);
    // Windows drops these from the end of a name, which would then be another one.
    let kept = kept[..end].trim_end_matches(['.', ' ']);
    if kept.is_empty() {
        "download".to_owned()
    } else if is_device(kept) {
        format!("_{kept}")
    } else {
        kept.to_owned()
    }
}

/// Whether Windows takes a name for a device, whatever ending it has.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let mut port = stem.chars();
    let numbered = matches!(
        port.by_ref().take(3).collect::<String>().as_str(),
        "COM" | "LPT"
    ) && matches!(
        port.next(),
        Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
    ) && port.next().is_none();
    numbered
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
}

/// Marks a file as one that came from elsewhere, as a browser does, so that Windows asks before it
/// runs. On a file system that cannot hold the mark, the file is kept without it.
pub fn mark_as_foreign(path: &Path) {
    if cfg!(windows) {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
}

/// Opens a new file called `name` in `folder`, numbered where that name is taken.
fn open_new(folder: &Path, name: &str) -> io::Result<(File, PathBuf)> {
    let (stem, dot, end) = match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], ".", &name[at + 1..]),
        _ => (name, "", ""),
    };
    for n in 0..1_000 {
        let path = folder.join(if n == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({n}){dot}{end}")
        });
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            opened => return opened.map(|file| (file, path)),
        }
    }
    Err(io::Error::from(ErrorKind::AlreadyExists))
}

/// Writes what the server calls `remote` into `folder`, and returns where it is.
pub fn keep(folder: &Path, remote: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let (mut file, path) = open_new(folder, &local_name(remote))?;
    file.write_all(bytes)?;
    drop(file);
    mark_as_foreign(&path);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_name_stays_in_the_folder_and_shows_what_it_is() {
        assert_eq!(local_name("../../.bashrc"), "bashrc");
        assert_eq!(local_name("a\\..\\report.pdf"), "report.pdf");
        assert_eq!(local_name("gpj\u{202e}.exe\n"), "gpj_.exe_");
        assert_eq!(local_name("docs/"), "download");
        assert_eq!(local_name("setup.exe. . "), "setup.exe");
        assert_eq!(
            local_name(&format!("{}. x", "a".repeat(199))),
            "a".repeat(199)
        );
        for device in [
            "con",
            "NUL.txt",
            "Aux.tar.gz",
            "com1",
            "LPT9.log",
            "COM\u{b9}",
            "nul .txt",
        ] {
            assert_eq!(local_name(device), format!("_{device}"));
        }
        for name in ["console.log", "com10", "company", "null"] {
            assert_eq!(local_name(name), name);
        }
        assert_eq!(local_name(&"한".repeat(300)).len(), 198);
    }

    #[test]
    fn nothing_that_is_there_is_overwritten() {
        let folder = std::env::temp_dir().join(format!("selkies-keep-{}", std::process::id()));
        let first = keep(&folder, "x/notes.txt", b"one").expect("written");
        let second = keep(&folder, "y/notes.txt", b"two").expect("written");
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("notes (1).txt")
        );
        assert_eq!(std::fs::read(&first).expect("read"), b"one");
        std::fs::remove_dir_all(&folder).expect("removed");
    }
}
