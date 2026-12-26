/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a password is answered with outside of TLS: the block cipher of VNC authentication, and the
//! two logins with a user name that agree on a key by Diffie-Hellman first (the community's
//! protocol document, "Diffie-Hellman Authentication", which macOS has, and "MSLogonII
//! Authentication", which Windows servers have).
//!
//! Neither of the two says who the server is: whoever answers in its place is given the user name
//! and the password. From a mere listener the first hides them behind a group the server chooses,
//! 1024 bits as a rule; the second's has 64, which a listener solves at once. The handshake
//! therefore takes them within TLS, or where the settings say so and nothing better was seen.
//!
//! A server states the group, so its size is bounded before it is read, and a public value that
//! would make the key a known one is refused.

use std::io::{Read, Write};

use aes::Aes128;
use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};
use md5::{Digest, Md5};
use num_bigint::BigUint;

use super::handshake::{Failure, send};
use super::wire;

/// The bytes of a group's numbers taken: 1024 bits, the least any server was built with, to 4096.
const GROUP: std::ops::RangeInclusive<usize> = 128..=512;

/// Log in to security type 30: the user name and the password under AES, the key a digest of the
/// secret agreed on.
pub fn diffie_hellman(
    stream: &mut (impl Read + Write),
    username: &str,
    password: &str,
) -> Result<(), Failure> {
    let generator = wire::u16(stream)?;
    let size = usize::from(wire::u16(stream)?);
    if !GROUP.contains(&size) {
        return Err(Failure::Refused(format!(
            "the server's login has a key of {size} bytes, and only {} to {} are taken",
            GROUP.start(),
            GROUP.end()
        )));
    }
    let (mut prime, mut public) = (vec![0; size], vec![0; size]);
    wire::fill(stream, &mut prime)?;
    wire::fill(stream, &mut public)?;
    let mut secret = vec![0; size];
    random(&mut secret)?;
    let mut fields = [0; 128];
    random(&mut fields)?;
    let (name, word) = fields.split_at_mut(64);
    write_field(name, "user name", username)?;
    write_field(word, "password", password)?;
    let answer = seal(generator, &prime, &public, &secret, fields)?;
    send(stream, &answer)?;
    Ok(())
}

/// `fields` under the key that `secret` and the server's `public` value agree on, and this end's
/// public value, each number as long as `prime`.
fn seal(
    generator: u16,
    prime: &[u8],
    public: &[u8],
    secret: &[u8],
    mut fields: [u8; 128],
) -> Result<Vec<u8>, Failure> {
    let number = BigUint::from_bytes_be;
    let (modulus, theirs, secret) = (number(prime), number(public), number(secret));
    let one = BigUint::from(1_u8);
    if generator < 2 || theirs <= one || theirs + &one >= modulus {
        return Err(no_group());
    }
    let padded = |value: BigUint| {
        let bytes = value.to_bytes_be();
        [vec![0; prime.len() - bytes.len()], bytes].concat()
    };
    let shared = padded(number(public).modpow(&secret, &modulus));
    let cipher = Aes128::new(&Md5::digest(&shared));
    for block in fields.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(block.into());
    }
    let ours = padded(BigUint::from(generator).modpow(&secret, &modulus));
    Ok([&fields[..], &ours].concat())
}

/// Log in to security type 113: the user name and the password under DES, the key the secret agreed
/// on.
pub fn ms_logon(
    stream: &mut (impl Read + Write),
    username: &str,
    password: &str,
) -> Result<(), Failure> {
    let group: [u8; 24] = wire::array(stream)?;
    let group = group.as_chunks().0;
    let mut secret = [0; 8];
    random(&mut secret)?;
    let mut fields = [0; 256 + 64];
    random(&mut fields)?;
    let (name, word) = fields.split_at_mut(256);
    write_field(name, "user name", username)?;
    write_field(word, "password", password)?;
    let secret = u64::from_be_bytes(secret);
    let answer = seal_ms(
        [0, 1, 2].map(|i| u64::from_be_bytes(group[i])),
        secret,
        fields,
    )?;
    send(stream, &answer)?;
    Ok(())
}

/// This end's public value and `fields` under the key that `secret` and the server's public value,
/// the last of `group` behind the generator and the modulus, agree on. Each field is a chain of
/// blocks of its own that begins with the key.
fn seal_ms(
    [generator, modulus, public]: [u64; 3],
    secret: u64,
    mut fields: [u8; 256 + 64],
) -> Result<Vec<u8>, Failure> {
    if generator < 2 || public < 2 || public >= modulus.saturating_sub(1) {
        return Err(no_group());
    }
    let shared = power(public, secret, modulus).to_be_bytes();
    let cipher = vnc_des(shared);
    let (name, word) = fields.split_at_mut(256);
    for field in [name, word] {
        let mut last = shared;
        for block in field.as_chunks_mut::<8>().0 {
            block.iter_mut().zip(last).for_each(|(b, l)| *b ^= l);
            cipher.encrypt_block(block.into());
            last = *block;
        }
    }
    let ours = power(generator, secret, modulus).to_be_bytes();
    Ok([&ours[..], &fields].concat())
}

