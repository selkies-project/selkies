/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server and the library say to each other.
//!
//! The camera carries five attributes, by which the library finds the server: [`VERSION_KEY`],
//! [`PIPE_KEY`], [`OWNER_KEY`], [`SECRET_KEY`], and [`SIZE_KEY`].
//!
//! The library speaks first and once, with the [secret](SECRET_KEY). Whoever is on the machine can
//! list the names of its pipes and make a camera of this class, and then it is the service that
//! connects for them; so a name alone gets no picture, and only the camera of the server's own
//! making knows the secret. From then on the server sends: each message of the pipe is one picture,
//! a header of [`HEADER`] bytes and the picture as NV12.
//!
//! | Bytes | |
//! | --- | --- |
//! | 0..4 | [`MAGIC`] |
//! | 4..8 | [`VERSION`] |
//! | 8..16 | width, height |
//! | 16..20 | the bytes of the picture |
//! | 20..24 | zero |
//! | 24..32 | the picture's number |

use crate::picture::Size;

/// The version of the attributes and the messages. A library of another one shows black.
pub const VERSION: u32 = 1;
/// What a message begins with: `SKCM`.
pub const MAGIC: u32 = u32::from_le_bytes(*b"SKCM");
/// The bytes in front of a picture.
pub const HEADER: usize = 32;

/// The attribute with [`VERSION`], a number.
pub const VERSION_KEY: u128 = 0x9445a380_0615_4a27_a4ad_db4603422001;
/// The attribute with the pipe's name, as [`pipe_path`] takes it.
pub const PIPE_KEY: u128 = 0x9445a380_0615_4a27_a4ad_db4603422002;
/// The attribute with the SID of the account that serves the pipe.
pub const OWNER_KEY: u128 = 0x9445a380_0615_4a27_a4ad_db4603422003;
/// The attribute with the size: the width in the upper half of a 64-bit number.
pub const SIZE_KEY: u128 = 0x9445a380_0615_4a27_a4ad_db4603422004;

/// The attribute with what the library has to say to be sent a picture, [`SECRET`] digits.
pub const SECRET_KEY: u128 = 0x9445a380_0615_4a27_a4ad_db4603422005;

/// The characters of a pipe's name.
pub const NAME: usize = 32;
/// The characters of the secret.
pub const SECRET: usize = 64;
/// The pipes of one server, numbered from 0: each has one client, and Windows may run a second
/// source of a camera before it has let go of the first.
pub const PIPES: usize = 4;

/// Whether `text` is `length` lower-case hexadecimal digits.
fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The path of pipe `number` of `name`, which is [`NAME`] lower-case hexadecimal digits and nothing
/// else: a name from elsewhere can lead to no file, no other pipe, and no other machine.
pub fn pipe_path(name: &str, number: usize) -> Option<String> {
    (is_hex(name, NAME) && number < PIPES)
        .then(|| format!(r"\\.\pipe\selkies-camera-{name}-{number}"))
}

/// Whether `text` has the form of a [secret](SECRET_KEY).
pub fn is_secret(text: &str) -> bool {
    is_hex(text, SECRET)
}

/// Whether `said` is `secret`, in a time that does not tell how much of it is right.
pub fn knows(said: &[u8], secret: &str) -> bool {
    let differs = |(a, b): (&u8, u8)| a ^ b;
    said.len() == secret.len()
        && said
            .iter()
            .zip(secret.bytes())
            .map(differs)
            .fold(0, |a, b| a | b)
            == 0
}

/// Whether `text` has the form of an account's SID.
pub fn is_sid(text: &str) -> bool {
    text.len() <= 184
        && text.strip_prefix("S-1-").is_some_and(|rest| {
            rest.split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// `size` as [`SIZE_KEY`] has it.
pub fn pack(size: Size) -> u64 {
    u64::from(size.width()) << 32 | u64::from(size.height())
}

/// The size in [`SIZE_KEY`]'s value.
pub fn unpack(value: u64) -> Option<Size> {
    Size::new((value >> 32) as u32, value as u32)
}

/// Write the header of picture `number` of `size` into the first [`HEADER`] bytes of `message`.
///
/// # Panics
/// `message` is shorter than that.
pub fn write_header(message: &mut [u8], size: Size, number: u64) {
    let words = [
        MAGIC,
        VERSION,
        size.width(),
        size.height(),
        size.bytes() as u32,
        0,
    ];
    for (to, word) in message[..24].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    message[24..HEADER].copy_from_slice(&number.to_le_bytes());
}

/// The picture in `message`, where it is one of `size` and exactly as long as it has to be.
pub fn read(message: &[u8], size: Size) -> Option<&[u8]> {
    let (header, picture) = message.split_at_checked(HEADER)?;
    let mut expected = [0; HEADER];
    write_header(&mut expected, size, 0);
    (header[..24] == expected[..24] && picture.len() == size.bytes()).then_some(picture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_leads_to_our_pipes_alone() {
        let name = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            pipe_path(name, 3).unwrap(),
            r"\\.\pipe\selkies-camera-0123456789abcdef0123456789abcdef-3"
        );
        assert_eq!(pipe_path(name, PIPES), None);
        for name in [
            "",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            r"..\..\..\..\server\pipe\aaaaaaaaa",
            "0123456789abcdef0123456789abcde\0",
        ] {
            assert_eq!(pipe_path(name, 0), None, "{name:?}");
        }
    }

    #[test]
    fn a_secret_is_known_whole_or_not_at_all() {
        let secret = "5a".repeat(SECRET / 2);
        assert!(is_secret(&secret) && !is_secret(&secret[1..]) && !is_secret(&"Z".repeat(SECRET)));
        assert!(knows(secret.as_bytes(), &secret));
        for wrong in ["", "5a", &"5a".repeat(33), &format!("{}b", &secret[..63])] {
            assert!(!knows(wrong.as_bytes(), &secret), "{wrong}");
        }
    }

    #[test]
    fn an_account_is_a_sid() {
        assert!(is_sid("S-1-5-19"));
        assert!(is_sid("S-1-5-21-1004336348-1177238915-682003330-512"));
        for text in [
            "",
            "S-1-",
            "S-1-5-",
            "S-1-5--1",
            "S-1-x",
            "LocalService",
            "s-1-5-19",
        ] {
            assert!(!is_sid(text), "{text:?}");
        }
        assert!(!is_sid(&format!("S-1-{}", "1".repeat(200))));
    }

    #[test]
    fn a_size_survives_the_attribute_and_a_wrong_one_does_not() {
        let size = Size::new(1920, 1080).unwrap();
        assert_eq!(unpack(pack(size)), Some(size));
        for value in [0, u64::MAX, 1280, 1281 << 32 | 720, 1280 << 32 | 100_000] {
            assert_eq!(unpack(value), None, "{value:#x}");
        }
    }

    #[test]
    fn a_picture_is_read_back_and_anything_else_refused() {
        let size = Size::new(4, 2).unwrap();
        let mut message = vec![7; HEADER + size.bytes()];
        write_header(&mut message, size, 9);
        assert_eq!(read(&message, size), Some(&[7; 12][..]));
        assert_eq!(read(&message, Size::new(2, 4).unwrap()), None, "other size");
        for length in [0, 1, HEADER - 1, HEADER, message.len() - 1] {
            assert_eq!(read(&message[..length], size), None, "{length} bytes");
        }
        let mut long = message.clone();
        long.push(0);
        assert_eq!(read(&long, size), None);
        for byte in 0..24 {
            let mut wrong = message.clone();
            wrong[byte] ^= 1;
            assert_eq!(read(&wrong, size), None, "byte {byte}");
        }
    }
}
