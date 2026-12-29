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

/// The folder the server keeps its state in: the one `SELKIES_DATA_DIR` names, or
/// `%LOCALAPPDATA%\Selkies`, else a folder of that name under the user's temporary one.
pub fn fallback() -> PathBuf {
    let folder = |name: &str| std::env::var_os(name).filter(|dir| !dir.is_empty());
    if let Some(named) = folder("SELKIES_DATA_DIR") {
        return PathBuf::from(named);
    }
    folder("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("Selkies")
}

/// Make `dir` where it is missing.
///
/// # Errors
/// The folder cannot be made.
pub fn prepare(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}
