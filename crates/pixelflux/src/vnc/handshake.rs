/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! From an open connection to a running session (RFC 6143, sections 7.1 to 7.3): the protocol
//! version, the security type, its authentication, and what the server's framebuffer is.
//!
//! The version spoken is the highest of 3.3, 3.7, and 3.8 the server reaches; they differ in who
//! picks the security type and in whether a result and a reason follow. No authentication is
//! taken where the server offers it, else VNC authentication with the password of the settings.
//! That one encrypts a challenge with DES under the password's first eight bytes, which protects
//! neither the password from a patient listener nor anything sent after it: it is what servers
//! have, and a connection that leaves the machine belongs in a tunnel.
//!
//! A server says why it refuses, and the reason is what the operator reads. A refusal that asking
//! again cannot change (a password missing or wrong, no security type in common) is told apart
//! ([`Failure::Refused`]) from a connection that broke, since repeating a wrong password has
//! servers lock their users out.

use std::io::{Read, Write};

use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};

use super::wire;

/// The longest reason or name kept, and the longest read past.
const MAX_LINE: u32 = 1024;
const MAX_LINE_READ: u32 = 1 << 20;

/// The security types this client has, by number.
const NONE: u8 = 1;
const VNC_AUTHENTICATION: u8 = 2;

/// Why a connection did not become a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The connection could not be made or broke; another attempt may succeed.
    Lost(String),
    /// The server will answer the same settings the same way.
    Refused(String),
}

impl From<String> for Failure {
    fn from(why: String) -> Self {
        Self::Lost(why)
    }
}

impl Failure {
    /// What went wrong.
    pub fn reason(&self) -> &str {
        match self {
            Self::Lost(why) | Self::Refused(why) => why,
        }
    }
}

/// What the server's first message says of its framebuffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Init {
    pub width: u16,
    pub height: u16,
    /// The desktop's name, as one printable line.
    pub name: String,
}

/// The protocol versions with a handshake of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Version {
    V3_3,
    V3_7,
    V3_8,
}

/// Bring a fresh connection to a running session, shared with the server's other clients.
pub fn open(stream: &mut (impl Read + Write), password: &str) -> Result<Init, Failure> {
    let version = version(stream)?;
    let security = security(stream, version, password)?;
    if security == VNC_AUTHENTICATION {
        let challenge = wire::array(stream)?;
        send(stream, &response(password, challenge))?;
    }
    if security == VNC_AUTHENTICATION || version == Version::V3_8 {
        result(stream, version, security)?;
    }
    send(stream, &[1])?;
    let (width, height) = (wire::u16(stream)?, wire::u16(stream)?);
    let _format: [u8; 16] = wire::array(stream)?;
    let length = wire::u32(stream)?;
    let name = wire::line(stream, length, MAX_LINE, MAX_LINE_READ)?;
    Ok(Init {
        width,
        height,
        name,
    })
}

/// Read the server's version and answer the one to speak. A version the protocol never published
/// counts as 3.3 below 3.7, as the protocol asks, and as 3.8 above it: servers that number their
/// own later versions speak 3.8 to a client that answers it.
fn version(stream: &mut (impl Read + Write)) -> Result<Version, Failure> {
    let greeting: [u8; 12] = wire::array(stream)?;
    let number = |digits: &[u8]| std::str::from_utf8(digits).ok()?.parse::<u16>().ok();
    let offered = match greeting {
        [b'R', b'F', b'B', b' ', a, b, c, b'.', d, e, f, b'\n'] => {
            number(&[a, b, c]).zip(number(&[d, e, f]))
        }
        _ => None,
    };
    let Some(offered) = offered else {
        return Err(Failure::Refused(format!(
            "no VNC server answers there, it sent {:?}",
            wire::printable(&String::from_utf8_lossy(&greeting))
        )));
    };
    let (version, answer) = match offered {
        (3, 7) => (Version::V3_7, b"RFB 003.007\n"),
        (0..=2, _) | (3, 0..=6) => (Version::V3_3, b"RFB 003.003\n"),
        _ => (Version::V3_8, b"RFB 003.008\n"),
    };
    send(stream, answer)?;
    Ok(version)
}

