/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What follows the server in the single-file executable: the release bundle as a ZIP archive,
//! and a footer, which says how long the archive is and names it by its SHA-256 digest.
//!
//! The executable starts with the bundle's server but for its run path. The archive's
//! [`SERVER`] entry is not that server again but [`Server`], what turns the one into the other,
//! so the archive's digest covers the server too.
//!
//! `cargo xtask executable` writes it and the server reads it ([`super::carried`]), each from
//! this one file.

/// The footer's last bytes.
const MAGIC: &[u8; 16] = b"selkies-bundle-1";
/// The footer's size: the digest, the archive's length, and [`MAGIC`].
pub const FOOTER_LEN: usize = 32 + 8 + MAGIC.len();

/// The archive's entry that holds [`Server`], and where the server it gives goes.
pub const SERVER: &str = "bin/selkies";

/// How the bundle's server differs from the one the executable starts with: in one run of
/// bytes, since removing the run path keeps the length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// The bundle's server's SHA-256 digest.
    pub digest: [u8; 32],
    /// Where the bytes that differ start.
    pub offset: u64,
    /// The bundle's server's bytes there.
    pub bytes: Vec<u8>,
}

impl Server {
    /// The difference as it is written.
    #[allow(
        dead_code,
        reason = "only the tool that writes it and the tests call it"
    )]
    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.digest[..], &self.offset.to_le_bytes(), &self.bytes].concat()
    }

    /// The difference `bytes` hold, if they hold one.
    #[allow(
        dead_code,
        reason = "the tool that writes it calls it in its tests alone"
    )]
    pub fn parse(bytes: &[u8]) -> Option<Server> {
        let (digest, rest) = bytes.split_first_chunk::<32>()?;
        let (offset, bytes) = rest.split_first_chunk::<8>()?;
        Some(Server {
            digest: *digest,
            offset: u64::from_le_bytes(*offset),
            bytes: bytes.to_vec(),
        })
    }

    /// Turn `server`, the one the executable starts with, into the bundle's; `None` where the
    /// bytes lie outside it. Its digest is the caller's to check.
    #[allow(
        dead_code,
        reason = "the tool that writes it calls it in its tests alone"
    )]
    pub fn apply(&self, server: &mut [u8]) -> Option<()> {
        let start = usize::try_from(self.offset).ok()?;
        let end = start.checked_add(self.bytes.len())?;
        server.get_mut(start..end)?.copy_from_slice(&self.bytes);
        Some(())
    }
}

/// The archive that ends an executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footer {
    /// The archive's SHA-256 digest.
    pub digest: [u8; 32],
    /// The archive's length in bytes; it ends where the footer starts.
    pub len: u64,
}

impl Footer {
    /// The footer as it is written.
    #[allow(
        dead_code,
        reason = "only the tool that writes it and the tests call it"
    )]
    pub fn to_bytes(self) -> Vec<u8> {
        [&self.digest[..], &self.len.to_le_bytes(), MAGIC].concat()
    }

    /// The footer `bytes` are, if they are one.
    #[allow(
        dead_code,
        reason = "the tool that writes it calls it in its tests alone"
    )]
    pub fn parse(bytes: &[u8; FOOTER_LEN]) -> Option<Footer> {
        let rest = bytes.strip_suffix(MAGIC)?;
        let (digest, len) = rest.split_at(32);
        Some(Footer {
            digest: digest.try_into().ok()?,
            len: u64::from_le_bytes(len.try_into().ok()?),
        })
    }
}
