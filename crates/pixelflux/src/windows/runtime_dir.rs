/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where files go on Windows that no caller placed: this user's own folder under the local
//! application data, which other accounts have no access to.

use std::io;
use std::path::{Path, PathBuf};

/// The folder, as text.
pub fn path() -> String {
    fallback().to_string_lossy().into_owned()
}

/// `%LOCALAPPDATA%\selkies`, else a folder of that name under the user's temporary one.
pub fn fallback() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .filter(|dir| !dir.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("selkies")
}

/// Make `dir` where it is missing.
///
/// # Errors
/// The folder cannot be made.
pub fn prepare(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}
