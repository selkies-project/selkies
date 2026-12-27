// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What the client's D-Bus connection makes of a message whose header has more than zbus 5 knows
//! (RUSTSEC-2026-0724). The published crate refuses such a message and reads no further, so that
//! any program on the bus could end the connection; the one under `vendor/zbus` ignores what it
//! does not know, as the D-Bus specification asks.
#![cfg(target_os = "linux")]

use zbus::Message;
use zbus::message::Flags;
use zbus::zvariant::LE;
use zbus::zvariant::serialized::{Context, Data};

/// The field that names the interface `a.b`, without the padding a field after it would need.
const INTERFACE: [u8; 12] = [2, 1, b's', 0, 3, 0, 0, 0, b'a', b'.', b'b', 0];

/// A little-endian method call to `/` of member `m`, with `flags`, and with `fields` as the bytes
/// of the last fields of its header.
fn received(flags: u8, fields: &[u8]) -> zbus::Result<Message> {
    let mut all = vec![1, 1, b'o', 0, 1, 0, 0, 0, b'/', 0, 0, 0, 0, 0, 0, 0];
    all.extend([3, 1, b's', 0, 1, 0, 0, 0, b'm', 0, 0, 0, 0, 0, 0, 0]);
    all.extend(fields);

    let mut bytes = vec![b'l', 1, flags, 1, 0, 0, 0, 0, 1, 0, 0, 0];
    bytes.extend(u32::try_from(all.len()).unwrap().to_le_bytes());
    bytes.extend(all);
    bytes.resize(bytes.len().next_multiple_of(8), 0);

    // SAFETY: the bytes are read as those of any peer are, and an error where they are no message.
    unsafe { Message::from_bytes(Data::new(bytes, Context::new_dbus(LE, 0))) }
}

#[test]
fn an_unknown_header_field_is_ignored_whatever_it_holds() {
    let unknown: [&[u8]; 6] = [
        // A string
        &[10, 1, b's', 0, 1, 0, 0, 0, b'x', 0, 0, 0, 0, 0, 0, 0],
        // A byte
        &[200, 1, b'y', 0, 7, 0, 0, 0],
        // The handle of a file descriptor the message did not bring
        &[255, 1, b'h', 0, 3, 0, 0, 0],
        // Two structures of such a handle and a byte
        &[
            10, 5, b'a', b'(', b'h', b'y', b')', 0, 13, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0,
            0, 2, 0, 0, 0, 6, 0, 0, 0,
        ],
        // A dictionary with such a handle in a variant
        &[
            10, 5, b'a', b'{', b's', b'v', b'}', 0, 16, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'k', 0,
            1, b'h', 0, 0, 0, 0, 9, 0, 0, 0,
        ],
        // No 64-bit integers
        &[10, 2, b'a', b'x', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ];
    for field in unknown {
        let message = received(0, &[field, &INTERFACE].concat())
            .unwrap_or_else(|error| panic!("{field:?}: {error}"));
        let header = message.header();
        assert_eq!(header.member().unwrap(), "m", "{field:?}");
        assert_eq!(header.interface().unwrap(), "a.b", "{field:?}");
    }
}

#[test]
fn a_header_field_of_code_0_is_an_error() {
    let field = [0, 1, b'y', 0, 7, 0, 0, 0];
    assert!(received(0, &[&field[..], &INTERFACE].concat()).is_err());
}

#[test]
fn an_unknown_flag_is_ignored() {
    let message = received(0x81, &INTERFACE).unwrap();
    assert_eq!(message.primary_header().flags(), Flags::NoReplyExpected);
}
