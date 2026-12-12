/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `cargo xtask executable <bundle.tar.gz> <selkies> <out-dir>`: a release bundle as one file
//! that runs on its own, `selkies-<version>-<arch>`, or `selkies-<version>-<arch>-musl`.
//!
//! It is `<selkies>`, the bundle's server without its run path, then the bundle as a ZIP archive
//! and its footer ([`payload`]), which the server unpacks and becomes. The archive holds the
//! wheel's files, with the same modes and links ([`crate::wheel`]), in path order and at one
//! fixed time, so one bundle always gives the same executable; the bundle's server is there as
//! its difference from `<selkies>` alone.

use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::Scratch;
use crate::wheel::{Bundle, bundle_files, parse_name, stored_mode};

#[path = "../../selkies/src/commands/payload.rs"]
mod payload;

use payload::{Footer, SERVER, Server};

const USAGE: &str = "usage: cargo xtask executable <bundle.tar.gz> <selkies> <out-dir>";
/// The most that removing a run path changes: its entries and its text, next to each other.
const MOST_CHANGED: usize = 64 * 1024;

/// Build the executable the arguments name and print its path.
pub fn run(args: &[String]) -> Result<bool, String> {
    let [bundle, server, out] = args else {
        return Err(USAGE.into());
    };
    let path = build(Path::new(bundle), Path::new(server), Path::new(out))?;
    println!("{}", path.display());
    Ok(true)
}

/// The executable's file name for the bundle `parsed` describes.
fn file_name(parsed: &Bundle) -> String {
    let musl = if parsed.libc == "musl" { "-musl" } else { "" };
    format!("selkies-{}-{}{musl}", parsed.version, parsed.arch)
}

/// How `bundled` differs from `server`, the one the executable starts with.
fn difference(bundled: &[u8], server: &[u8]) -> Result<Server, String> {
    if bundled.len() != server.len() {
        return Err(format!(
            "the server is {} bytes long and the bundle's {}",
            server.len(),
            bundled.len()
        ));
    }
    let differs = |at: &usize| bundled[*at] != server[*at];
    let start = (0..server.len()).find(differs).unwrap_or(0);
    let end = (start..server.len())
        .rfind(differs)
        .map_or(start, |at| at + 1);
    if end - start > MOST_CHANGED {
        return Err(format!(
            "the server differs from the bundle's over {} bytes, more than its run path",
            end - start
        ));
    }
    Ok(Server {
        digest: Sha256::digest(bundled).into(),
        offset: start as u64,
        bytes: bundled[start..end].to_vec(),
    })
}

/// The files under `tree` as a ZIP archive, its server as its difference from `server`.
fn archive(tree: &Path, server: &[u8]) -> Result<Vec<u8>, String> {
    let files = bundle_files(tree)?;
    if !files.iter().any(|(path, _)| path == SERVER) {
        return Err(format!("no {SERVER} in the bundle"));
    }
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, source) in &files {
        let mode = fs::metadata(source)
            .map_err(|e| format!("{path}: {e}"))?
            .permissions()
            .mode();
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9))
            .last_modified_time(
                DateTime::from_date_and_time(2020, 1, 1, 0, 0, 0).expect("a valid date"),
            )
            .unix_permissions(stored_mode(mode));
        zip.start_file(path, options)
            .map_err(|e| format!("{path}: {e}"))?;
        let mut data = fs::read(source).map_err(|e| format!("{path}: {e}"))?;
        if path == SERVER {
            data = difference(&data, server)?.to_bytes();
        }
        zip.write_all(&data).map_err(|e| format!("{path}: {e}"))?;
    }
    let zip = zip.finish().map_err(|e| format!("the archive: {e}"))?;
    Ok(zip.into_inner())
}

