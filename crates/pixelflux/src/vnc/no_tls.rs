/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `tls` in a build without the `tls` feature: nothing is ever encrypted, and a setting that asks
//! for it is refused.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;

use super::handshake::Failure;
use super::transport::Heard;

/// Whether this build has TLS.
pub const AVAILABLE: bool = false;

const MISSING: &str = "this build's VNC client has no TLS";

/// Which certificate a server may show: none.
#[derive(Clone, Debug, Default)]
pub struct Trust;

impl Trust {
    pub fn new(pinned: &str) -> Result<Self, String> {
        if pinned.trim().is_empty() {
            Ok(Self)
        } else {
            Err(MISSING.to_string())
        }
    }

    pub fn demanded(&self) -> bool {
        false
    }
}

/// The plain bytes of a connection no build without TLS has.
pub enum Reading {}

impl Read for Reading {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        match *self {}
    }
}

/// The other half of such a connection.
#[derive(Clone)]
pub enum Writing {}

impl Write for Writing {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        match *self {}
    }

    fn flush(&mut self) -> io::Result<()> {
        match *self {}
    }
}

/// Refuse to encrypt the connection.
pub fn wrap(
    _from: BufReader<Heard>,
    _to: TcpStream,
    _host: &str,
    _trust: &Trust,
) -> Result<(BufReader<Reading>, Writing), Failure> {
    Err(Failure::Refused(MISSING.to_string()))
}
