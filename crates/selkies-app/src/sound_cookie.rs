/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The cookie a program shows a PulseAudio server, or PipeWire in its place.
//!
//! A server on the same machine knows its user without one, but refuses whoever shows none at all.
//! The system's own library makes the file where it is missing, and the one the sound is played
//! with does not: in a new home, or a container's, no server would be reached.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

/// The length every server insists on.
const LENGTH: usize = 256;

/// Makes the user's cookie where there is a server and no cookie.
pub fn provide() {
    if !cpal::available_hosts().contains(&cpal::HostId::PulseAudio) {
        return;
    }
    let named = std::env::var_os("PULSE_COOKIE").map(PathBuf::from);
    if let Some(home) = dirs::home_dir()
        && let Err(err) = provide_in(&home, named.as_deref())
    {
        log::debug!(target: "audio", "no cookie for the sound server is made: {err}");
    }
}

/// Looks where the library does: at the file that is `named`, then in `home`.
fn provide_in(home: &Path, named: Option<&Path>) -> std::io::Result<()> {
    let folder = home.join(".config/pulse");
    let usual = folder.join("cookie");
    if named.is_some_and(Path::exists) || usual.exists() || home.join(".pulse-cookie").exists() {
        return Ok(());
    }
    let mut cookie = [0; LENGTH];
    aws_lc_rs::rand::fill(&mut cookie).map_err(std::io::Error::other)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)?;
    let mut file = OpenOptions::new();
    file.write(true).create_new(true).mode(0o600);
    file.open(usual)?.write_all(&cookie)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn a_cookie_is_made_once_and_only_where_there_is_none() {
        let home =
            std::env::temp_dir().join(format!("selkies-sound-cookie-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let usual = home.join(".config/pulse/cookie");
        let named = home.join("named");
        fs::write(&named, "theirs").unwrap();
        provide_in(&home, Some(&named)).unwrap();
        assert!(!usual.exists(), "the one that is named is there");

        provide_in(&home, Some(&home.join("gone"))).unwrap();
        let made = fs::read(&usual).unwrap();
        assert_eq!(made.len(), LENGTH);
        let mode = fs::metadata(&usual).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        provide_in(&home, None).unwrap();
        assert_eq!(fs::read(&usual).unwrap(), made);
        fs::remove_dir_all(home).unwrap();
    }
}
