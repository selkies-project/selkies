/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A file of this device that the user picked, to send or to write.
//!
//! On a computer it is a path. A phone gives a program no paths of files that are not its own, but
//! the files themselves, open and with their names.

use std::fs::File;
use std::io::{self, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A file, or on a computer a folder, that the user picked.
#[derive(Clone, Debug)]
pub enum PickedFile {
    /// Where it is.
    At(PathBuf),
    /// One the system opened, or could not open.
    Open {
        /// Its name.
        name: String,
        /// It, where the system could open it.
        file: Option<Arc<File>>,
    },
    /// One to be made among the downloads, by its name, on a system that asks for no place.
    New(String),
}

impl PickedFile {
    /// What the user knows it by.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::At(path) => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                name.to_string_lossy().into_owned()
            }
            Self::Open { name, .. } | Self::New(name) => crate::keep::local_name(name),
        }
    }

    /// Where it is, where that is known.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::At(path) => Some(path),
            Self::Open { .. } | Self::New(_) => None,
        }
    }

    /// The file, to be read from its start.
    ///
    /// # Errors
    ///
    /// Where it cannot be opened, or could not when it was picked.
    pub fn open(&self) -> io::Result<File> {
        match self {
            Self::At(path) => File::open(path),
            Self::Open { file, .. } => {
                let mut file = held(file.as_deref())?.try_clone()?;
                file.rewind()?;
                Ok(file)
            }
            Self::New(_) => Err(io::ErrorKind::NotFound.into()),
        }
    }

    /// Writes the whole of the file, and returns where it is, or its name.
    ///
    /// # Errors
    ///
    /// Where it cannot be written.
    pub fn write(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        match self {
            Self::At(path) => {
                std::fs::write(path, bytes)?;
                crate::keep::mark_as_foreign(path);
                Ok(path.clone())
            }
            Self::Open { file, .. } => {
                io::Write::write_all(&mut held(file.as_deref())?, bytes)?;
                Ok(self.name().into())
            }
            Self::New(name) => crate::keep::keep(&crate::keep::downloads(), name, bytes),
        }
    }
}

/// The file the system opened.
fn held(file: Option<&File>) -> io::Result<&File> {
    file.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

impl From<PathBuf> for PickedFile {
    fn from(path: PathBuf) -> Self {
        Self::At(path)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    #[test]
    fn a_file_that_is_open_is_read_whole_each_time_and_written() {
        let at = std::env::temp_dir().join(format!("selkies-picked-{}", std::process::id()));
        std::fs::write(&at, b"one and two").expect("written");
        let mut options = File::options();
        let file = options.read(true).write(true).open(&at).expect("opened");
        let picked = PickedFile::Open {
            name: "../trip/a\u{202e}b.txt".to_owned(),
            file: Some(Arc::new(file)),
        };
        // Nobody finds it by a path any more.
        #[cfg(unix)]
        std::fs::remove_file(&at).expect("removed");
        for _ in 0..2 {
            let mut text = String::new();
            let mut file = picked.open().expect("open");
            file.read_to_string(&mut text).expect("read");
            assert_eq!(text, "one and two");
        }
        assert!(
            !picked.name().contains(['/', '\u{202e}']),
            "{}",
            picked.name()
        );
        let kept = picked.write(b"more").expect("written");
        assert_eq!(kept, PathBuf::from(picked.name()));
        let refused = PickedFile::Open {
            name: "a".to_owned(),
            file: None,
        };
        assert!(refused.open().is_err() && refused.write(b"b").is_err());
        #[cfg(not(unix))]
        std::fs::remove_file(&at).expect("removed");
    }

    #[test]
    fn a_new_file_takes_the_place_of_none() {
        let name = format!("new-{}.txt", std::process::id());
        let new = PickedFile::New(name);
        let kept = [b"one", b"two"].map(|text| new.write(text).expect("written"));
        assert_ne!(kept[0], kept[1]);
        assert_eq!(std::fs::read(&kept[0]).expect("read"), b"one");
        for path in kept {
            std::fs::remove_file(path).expect("removed");
        }
    }
}