/// `base` to the power of `exponent`, modulo `modulus`, which is not 0.
fn power(base: u64, mut exponent: u64, modulus: u64) -> u64 {
    let times = |a: u64, b: u64| (u128::from(a) * u128::from(b) % u128::from(modulus)) as u64;
    let (mut base, mut power) = (base % modulus, 1 % modulus);
    while exponent > 0 {
        if exponent & 1 != 0 {
            power = times(power, base);
        }
        base = times(base, base);
        exponent >>= 1;
    }
    power
}

/// DES as the protocol has it: every implementation feeds it each key byte with its bits in reverse,
/// which the RFC's text leaves out.
pub fn vnc_des(key: [u8; 8]) -> Des {
    Des::new(&key.map(u8::reverse_bits).into())
}

/// Put `text` and the zero that ends it over the start of `field`. One that does not fit is refused
/// rather than cut, as the server would count it as a wrong one.
fn write_field(field: &mut [u8], what: &str, text: &str) -> Result<(), Failure> {
    let most = field.len() - 1;
    if text.len() > most {
        return Err(Failure::Refused(format!(
            "the server's login takes a {what} of at most {most} bytes"
        )));
    }
    field[..text.len()].copy_from_slice(text.as_bytes());
    field[text.len()] = 0;
    Ok(())
}

fn no_group() -> Failure {
    Failure::Lost("the server's login has a key anybody would know".to_string())
}