/// Write the executable of `bundle` around `server` into `out`, with the mode the bundle's own
/// server is stored with, and return its path.
fn build(bundle: &Path, server: &Path, out: &Path) -> Result<PathBuf, String> {
    let name = bundle
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{}: not a bundle", bundle.display()))?;
    let parsed = parse_name(name)?;
    let scratch = Scratch::new("selkies-executable")?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(bundle)
        .arg("-C")
        .arg(&scratch.0)
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if !status.success() {
        return Err(format!("{name}: tar could not unpack it"));
    }
    let tree = scratch.0.join(&parsed.name);
    let mode = fs::metadata(tree.join(SERVER))
        .map_err(|_| format!("no {SERVER} in the bundle"))?
        .permissions()
        .mode();
    let server = fs::read(server).map_err(|e| format!("{}: {e}", server.display()))?;
    let archive = archive(&tree, &server)?;
    let footer = Footer {
        digest: Sha256::digest(&archive).into(),
        len: archive.len() as u64,
    };

    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let path = out.join(file_name(&parsed));
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = File::create(&path).map_err(failed)?;
    for part in [&server, &archive, &footer.to_bytes()] {
        file.write_all(part).map_err(failed)?;
    }
    file.set_permissions(fs::Permissions::from_mode(stored_mode(mode)))
        .map_err(failed)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use zip::ZipArchive;

    use super::payload::FOOTER_LEN;
    use super::*;

    #[test]
    fn only_a_run_paths_worth_of_change_is_a_difference() {
        let bundled = b"one run path two".to_vec();
        let mut server = b"one          two".to_vec();
        let found = difference(&bundled, &server).unwrap();
        assert_eq!((found.offset, &found.bytes[..]), (4, &b"run path"[..]));
        assert_eq!(Server::parse(&found.to_bytes()), Some(found.clone()));
        found.apply(&mut server).unwrap();
        assert_eq!(server, bundled);
        assert!(found.apply(&mut server[..8]).is_none());
        assert_eq!(difference(&bundled, &bundled).unwrap().bytes, b"");
        assert!(difference(&bundled, b"shorter").is_err());
        let long = MOST_CHANGED + 1;
        assert!(difference(&vec![0; long], &vec![1; long]).is_err());
    }

    #[test]
    fn the_executable_is_the_given_server_and_the_bundle() {
        let scratch = Scratch::new("selkies-executable-test").unwrap();
        let name = "selkies-2.3.0-x86_64-linux-musl";
        let tree = scratch.0.join(name);
        for (path, data, mode) in [
            ("bin/selkies", "the server with a run path", 0o755),
            ("bin/selkies-desktop", "shell", 0o755),
            ("lib/selkies/libx.so.1", "library", 0o444),
        ] {
            let path = tree.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
        let bundle = scratch.0.join(format!("{name}.tar.gz"));
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&bundle)
            .arg("-C")
            .arg(&scratch.0)
            .arg(name)
            .status()
            .unwrap();
        assert!(status.success());
        let server = scratch.0.join("server");
        fs::write(&server, "the server                ").unwrap();

        let out = scratch.0.join("out");
        let path = build(&bundle, &server, &out).unwrap();
        assert_eq!(path, out.join("selkies-2.3.0-x86_64-musl"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let data = fs::read(&path).unwrap();
        build(&bundle, &server, &out).unwrap();
        assert_eq!(data, fs::read(&path).unwrap(), "a second build differs");

        let (rest, footer) = data.split_last_chunk::<FOOTER_LEN>().unwrap();
        let footer = Footer::parse(footer).unwrap();
        let (program, archive) = rest.split_at(rest.len() - footer.len as usize);
        assert_eq!(program, fs::read(&server).unwrap());
        assert_eq!(footer.digest, <[u8; 32]>::from(Sha256::digest(archive)));
        let mut zip = ZipArchive::new(Cursor::new(archive)).unwrap();
        let mut found = Vec::new();
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index).unwrap();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            if entry.name().unwrap() == SERVER {
                let mut server = program.to_vec();
                let difference = Server::parse(&data).unwrap();
                difference.apply(&mut server).unwrap();
                assert_eq!(difference.digest, <[u8; 32]>::from(Sha256::digest(&server)));
                data = server;
            }
            let text = String::from_utf8(data).unwrap();
            found.push((
                entry.name().unwrap().to_string(),
                text,
                entry.unix_mode().unwrap() & 0o777,
            ));
        }
        assert_eq!(
            found,
            [
                (
                    SERVER.to_string(),
                    "the server with a run path".to_string(),
                    0o755
                ),
                (
                    "bin/selkies-desktop".to_string(),
                    "shell".to_string(),
                    0o755
                ),
                (
                    "lib/selkies/libx.so.1".to_string(),
                    "library".to_string(),
                    0o644
                ),
            ]
        );
    }
}
