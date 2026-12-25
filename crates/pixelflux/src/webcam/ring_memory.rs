/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The ring's memory where no peer maps it: this process's own, which no file is behind.

use std::io;

use memmap2::MmapMut;

/// Nothing beside the mapping.
pub(super) struct Store;

impl Store {
    /// `total` zeroed bytes, mapped for this writer.
    pub(super) fn new(total: usize) -> io::Result<(Self, MmapMut)> {
        MmapMut::map_anon(total).map(|map| (Self, map))
    }
}

/// The page a mapping is a multiple of.
pub(super) fn page_size() -> usize {
    4096
}
