/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The wire codecs of a USB device shared over a Selkies session.
//!
//! `tunnel` frames the messages of one USB tunnel over a WebSocket or a
//! WebRTC data channel, one complete message per frame, its flow kept honest
//! by credit. `usbip` carries the USB/IP messages the device side of a
//! tunnel speaks: the device-list and import commands before any transfer,
//! and the URB request and return headers a transfer rides on. Both are
//! pure codecs, bytes in and typed values out and back, and the one
//! [`CodecError`] says why either refused bytes. Nothing here opens a device,
//! a socket, or a usbip server, and nothing claims one works: the crate a
//! later increment builds on these codecs owns the device and its transport.

pub mod tunnel;
pub mod usbip;

use std::fmt;

/// Why bytes a peer sent were refused, or a frame could not be built, in one
/// error both codecs raise.
///
/// Every variant names what it refused in `what`, so a refused message says
/// itself in a log line. Where the variant has no value to show, `what` is
/// the whole phrase; where it has one, `what` is the field's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// `what` ends `have` bytes short of the `needed` its own fields declare.
    Short {
        what: &'static str,
        needed: usize,
        have: usize,
    },
    /// `what` carries `extra` bytes past its last field.
    Trailing { what: &'static str, extra: usize },
    /// `what` must be exactly `expected` bytes and is `have`.
    Length {
        what: &'static str,
        expected: usize,
        have: usize,
    },
    /// A field `what` the protocol fixes at zero carries `value`.
    Reserved { what: &'static str, value: i64 },
    /// `what` of `value` names nothing the protocol defines.
    Unknown { what: &'static str, value: i64 },
    /// `what` of `value` is outside the range this codec takes.
    OutOfRange { what: &'static str, value: i64 },
    /// A string field is not one the protocol allows; `what` says which way.
    BadString { what: &'static str },
    /// The parts of `what` contradict one another.
    Incoherent { what: &'static str },
    /// `what` is well formed and this codec does not carry it.
    Unsupported { what: &'static str },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Short { what, needed, have } => {
                write!(f, "{what} needs {needed} bytes and got {have}")
            }
            CodecError::Trailing { what, extra } => {
                write!(f, "{what} carries {extra} bytes past its last field")
            }
            CodecError::Length {
                what,
                expected,
                have,
            } => {
                write!(f, "{what} must be {expected} bytes and is {have}")
            }
            CodecError::Reserved { what, value } => {
                write!(f, "{what} is {value}, not the zero the protocol fixes")
            }
            CodecError::Unknown { what, value } => {
                write!(f, "{what} {value} names nothing defined")
            }
            CodecError::OutOfRange { what, value } => write!(f, "{what} {value} is out of range"),
            CodecError::BadString { what } => write!(f, "{what}"),
            CodecError::Incoherent { what } => write!(f, "{what}"),
            CodecError::Unsupported { what } => write!(f, "{what} is not carried by this codec"),
        }
    }
}

impl std::error::Error for CodecError {}

/// A size the errors report, in the `i64` they carry. A `usize` wider than
/// `i64` saturates, which no length the codecs take reaches.
pub(crate) fn reported(size: usize) -> i64 {
    i64::try_from(size).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(
            CodecError::Short {
                what: "a tunnel frame",
                needed: 16,
                have: 9,
            }
            .to_string(),
            "a tunnel frame needs 16 bytes and got 9"
        );
        assert_eq!(
            CodecError::OutOfRange {
                what: "the tunnel id",
                value: 0,
            }
            .to_string(),
            "the tunnel id 0 is out of range"
        );
        assert_eq!(
            CodecError::BadString {
                what: "a busid that is not NUL-terminated and zero-padded",
            }
            .to_string(),
            "a busid that is not NUL-terminated and zero-padded"
        );
        assert_eq!(
            CodecError::Unsupported {
                what: "an isochronous CMD_SUBMIT",
            }
            .to_string(),
            "an isochronous CMD_SUBMIT is not carried by this codec"
        );
    }
}
