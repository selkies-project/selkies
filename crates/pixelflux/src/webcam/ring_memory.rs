/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The ring's memory where no peer maps it: a file in the temporary directory.

use std::io;

use memmap2::MmapMut;

/// The file behind the mapping.
pub(super) struct Store(std::fs::File);

impl Store {
    /// `total` zeroed bytes, mapped for this writer.
    pub(super) fn new(total: usize) -> io::Result<(Self, MmapMut)> {
        let path = std::env::temp_dir().join(format!(
            "selkies-webcam-ring-{}-{total:x}",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&path)?;
        file.set_len(total as u64)?;
        let map = unsafe { MmapMut::map_mut(&file)? };
        Ok((Self(file), map))
    }
}

/// The page a mapping is a multiple of.
pub(super) fn page_size() -> usize {
    4096
}