/// Settle the security type: 3.3 has the server name it, later versions have the client pick
/// from a list.
fn security(
    stream: &mut (impl Read + Write),
    version: Version,
    password: &str,
) -> Result<u8, Failure> {
    let offered = if version == Version::V3_3 {
        // A type past a byte is one this client does not have.
        vec![u8::try_from(wire::u32(stream)?).unwrap_or(u8::MAX)]
    } else {
        let mut types = vec![0; usize::from(wire::u8(stream)?)];
        wire::fill(stream, &mut types)?;
        types
    };
    if matches!(offered[..], [] | [0]) {
        return Err(Failure::Lost(format!(
            "the server refused the connection: {}",
            reason(stream)?
        )));
    }
    let picked = if offered.contains(&NONE) {
        NONE
    } else if !offered.contains(&VNC_AUTHENTICATION) {
        let names: Vec<String> = offered.iter().copied().map(security_name).collect();
        return Err(Failure::Refused(format!(
            "the server offers no security type this client has, only {}",
            names.join(", ")
        )));
    } else if password.is_empty() {
        return Err(Failure::Refused(
            "the server asks for a password and none is set".to_string(),
        ));
    } else {
        VNC_AUTHENTICATION
    };
    if version != Version::V3_3 {
        send(stream, &[picked])?;
    }
    Ok(picked)
}

/// A security type as the operator can look it up.
fn security_name(number: u8) -> String {
    let name = match number {
        5 | 6 => "RA2",
        16 => "Tight",
        18 => "TLS",
        19 => "VeNCrypt",
        20 => "SASL",
        30 | 33 | 35 | 36 => "Apple",
        _ => return format!("type {number}"),
    };
    format!("{name} ({number})")
}

/// Read the result of the security handshake.
fn result(stream: &mut impl Read, version: Version, security: u8) -> Result<(), Failure> {
    let status = wire::u32(stream)?;
    if status == 0 {
        return Ok(());
    }
    let mut why = match (security, status) {
        (_, 2) => "the server takes no more attempts for now",
        (VNC_AUTHENTICATION, _) => "the server refused the password",
        _ => "the server refused the connection",
    }
    .to_string();
    // Only 3.8 gives a reason, and a server that closes without one refused all the same.
    if version == Version::V3_8
        && let Ok(reason) = reason(stream)
        && !reason.is_empty()
    {
        why = format!("{why}: {reason}");
    }
    Err(if security == VNC_AUTHENTICATION {
        Failure::Refused(why)
    } else {
        Failure::Lost(why)
    })
}

/// Read why the server refused.
fn reason(stream: &mut impl Read) -> Result<String, String> {
    let length = wire::u32(stream)?;
    wire::line(stream, length, MAX_LINE, MAX_LINE_READ)
}

/// The answer to VNC authentication's challenge: its two blocks under DES, the key the password's
/// first eight bytes, padded with zeros. Every implementation feeds DES each key byte with its
/// bits in reverse, which the protocol's text leaves out.
fn response(password: &str, challenge: [u8; 16]) -> [u8; 16] {
    let mut key = [0; 8];
    for (key, byte) in key.iter_mut().zip(password.bytes()) {
        *key = byte.reverse_bits();
    }
    let cipher = Des::new(&key.into());
    let mut answer = challenge;
    for block in answer.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(block.into());
    }
    answer
}

