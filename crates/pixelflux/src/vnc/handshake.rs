/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! From an open connection to a running session (RFC 6143, sections 7.1 to 7.3): the protocol
//! version, the security type, its authentication, and what the server's framebuffer is.
//!
//! The version spoken is the highest of 3.3, 3.7, and 3.8 the server reaches; they differ in who
//! picks the security type and in whether a result and a reason follow. VeNCrypt with a
//! certificate is taken first where the server offers it, since it is the one type that protects
//! what follows: TLS, whose server proves who it is, and within it no authentication, a user name
//! and its password, or VNC authentication. VeNCrypt without a certificate encrypts for whoever
//! answers, so it is not taken; such a server is asked for its other types on a connection of
//! their own ([`Failure::Anonymous`]). Those are no authentication, or VNC authentication with the
//! password of the settings, which encrypts a challenge with DES under the password's first eight
//! bytes and protects neither the password from a patient listener nor anything sent after it: it
//! is what servers have, and a connection that leaves the machine belongs in a tunnel. Each time
//! the password is answered so the operator is told ([`Stream::exposes`]).
//!
//! What a server offers is said in the clear, so whoever sits between can leave VeNCrypt out of it.
//! Where the settings or an earlier session show that the server encrypts, only an encrypted
//! connection is therefore taken ([`Credentials::encrypted`]): with a certificate pinned or a
//! trusted one asked for, with a user name, which nothing but VeNCrypt takes, and after a session
//! that was encrypted. Nothing past the version is sent over any other.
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
const VENCRYPT: u8 = 19;

/// VeNCrypt's version spoken here, and its types whose server shows a certificate.
const VENCRYPT_VERSION: [u8; 2] = [0, 2];
const X509_NONE: u32 = 260;
const X509_VNC: u32 = 261;
const X509_PLAIN: u32 = 262;

/// The connection the handshake speaks over.
pub trait Stream: Read + Write {
    /// Whether it is encrypted, by a server that showed the certificate wanted.
    fn encrypted(&self) -> bool {
        false
    }

    /// The password is answered next, and the connection is not encrypted.
    fn exposes(&self) {}

    /// Whether [`Self::encrypt`] can encrypt it.
    fn can_encrypt(&self) -> bool {
        false
    }

    /// Encrypt it from here on.
    fn encrypt(&mut self) -> Result<(), Failure> {
        Err(Failure::Refused(
            "the connection cannot be encrypted".into(),
        ))
    }
}

/// What the client answers a server with.
#[derive(Clone, Copy)]
pub struct Credentials<'a> {
    pub username: &'a str,
    pub password: &'a str,
    /// Why the connection has to be encrypted by a server with a certificate, where it has to.
    pub encrypted: Option<Demand>,
    /// Take VeNCrypt where the server offers it.
    pub vencrypt: bool,
}

/// Why only an encrypted connection is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demand {
    /// The settings name the certificate, or ask for a trusted one.
    Certificate,
    /// The settings name a user, whom only an encrypted connection is told.
    Username,
    /// A connection of this session's was encrypted before.
    Before,
}

impl Demand {
    /// The end of a connection that is not. A setting is the same the next time, while the server
    /// that did encrypt may be back then, and whoever answered in its place gone.
    fn unmet(self) -> Failure {
        let why = match self {
            Self::Certificate => "vnc_certificate asks for an encrypted connection",
            Self::Username => "a user name goes over an encrypted connection alone",
            Self::Before => "the connection was encrypted before",
        };
        let why = format!("{why}, and the server does not encrypt with a certificate");
        match self {
            Self::Certificate | Self::Username => Failure::Refused(why),
            Self::Before => Failure::Lost(why),
        }
    }
}

/// How the client proves who it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Proof {
    None,
    /// The answer to a challenge.
    Challenge,
    /// The user name and the password as they are, over TLS.
    Login,
}