/// Fill `bytes` with the system's randomness.
fn random(bytes: &mut [u8]) -> Result<(), Failure> {
    getrandom::fill(bytes).map_err(|e| Failure::Lost(format!("no randomness for a login: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What another client sends for the user `user` with the password `password` to the group of
    /// [`group`], its randomness the bytes 0 to 127 each time.
    #[rustfmt::skip]
    const SEALED: [u8; 128] = [
        0xc7, 0x27, 0xcc, 0x5f, 0xbe, 0x46, 0x7f, 0x42, 0x05, 0x6a, 0x99, 0xe4, 0x7b, 0xec,
        0x96, 0xce, 0x3e, 0x6b, 0x0b, 0x04, 0x15, 0xf2, 0x5c, 0xb8, 0x09, 0x51, 0x23, 0x7d,
        0x38, 0xa7, 0x01, 0xd7, 0xb6, 0x91, 0xb7, 0x4b, 0xf5, 0xc5, 0x2f, 0x13, 0x7a, 0x5e,
        0x40, 0x4c, 0x4d, 0xa3, 0xde, 0x8f, 0xba, 0xae, 0x54, 0x27, 0xf4, 0xb3, 0xe3, 0x72,
        0x53, 0xe7, 0x2a, 0x6a, 0xcd, 0x2b, 0x9f, 0x6e, 0xd1, 0xf0, 0x9d, 0xf6, 0xed, 0xce,
        0x86, 0x99, 0xc3, 0x70, 0x5c, 0x3c, 0x1c, 0xea, 0x5b, 0x42, 0x83, 0x26, 0xbb, 0xc3,
        0x6e, 0xa7, 0xd4, 0xf1, 0x20, 0xfa, 0xd4, 0xd5, 0xca, 0x59, 0xb4, 0x15, 0x47, 0xd9,
        0xd1, 0x51, 0x2a, 0x3d, 0x76, 0xf8, 0x41, 0x7b, 0x62, 0x4e, 0x8b, 0x6f, 0xca, 0x89,
        0x32, 0xb9, 0x25, 0xad, 0x3a, 0x63, 0xbb, 0x35, 0x2a, 0x7d, 0x0d, 0xa5, 0xe8, 0xa3,
        0x97, 0x2a,
    ];
    /// The generator to the power of those bytes in that group, by arbitrary-precision arithmetic
    /// of another language.
    #[rustfmt::skip]
    const PUBLIC: [u8; 128] = [
        0x00, 0x00, 0xec, 0x05, 0x9c, 0x14, 0xdf, 0x5c, 0xd7, 0x1f, 0x0b, 0xe0, 0xad, 0xb9,
        0x8b, 0x90, 0xf5, 0xd9, 0x5e, 0xc9, 0x29, 0x32, 0xb9, 0xbb, 0x44, 0x5c, 0xd2, 0x98,
        0xe4, 0x94, 0x00, 0x33, 0xe7, 0x9c, 0xf1, 0xe3, 0x61, 0xef, 0x9a, 0xc1, 0xa9, 0xfd,
        0xed, 0x6f, 0xde, 0x10, 0x43, 0xf4, 0x69, 0x36, 0xbf, 0x53, 0x8e, 0xeb, 0x0a, 0x21,
        0xcf, 0xf0, 0x82, 0x53, 0x71, 0x44, 0x47, 0xe8, 0xc4, 0x07, 0x86, 0x2c, 0x0c, 0xb6,
        0x66, 0xf8, 0xae, 0xef, 0x52, 0xa0, 0x63, 0xb7, 0xc8, 0x01, 0x20, 0xcc, 0x30, 0x32,
        0x96, 0x54, 0xe5, 0xb5, 0xc8, 0x27, 0xa2, 0x04, 0xf0, 0xf0, 0x41, 0x44, 0xf5, 0x42,
        0x30, 0xd5, 0x15, 0x72, 0x0c, 0x09, 0xd1, 0xb7, 0x3d, 0xcd, 0x8a, 0xa4, 0x28, 0x50,
        0x85, 0x78, 0x94, 0x5d, 0xd6, 0x74, 0xf8, 0x78, 0x79, 0x65, 0x71, 0xdc, 0xe1, 0x05,
        0x6b, 0xed,
    ];
    /// What the same client sends for `username` and `password123456` to a server of type 113, its
    /// randomness 0x05060708 and zeros.
    #[rustfmt::skip]
    const MS_SEALED: [u8; 328] = [
        0x00, 0x00, 0x00, 0x00, 0x0a, 0xbc, 0x7c, 0xfd, 0x58, 0x34, 0xd2, 0x24, 0x44, 0x60,
        0xf0, 0xd1, 0xa3, 0x73, 0x32, 0x02, 0x07, 0xce, 0xc1, 0x3f, 0x10, 0x53, 0xf1, 0xdd,
        0x99, 0xad, 0x44, 0x18, 0xa1, 0xc4, 0xac, 0xc1, 0x1c, 0x13, 0x11, 0x85, 0x3a, 0x6f,
        0xcb, 0xc6, 0xb1, 0x6c, 0x68, 0x47, 0x85, 0x01, 0xbb, 0xfa, 0x23, 0x8c, 0x59, 0x47,
        0x67, 0x47, 0x56, 0x6e, 0x6f, 0x9f, 0x07, 0x76, 0x2e, 0x90, 0x1e, 0xdc, 0x80, 0xc4,
        0x4b, 0x72, 0xd2, 0xd5, 0xcd, 0x4b, 0x14, 0xff, 0x05, 0x8b, 0x8d, 0xf1, 0x9b, 0xe0,
        0xff, 0xa5, 0x3b, 0x56, 0xb9, 0x6f, 0x84, 0x3e, 0x15, 0x84, 0x31, 0x4e, 0x10, 0x0b,
        0x56, 0xf4, 0x10, 0x05, 0x02, 0xc7, 0x05, 0x0b, 0xc9, 0x66, 0x75, 0x32, 0xd3, 0x74,
        0xfc, 0x8c, 0xcf, 0xbd, 0x2d, 0x53, 0xd7, 0xa7, 0xca, 0x82, 0x12, 0xce, 0xbb, 0x33,
        0x09, 0x3f, 0xff, 0x76, 0x7c, 0xdf, 0x2c, 0x2f, 0x4d, 0x95, 0x86, 0xe4, 0x10, 0x07,
        0x75, 0x1a, 0x6d, 0xdb, 0x05, 0x91, 0x70, 0x34, 0x5c, 0x12, 0xbc, 0x4e, 0x5e, 0xd0,
        0x21, 0x39, 0x25, 0x2b, 0x62, 0x19, 0x29, 0xa5, 0xe6, 0x93, 0x7b, 0xf8, 0x3f, 0xcf,
        0xd7, 0x3f, 0x0c, 0xd2, 0x68, 0x2d, 0x1e, 0x01, 0x1a, 0x31, 0xc1, 0x59, 0x04, 0x06,
        0xf6, 0x3b, 0xec, 0x38, 0xef, 0x1b, 0x5b, 0x39, 0x88, 0xd3, 0xe0, 0x5b, 0xb9, 0xef,
        0xc3, 0x82, 0xfa, 0xdf, 0x04, 0xf7, 0x65, 0x56, 0x82, 0x77, 0xfd, 0x63, 0x10, 0xd7,
        0xab, 0x0b, 0x5e, 0xd9, 0x07, 0x81, 0x9d, 0xce, 0x26, 0xfb, 0x5d, 0xa8, 0x59, 0x2a,
        0xd9, 0xb8, 0xac, 0xcd, 0x6e, 0x61, 0x07, 0x39, 0x9f, 0x8d, 0xdf, 0x53, 0x44, 0xab,
        0x28, 0x01, 0x86, 0x4d, 0x07, 0x8a, 0x5b, 0xdd, 0xc1, 0x18, 0x29, 0xaa, 0xa2, 0xbe,
        0xe2, 0x9c, 0x9e, 0xb0, 0xb3, 0x2b, 0x2c, 0x93, 0x3e, 0x82, 0x07, 0xa6, 0xef, 0x21,
        0x2c, 0xa7, 0xf0, 0x65, 0xba, 0xda, 0x13, 0xe4, 0x41, 0x87, 0x36, 0x1c, 0xa5, 0x81,
        0xae, 0xf3, 0x3e, 0xda, 0x03, 0x09, 0x63, 0x4b, 0xb5, 0x29, 0x49, 0xfa, 0xbb, 0xa6,
        0x31, 0x3c, 0xc8, 0x15, 0xfb, 0xfc, 0xd6, 0xff, 0x04, 0x92, 0x56, 0xbc, 0x66, 0xf1,
        0x78, 0xfb, 0x14, 0x79, 0x48, 0xd2, 0xcf, 0x87, 0x60, 0x23, 0xcf, 0xdb, 0x1b, 0xad,
        0x42, 0x32, 0x4e, 0x6d, 0x1f, 0x49,
    ];

    /// The generator and the prime [`SEALED`] was made in.
    fn group() -> (u16, [u8; 128]) {
        (0x7fff, std::array::from_fn(|i| i as u8))
    }

    fn fields<const N: usize>(mut fields: [u8; N], split: usize, login: [&str; 2]) -> [u8; N] {
        let (name, word) = fields.split_at_mut(split);
        write_field(name, "user name", login[0]).unwrap();
        write_field(word, "password", login[1]).unwrap();
        fields
    }

    #[test]
    fn a_login_by_diffie_hellman_is_what_another_client_sends() {
        let (generator, prime) = group();
        let fields = fields(prime, 64, ["user", "password"]);
        // Both ends drew the same bytes there, so the server's public value is this end's.
        let sent = seal(generator, &prime, &PUBLIC, &prime, fields).unwrap();
        assert_eq!(sent[128..], PUBLIC);
        assert_eq!(sent[..128], SEALED);
    }

    #[test]
    fn a_login_by_ms_logon_is_what_another_client_sends() {
        let fields = fields([0; 320], 256, ["username", "password123456"]);
        let group = [0x1_0001, 0x2518_2617, 0x0e12_d0f5];
        assert_eq!(seal_ms(group, 0x0506_0708, fields).unwrap(), MS_SEALED);
    }

    #[test]
    fn a_group_whose_key_is_known_beforehand_is_refused() {
        let (generator, prime) = group();
        let number = |value: u8| [&[0; 127][..], &[value]].concat();
        let mut last = prime;
        last[127] -= 1;
        for (generator, prime, public) in [
            (generator, &prime[..], &number(0)[..]),
            (generator, &prime, &number(1)),
            (generator, &prime, &last),
            (generator, &prime, &prime),
            (generator, &prime, &[0xff; 128]),
            (1, &prime, &PUBLIC),
            (generator, &number(0), &number(0)),
            (generator, &number(2), &PUBLIC),
        ] {
            assert!(seal(generator, prime, public, &[7; 128], [0; 128]).is_err());
        }
        for group in [
            [0, 0, 0],
            [5, 0, 7],
            [5, 1, 0],
            [5, 23, 1],
            [5, 23, 22],
            [5, 23, u64::MAX],
            [1, 23, 8],
        ] {
            assert!(seal_ms(group, 6, [0; 320]).is_err(), "{group:?}");
        }
    }

    #[test]
    fn a_power_is_taken_across_all_64_bits() {
        assert_eq!(power(5, 6, 23), 8);
        assert_eq!(power(5, 0, 23), 1);
        // Fermat's little theorem for the largest prime below 2^64.
        let prime = u64::MAX - 58;
        assert_eq!(power(u64::MAX - 60, prime - 1, prime), 1);
    }

    #[test]
    fn a_login_too_long_for_its_field_is_refused_and_not_said() {
        let mut field = [9; 64];
        write_field(&mut field, "password", &"x".repeat(63)).unwrap();
        assert_eq!((field[62], field[63]), (b'x', 0));
        let Err(Failure::Refused(why)) = write_field(&mut field, "password", &"x".repeat(64))
        else {
            panic!("it fits");
        };
        assert!(why.contains("63 bytes") && !why.contains("xx"), "{why}");
    }
}