fn send(stream: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    stream
        .write_all(bytes)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that says all it has to say at once, and what the client answered.
    struct Script<'a> {
        says: &'a [u8],
        heard: Vec<u8>,
    }

    impl Read for Script<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            self.says.read(bytes)
        }
    }

    impl Write for Script<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.heard.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn shake(parts: &[&[u8]], password: &str) -> (Result<Init, Failure>, Vec<u8>) {
        let says = parts.concat();
        let mut script = Script {
            says: &says,
            heard: Vec::new(),
        };
        let opened = open(&mut script, password);
        (opened, script.heard)
    }

    const OK: &[u8] = &[0; 4];
    const CHALLENGE: [u8; 16] = [
        0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255,
    ];

    /// ServerInit for 640x480 named `ab`.
    fn init() -> Vec<u8> {
        let mut init = vec![2, 128, 1, 224];
        init.extend([0; 16]);
        init.extend([0, 0, 0, 2, b'a', b'b']);
        init
    }

    fn text(text: &str) -> Vec<u8> {
        [&(text.len() as u32).to_be_bytes(), text.as_bytes()].concat()
    }

    #[test]
    fn each_version_settles_no_authentication_its_own_way() {
        let init = init();
        let (v3, listed) = ([0, 0, 0, 1], [2, 2, 1]);
        let sessions = [
            (
                b"RFB 003.003\n",
                [&v3[..], &[], &init],
                &b"RFB 003.003\n\x01"[..],
            ),
            (b"RFB 003.005\n", [&v3, &[], &init], b"RFB 003.003\n\x01"),
            (
                b"RFB 003.007\n",
                [&listed, &[], &init],
                b"RFB 003.007\n\x01\x01",
            ),
            (
                b"RFB 003.008\n",
                [&listed, OK, &init],
                b"RFB 003.008\n\x01\x01",
            ),
            (
                b"RFB 004.001\n",
                [&listed, OK, &init],
                b"RFB 003.008\n\x01\x01",
            ),
        ];
        for (greeting, [kind, result, init], answers) in sessions {
            let (opened, heard) = shake(&[greeting, kind, result, init], "");
            let opened = opened.unwrap();
            assert_eq!((opened.width, opened.height), (640, 480));
            assert_eq!(opened.name, "ab");
            assert_eq!(heard, answers, "{}", greeting.escape_ascii());
        }
    }

    #[test]
    fn a_challenge_is_answered_with_the_password_as_other_clients_answer_it() {
        // Answers of an independent implementation to the same challenge.
        for (password, answer) in [
            ("password", 0xb7b9_c877_7766_1a7a_2299_7332_09bf_dfce_u128),
            ("pw", 0x4d7a_74da_2480_830e_543b_44ad_841a_6778),
            (
                "longer than eight",
                0x225a_ec4f_6f0b_d578_153a_7a5f_8d73_f229,
            ),
        ] {
            assert_eq!(
                response(password, CHALLENGE),
                answer.to_be_bytes(),
                "{password}"
            );
        }
    }

    #[test]
    fn every_version_asks_for_the_password_and_reads_a_result() {
        let init = init();
        let (v3, listed) = ([0, 0, 0, 2], [1, 2]);
        for (greeting, kind) in [
            (b"RFB 003.003\n", &v3[..]),
            (b"RFB 003.007\n", &listed),
            (b"RFB 003.008\n", &listed),
        ] {
            let (opened, heard) = shake(&[greeting, kind, &CHALLENGE, OK, &init], "pw");
            assert!(opened.is_ok(), "{opened:?}");
            let answer = response("pw", CHALLENGE);
            assert!(heard.ends_with(&[&answer[..], &[1]].concat()));
        }
    }

    #[test]
    fn a_wrong_password_is_refused_for_good_with_the_servers_reason() {
        let why = text("Authentication\nfailed\x1b[31m");
        let parts: [&[u8]; 5] = [b"RFB 003.008\n", &[1, 2], &CHALLENGE, &[0, 0, 0, 1], &why];
        let refused = shake(&parts, "hunter2").0.unwrap_err();
        assert_eq!(
            refused,
            Failure::Refused(
                "the server refused the password: Authentication failed [31m".to_string()
            )
        );
        // Before 3.8 no reason follows.
        let parts: [&[u8]; 4] = [b"RFB 003.003\n", &[0, 0, 0, 2], &CHALLENGE, &[0, 0, 0, 1]];
        let refused = shake(&parts, "hunter2").0.unwrap_err();
        assert_eq!(refused.reason(), "the server refused the password");
    }

    #[test]
    fn a_missing_password_and_an_unknown_security_type_are_named() {
        let refused = shake(&[b"RFB 003.008\n", &[1, 2]], "").0.unwrap_err();
        assert!(matches!(&refused, Failure::Refused(why) if why.contains("password")));
        let refused = shake(&[b"RFB 003.008\n", &[2, 19, 200]], "pw")
            .0
            .unwrap_err();
        assert!(
            matches!(&refused, Failure::Refused(why) if why.contains("VeNCrypt (19), type 200")),
            "{refused:?}"
        );
    }

    #[test]
    fn a_server_that_turns_the_connection_away_is_tried_again() {
        let why = text("Too many connections");
        for (greeting, none) in [(b"RFB 003.008\n", &[0][..]), (b"RFB 003.003\n", &[0; 4])] {
            let refused = shake(&[greeting, none, &why], "").0.unwrap_err();
            assert_eq!(
                refused,
                Failure::Lost("the server refused the connection: Too many connections".into())
            );
        }
    }

    #[test]
    fn a_greeting_of_another_protocol_is_no_vnc_server() {
        let refused = shake(&[b"SSH-2.0-OpenSSH_9\r\n"], "").0.unwrap_err();
        assert!(matches!(&refused, Failure::Refused(why) if why.contains("SSH-2.0")));
    }

    #[test]
    fn a_name_or_reason_of_any_stated_length_is_bounded() {
        let mut init = init();
        init.truncate(20);
        init.extend([0xff; 4]);
        let parts: [&[u8]; 4] = [b"RFB 003.008\n", &[1, 1], OK, &init];
        assert!(shake(&parts, "").0.is_err());
        init.truncate(20);
        init.extend(3000u32.to_be_bytes());
        init.extend([b'n'; 3000]);
        let parts: [&[u8]; 4] = [b"RFB 003.008\n", &[1, 1], OK, &init];
        assert_eq!(shake(&parts, "").0.unwrap().name.len(), 1024);
    }
}
