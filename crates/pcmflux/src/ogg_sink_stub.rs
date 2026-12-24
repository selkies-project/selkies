/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Ogg Opus output sockets are Unix AF_UNIX listeners; on other platforms the shared
//! coder and push encoder keep the same interface, and binding a socket reports why it is
//! unavailable.

/// What `OpusHead` tells a decoder; `mapping` is `(streams, coupled, table)` for channel
/// mapping family 1, absent for family 0 (mono and stereo).
pub struct OpusHead {
    pub channels: u8,
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    pub mapping: Option<(u8, u8, Vec<u8>)>,
}

/// An unavailable Ogg Opus output stream.
pub struct OggSink;

impl OggSink {
    /// Refuse to bind a socket on a platform without Unix domain sockets.
    pub fn bind(_path: &str, head: &OpusHead) -> Result<Self, String> {
        let _ = (
            head.channels,
            head.pre_skip,
            head.input_sample_rate,
            head.mapping.as_ref(),
        );
        Err("Ogg Opus output sockets are only supported on Unix platforms".to_string())
    }

    /// No packets are written when no output stream exists.
    pub fn write_packet(&mut self, _packet: &[u8], _granule: u64) {}
}