/// Why a connection did not become a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The connection could not be made or broke; another attempt may succeed.
    Lost(String),
    /// The server will answer the same settings the same way.
    Refused(String),
    /// The server's VeNCrypt encrypts without a certificate alone.
    Anonymous,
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
            Self::Anonymous => "the server encrypts without showing a certificate alone",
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
pub fn open(stream: &mut impl Stream, with: &Credentials) -> Result<Init, Failure> {
    let version = version(stream)?;
    let picked = security(stream, version, with)?;
    let proof = match picked {
        VENCRYPT => vencrypt(stream, with)?,
        VNC_AUTHENTICATION => Proof::Challenge,
        _ => Proof::None,
    };
    match proof {
        Proof::None => {}
        Proof::Challenge => {
            let challenge = wire::array(stream)?;
            if !stream.encrypted() {
                stream.exposes();
            }
            send(stream, &response(with.password, challenge))?;
        }
        Proof::Login => {
            let (name, password) = (with.username.as_bytes(), with.password.as_bytes());
            let lengths = [name.len() as u32, password.len() as u32].map(u32::to_be_bytes);
            send(stream, &[&lengths.concat()[..], name, password].concat())?;
        }
    }
    if picked != NONE || version == Version::V3_8 {
        result(stream, version, proof)?;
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
fn version(stream: &mut impl Stream) -> Result<Version, Failure> {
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
fn security(stream: &mut impl Stream, version: Version, with: &Credentials) -> Result<u8, Failure> {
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
    let has_vencrypt = with.vencrypt && stream.can_encrypt() && offered.contains(&VENCRYPT);
    let picked = if has_vencrypt && version != Version::V3_3 {
        VENCRYPT
    } else if let Some(demand) = with.encrypted
        && !stream.encrypted()
    {
        return Err(demand.unmet());
    } else if offered.contains(&NONE) {
        NONE
    } else if !offered.contains(&VNC_AUTHENTICATION) {
        let names: Vec<String> = offered.iter().copied().map(security_name).collect();
        return Err(Failure::Refused(format!(
            "the server offers no security type this client has, only {}",
            names.join(", ")
        )));
    } else if with.password.is_empty() {
        return Err(no_password());
    } else {
        VNC_AUTHENTICATION
    };
    if version != Version::V3_3 {
        send(stream, &[picked])?;
    }
    Ok(picked)
}

/// Settle VeNCrypt's own version and type and encrypt the connection.
fn vencrypt(stream: &mut impl Stream, with: &Credentials) -> Result<Proof, Failure> {
    let offered: [u8; 2] = wire::array(stream)?;
    if offered < VENCRYPT_VERSION {
        return Err(Failure::Anonymous);
    }
    send(stream, &VENCRYPT_VERSION)?;
    if wire::u8(stream)? != 0 {
        return Err(Failure::Lost("the server refused VeNCrypt 0.2".into()));
    }
    let mut kinds = Vec::new();
    for _ in 0..wire::u8(stream)? {
        kinds.push(wire::u32(stream)?);
    }
    let has = |kind| kinds.contains(&kind);
    let (kind, proof) = if has(X509_NONE) {
        (X509_NONE, Proof::None)
    } else if has(X509_PLAIN) && !with.username.is_empty() && !with.password.is_empty() {
        (X509_PLAIN, Proof::Login)
    } else if has(X509_VNC) && !with.password.is_empty() {
        (X509_VNC, Proof::Challenge)
    } else if has(X509_VNC) {
        return Err(no_password());
    } else if has(X509_PLAIN) {
        return Err(Failure::Refused(
            "the server asks for a user name and a password, and one is not set".to_string(),
        ));
    } else {
        return Err(Failure::Anonymous);
    };
    send(stream, &kind.to_be_bytes())?;
    if wire::u8(stream)? != 1 {
        return Err(Failure::Lost(
            "the server refused the kind of VeNCrypt it offered".to_string(),
        ));
    }
    stream.encrypt()?;
    Ok(proof)
}

fn no_password() -> Failure {
    Failure::Refused("the server asks for a password and none is set".to_string())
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
fn result(stream: &mut impl Read, version: Version, proof: Proof) -> Result<(), Failure> {
    let status = wire::u32(stream)?;
    if status == 0 {
        return Ok(());
    }
    let mut why = match (proof, status) {
        (_, 2) => "the server takes no more attempts for now",
        (Proof::Challenge, _) => "the server refused the password",
        (Proof::Login, _) => "the server refused the user name or the password",
        (Proof::None, _) => "the server refused the connection",
    }
    .to_string();
    // Only 3.8 gives a reason, and a server that closes without one refused all the same.
    if version == Version::V3_8
        && let Ok(reason) = reason(stream)
        && !reason.is_empty()
    {
        why = format!("{why}: {reason}");
    }
    Err(match proof {
        Proof::None => Failure::Lost(why),
        Proof::Challenge | Proof::Login => Failure::Refused(why),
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
    #[derive(Default)]
    struct Script<'a> {
        says: &'a [u8],
        heard: Vec<u8>,
        /// Whether the connection can be encrypted, and how much was heard before it was.
        tls: bool,
        clear: Option<usize>,
        /// How often the password was about to be answered in the clear.
        exposed: std::cell::Cell<usize>,
    }

    impl Stream for Script<'_> {
        fn encrypted(&self) -> bool {
            self.clear.is_some()
        }

        fn exposes(&self) {
            self.exposed.set(self.exposed.get() + 1);
        }

        fn can_encrypt(&self) -> bool {
            self.tls
        }

        fn encrypt(&mut self) -> Result<(), Failure> {
            self.clear = Some(self.heard.len());
            Ok(())
        }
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
            ..Script::default()
        };
        let opened = open(&mut script, &with("", password));
        (opened, script.heard)
    }

    fn with<'a>(username: &'a str, password: &'a str) -> Credentials<'a> {
        Credentials {
            username,
            password,
            encrypted: None,
            vencrypt: true,
        }
    }

    /// Shake hands with a server that offers VeNCrypt with `kinds` beside no authentication: how
    /// it went, what was heard past the version, and how much of that in the clear.
    fn shake_encrypted(
        kinds: &[u32],
        rest: &[&[u8]],
        credentials: &Credentials,
    ) -> (Result<Init, Failure>, Vec<u8>, Option<usize>) {
        let kinds: Vec<u8> = kinds.iter().flat_map(|kind| kind.to_be_bytes()).collect();
        let count = [(kinds.len() / 4) as u8];
        let says: [&[u8]; 5] = [
            b"RFB 003.008\n\x02\x01\x13",
            b"\0\x02\0",
            &count,
            &kinds,
            &rest.concat(),
        ];
        let says = says.concat();
        let mut script = Script {
            says: &says,
            tls: true,
            ..Script::default()
        };
        let opened = open(&mut script, credentials);
        let clear = script.clear.map(|clear| clear - 12);
        (opened, script.heard.split_off(12), clear)
    }

    #[test]
    fn a_server_with_a_certificate_hears_the_login_over_tls_alone() {
        let (init, all) = (init(), [256, 257, 258, 259, 261, 262]);
        let picked = |kind: u32| [&[VENCRYPT, 0, 2][..], &kind.to_be_bytes()].concat();
        let (opened, heard, clear) =
            shake_encrypted(&all, &[&[1], OK, &init], &with("me", "secret"));
        assert!(opened.is_ok(), "{opened:?}");
        assert_eq!((&heard[..7], clear), (&picked(X509_PLAIN)[..], Some(7)));
        assert_eq!(heard[7..], *b"\0\0\0\x02\0\0\0\x06mesecret\x01");

        let (opened, heard, clear) =
            shake_encrypted(&all, &[&[1], &CHALLENGE, OK, &init], &with("", "pw"));
        assert!(opened.is_ok(), "{opened:?}");
        assert_eq!((&heard[..7], clear), (&picked(X509_VNC)[..], Some(7)));
        assert_eq!(heard[7..23], response("pw", CHALLENGE));

        let (opened, heard, _) = shake_encrypted(&[261, 260], &[&[1], OK, &init], &with("", ""));
        assert!(opened.is_ok(), "{opened:?}");
        assert_eq!(heard, [picked(X509_NONE), vec![1]].concat());
    }

    #[test]
    fn a_server_without_a_certificate_is_told_nothing() {
        let me = with("me", "secret");
        let (opened, heard, clear) = shake_encrypted(&[256, 257, 258, 259], &[], &me);
        assert_eq!((opened, clear), (Err(Failure::Anonymous), None));
        assert_eq!(heard, [VENCRYPT, 0, 2]);
        // Its other types are for a connection of their own, and with a certificate pinned not
        // even for that.
        let mut other = Credentials {
            vencrypt: false,
            ..me
        };
        let says = [b"RFB 003.008\n\x02\x01\x13", OK, &init()].concat();
        let shake = |credentials: &Credentials| {
            let mut script = Script {
                says: &says,
                tls: true,
                ..Script::default()
            };
            (open(&mut script, credentials), script.heard)
        };
        assert!(shake(&other).0.is_ok());
        other.encrypted = Some(Demand::Certificate);
        let (opened, heard) = shake(&other);
        assert!(matches!(opened, Err(Failure::Refused(_))), "{opened:?}");
        assert_eq!(heard.len(), 12, "the version alone");
    }

    /// A server that has VeNCrypt, and someone between who leaves it out of the list, or says it is of
    /// a version without certificates.
    #[test]
    fn a_connection_that_has_to_be_encrypted_is_not_talked_out_of_it() {
        let rest = [&CHALLENGE[..], OK, &init()].concat();
        for offered in [&[1, 2][..], &[2, 1, 2], &[1, 1]] {
            let says = [b"RFB 003.008\n", offered, &rest].concat();
            let shake = |encrypted| {
                let mut script = Script {
                    says: &says,
                    tls: true,
                    ..Script::default()
                };
                let credentials = Credentials {
                    encrypted,
                    ..with("me", "secret")
                };
                let opened = open(&mut script, &credentials);
                (opened, script.heard.len(), script.exposed.get())
            };
            for demand in [Demand::Certificate, Demand::Username] {
                let (opened, heard, exposed) = shake(Some(demand));
                assert!(matches!(opened, Err(Failure::Refused(_))), "{opened:?}");
                assert_eq!((heard, exposed), (12, 0), "the version alone");
            }
            let (opened, heard, _) = shake(Some(Demand::Before));
            assert!(matches!(opened, Err(Failure::Lost(_))), "{opened:?}");
            assert_eq!(heard, 12);
        }
    }

    #[test]
    fn a_password_answered_in_the_clear_is_told_and_one_over_tls_is_not() {
        let says = [b"RFB 003.008\n\x01\x02", &CHALLENGE[..], OK, &init()].concat();
        let mut script = Script {
            says: &says,
            ..Script::default()
        };
        assert!(open(&mut script, &with("", "pw")).is_ok());
        assert_eq!(script.exposed.get(), 1);
        let says = [
            b"RFB 003.008\n\x01\x13\0\x02\0\x01\0\0\x01\x05\x01",
            &CHALLENGE[..],
            OK,
            &init(),
        ]
        .concat();
        let mut script = Script {
            says: &says,
            tls: true,
            ..Script::default()
        };
        assert!(open(&mut script, &with("", "pw")).is_ok());
        assert_eq!(script.exposed.get(), 0);
    }

    #[test]
    fn a_login_the_server_refuses_is_not_repeated() {
        let why = text("no");
        let (opened, _, _) =
            shake_encrypted(&[262], &[&[1], &[0, 0, 0, 1], &why], &with("me", "secret"));
        let refused = "the server refused the user name or the password: no";
        assert_eq!(opened, Err(Failure::Refused(refused.into())));
        for credentials in [with("me", ""), with("", "secret")] {
            let (opened, heard, _) = shake_encrypted(&[262], &[], &credentials);
            assert!(matches!(opened, Err(Failure::Refused(_))), "{opened:?}");
            assert_eq!(heard, [VENCRYPT, 0, 2]);
        }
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
