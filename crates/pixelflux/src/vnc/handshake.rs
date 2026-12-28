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
//! answers, so it is not taken; such a server is asked for its other types, on the same connection
//! where VeNCrypt's list has them too, and otherwise on one of their own ([`Failure::Anonymous`]).
//! So is TurboVNC, which lists the types with a certificate even where it has none, and refuses the
//! one that is picked.
//!
//! The other types are no authentication, or VNC authentication with the password of the settings. It
//! encrypts a challenge with DES under the password's first eight bytes and protects neither the
//! password from a patient listener nor anything sent after it: it is what servers have, and a
//! connection that leaves the machine belongs in a tunnel. Each time the password is answered so
//! the operator is told ([`Stream::exposes`]). Tight's security type is a list of these two under
//! other numbers. It is taken before them, since a server names the messages it has within that type
//! alone, and TightVNC's clipboard in UTF-8 is among them.
//!
//! What a server offers is said in the clear, so whoever sits between can leave VeNCrypt out of it.
//! Where the settings or an earlier session show that the server encrypts, only an encrypted
//! connection is therefore taken ([`Credentials::encrypted`]): with a certificate pinned or a
//! trusted one asked for, with a user name, which nothing but VeNCrypt takes, and after a session
//! that was encrypted. Nothing past the version is sent over any other.
//!
//! Two more types take a user name, and neither has the server prove who it is (`logins`). Within
//! `wss://` they are taken as they come. Over a connection in the clear they are taken only where
//! the settings ask for it ([`Credentials::weak_login`]), since a server that has VeNCrypt cannot be
//! told from one it was left out of on the way; that lifts the demand of a user name alone, for these
//! two types alone, and never the one of a certificate or of an earlier session.
//!
//! A server says why it refuses, and the reason is what the operator reads. A refusal that asking
//! again cannot change (a password missing or wrong, [`Failure::Login`]; a certificate not taken,
//! [`Failure::Certificate`]; no security type in common, [`Failure::Refused`]) is told apart from a
//! connection that broke, since repeating a wrong password has servers lock their users out. One
//! that turns the client away before any login, or hangs up over
//! one, does not say which of the two it is ([`Failure::TurnedAway`]).

use std::io::{Read, Write};

use des::cipher::BlockCipherEncrypt;

use super::{logins, wire};

/// The longest reason or name kept, and the longest read past.
const MAX_LINE: u32 = 1024;
const MAX_LINE_READ: u32 = 1 << 20;

/// The security types this client has, by number.
const NONE: u8 = 1;
const VNC_AUTHENTICATION: u8 = 2;
const TIGHT: u8 = 16;
const VENCRYPT: u8 = 19;
const DIFFIE_HELLMAN: u8 = 30;
const MS_LOGON: u8 = 113;

/// Tight's capabilities taken: a tunnel that is none, and two ways to prove who the client is.
const NO_TUNNEL: Capability = *b"\0\0\0\0TGHTNOTUNNEL";
const TIGHT_NONE: Capability = *b"\0\0\0\x01STDVNOAUTH__";
const TIGHT_VNC: Capability = *b"\0\0\0\x02STDVVNCAUTH_";
/// TightVNC's messages for a clipboard in UTF-8 (`clipboard`): the text it sends, the text it takes, and
/// the word that has it send its own so.
const UTF8_CLIPBOARD: [Capability; 3] = [
    *b"\xfc\0\x02\0TGHTUTF8CUTS",
    *b"\xfc\0\x02\0TGHTUTF8CUTC",
    *b"\xfc\0\x02\x01TGHTUTF8CUTE",
];
/// The most capabilities of a kind a server may list in the handshake.
const MAX_CAPABILITIES: u32 = 64;

/// VeNCrypt's version spoken here, and its types whose server shows a certificate.
const VENCRYPT_VERSION: [u8; 2] = [0, 2];
const X509_NONE: u32 = 260;
const X509_VNC: u32 = 261;
const X509_PLAIN: u32 = 262;

/// A code, a vendor, and a name, all three of which make up a capability of Tight's.
type Capability = [u8; 16];

/// The connection the handshake speaks over.
pub trait Stream: Read + Write {
    /// Whether it is encrypted, by a server that showed the certificate wanted.
    fn encrypted(&self) -> bool {
        false
    }

    /// The server's VeNCrypt shows no certificate, and a type without encryption is taken instead.
    fn stays_clear(&self) {}

    /// The password is answered next as `how`, and the connection is not encrypted.
    fn exposes(&self, _how: Proof) {}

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
    /// Take the logins whose server does not prove who it is over a connection in the clear.
    pub weak_login: bool,
}

impl Credentials<'_> {
    /// Whether there is a user name and a password.
    fn has_login(&self) -> bool {
        !self.username.is_empty() && !self.password.is_empty()
    }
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
    /// that did encrypt may be back then, and whoever answered in its place gone. `weak` says that
    /// the server has a login [`Credentials::weak_login`] is about.
    fn unmet(self, weak: bool) -> Failure {
        let why = match self {
            Self::Certificate => "vnc_certificate asks for an encrypted connection",
            Self::Username => "a user name goes over an encrypted connection alone",
            Self::Before => "the connection was encrypted before",
        };
        let mut why = format!("{why}, and the server does not encrypt with a certificate");
        if weak && self == Self::Username {
            why += "; it has a login that gives the password to whoever answers in its place, which \
                    vnc_weak_login takes";
        }
        match self {
            Self::Certificate => Failure::Certificate(why),
            Self::Username => Failure::Refused(why),
            Self::Before => Failure::Lost(why),
        }
    }
}

/// How the client proves who it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    None,
    /// The answer to a challenge.
    Challenge,
    /// The user name and the password as they are, over TLS.
    Login,
    /// Both under a key agreed on with whoever answers.
    DiffieHellman,
    /// The same with a key that whoever listens finds out.
    MsLogon,
}

/// Why a connection did not become a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The connection could not be made or broke; another attempt may succeed.
    Lost(String),
    /// The server turned the client away without a word on its login: it has too many clients, or
    /// it holds the address off for passwords it refused.
    TurnedAway(String),
    /// The server will answer the same settings the same way.
    Refused(String),
    /// So it will, by refusing the login, or by asking for one that is not set.
    Login(String),
    /// So it will, by a certificate that is not taken, or by having none where one is asked for.
    Certificate(String),
    /// The server's VeNCrypt has no certificate: it lists no type with one, or refuses that.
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
            Self::Lost(why)
            | Self::TurnedAway(why)
            | Self::Refused(why)
            | Self::Login(why)
            | Self::Certificate(why) => why,
            Self::Anonymous => "the server has no certificate to encrypt with",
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
    /// The server has TightVNC's messages for a clipboard in UTF-8.
    pub utf8_clipboard: bool,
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
        TIGHT => tight(stream, with)?,
        DIFFIE_HELLMAN => Proof::DiffieHellman,
        MS_LOGON => Proof::MsLogon,
        _ => Proof::None,
    };
    if proof != Proof::None && !stream.encrypted() {
        stream.exposes(proof);
    }
    match proof {
        Proof::None => {}
        Proof::DiffieHellman => logins::diffie_hellman(stream, with.username, with.password)?,
        Proof::MsLogon => logins::ms_logon(stream, with.username, with.password)?,
        Proof::Challenge => {
            let challenge = wire::array(stream)?;
            send(stream, &response(with.password, challenge))?;
        }
        Proof::Login => {
            let (name, password) = (with.username.as_bytes(), with.password.as_bytes());
            let lengths = [name.len() as u32, password.len() as u32].map(u32::to_be_bytes);
            send(stream, &[&lengths.concat()[..], name, password].concat())?;
        }
    }
    // Before 3.8 no authentication has no result, unless it is one of VeNCrypt's encrypted types.
    let within_tls = picked == VENCRYPT && stream.encrypted();
    if proof != Proof::None || within_tls || version == Version::V3_8 {
        result(stream, version, proof)?;
    }
    send(stream, &[1])?;
    let (width, height) = (wire::u16(stream)?, wire::u16(stream)?);
    let _format: [u8; 16] = wire::array(stream)?;
    let length = wire::u32(stream)?;
    let name = wire::line(stream, length, MAX_LINE, MAX_LINE_READ)?;
    let mut unnamed = UTF8_CLIPBOARD.to_vec();
    if picked == TIGHT {
        // The messages and encodings the server has, all of them optional.
        let [a, b, c, _] = wire::array::<8>(stream).map(|counts| {
            let counts = counts.as_chunks().0;
            [0, 1, 2, 3].map(|i| u32::from(u16::from_be_bytes(counts[i])))
        })?;
        for _ in 0..a + b + c {
            let named: Capability = wire::array(stream)?;
            unnamed.retain(|one| *one != named);
        }
    }
    Ok(Init {
        width,
        height,
        name,
        utf8_clipboard: unnamed.is_empty(),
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
        return Err(Failure::TurnedAway(format!(
            "the server refused the connection: {}",
            reason(stream)?
        )));
    }
    let has_vencrypt = with.vencrypt && stream.can_encrypt() && offered.contains(&VENCRYPT);
    let login = [DIFFIE_HELLMAN, MS_LOGON]
        .into_iter()
        .find(|kind| offered.contains(kind));
    let picked = if has_vencrypt && version != Version::V3_3 {
        VENCRYPT
    } else if let Some(demand) = with.encrypted
        && !stream.encrypted()
    {
        match login {
            Some(_) if demand != Demand::Username || !with.weak_login => {
                return Err(demand.unmet(true));
            }
            Some(_) if !with.has_login() => return Err(no_login()),
            Some(kind) => kind,
            None => return Err(demand.unmet(false)),
        }
    } else if offered.contains(&TIGHT) {
        TIGHT
    } else if offered.contains(&NONE) {
        NONE
    } else if let Some(kind) = login
        && with.has_login()
        && stream.encrypted()
    {
        kind
    } else if offered.contains(&VNC_AUTHENTICATION) && !with.password.is_empty() {
        VNC_AUTHENTICATION
    } else if offered.contains(&VNC_AUTHENTICATION) {
        return Err(no_password());
    } else if login.is_some() {
        return Err(no_login());
    } else {
        let names: Vec<String> = offered.iter().copied().map(security_name).collect();
        return Err(Failure::Refused(format!(
            "the server offers no security type this client has, only {}",
            names.join(", ")
        )));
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
        return Err(Failure::TurnedAway(
            "the server refused VeNCrypt 0.2".into(),
        ));
    }
    let mut kinds = Vec::new();
    for _ in 0..wire::u8(stream)? {
        kinds.push(wire::u32(stream)?);
    }
    let has = |kind| kinds.contains(&kind);
    let (kind, proof) = if has(X509_NONE) {
        (X509_NONE, Proof::None)
    } else if has(X509_PLAIN) && with.has_login() {
        (X509_PLAIN, Proof::Login)
    } else if has(X509_VNC) && !with.password.is_empty() {
        (X509_VNC, Proof::Challenge)
    } else if has(X509_VNC) {
        return Err(no_password());
    } else if has(X509_PLAIN) {
        return Err(no_login());
    } else if with.encrypted.is_none()
        && let Some((kind, proof)) = in_the_clear(&kinds, with)
    {
        stream.stays_clear();
        // It starts at once, without a word on its encryption.
        send(stream, &kind.to_be_bytes())?;
        return Ok(proof);
    } else {
        return Err(Failure::Anonymous);
    };
    send(stream, &kind.to_be_bytes())?;
    if wire::u8(stream)? != 1 {
        return Err(Failure::Anonymous);
    }
    stream.encrypt()?;
    Ok(proof)
}

/// The type without encryption a server lists among VeNCrypt's own, as TigerVNC lists all it has.
/// Taken there it spares a second connection, which that server counts as another failed login.
fn in_the_clear(kinds: &[u32], with: &Credentials) -> Option<(u32, Proof)> {
    let has = |kind: u8| kinds.contains(&kind.into());
    if has(NONE) {
        Some((NONE.into(), Proof::None))
    } else if has(VNC_AUTHENTICATION) && !with.password.is_empty() {
        Some((VNC_AUTHENTICATION.into(), Proof::Challenge))
    } else {
        None
    }
}

/// Settle Tight's tunnel, of which there is none, and its way to prove who the client is.
fn tight(stream: &mut impl Stream, with: &Credentials) -> Result<Proof, Failure> {
    let tunnels = capabilities(stream)?;
    if !tunnels.is_empty() {
        if !tunnels.contains(&NO_TUNNEL) {
            return Err(Failure::Refused(
                "the server's Tight security asks for a tunnel this client does not have".into(),
            ));
        }
        send(stream, &NO_TUNNEL[..4])?;
    }
    let offered = capabilities(stream)?;
    let (picked, proof) = if offered.is_empty() {
        return Ok(Proof::None);
    } else if offered.contains(&TIGHT_NONE) {
        (TIGHT_NONE, Proof::None)
    } else if !offered.contains(&TIGHT_VNC) {
        let names: Vec<String> = offered
            .iter()
            .map(|kind| wire::printable(&String::from_utf8_lossy(&kind[4..])))
            .collect();
        return Err(Failure::Refused(format!(
            "the server's Tight security offers nothing this client has, only {}",
            names.join(", ")
        )));
    } else if with.password.is_empty() {
        return Err(no_password());
    } else {
        (TIGHT_VNC, Proof::Challenge)
    };
    send(stream, &picked[..4])?;
    Ok(proof)
}

/// Read a list of Tight's capabilities.
fn capabilities(stream: &mut impl Read) -> Result<Vec<Capability>, Failure> {
    let count = wire::u32(stream)?;
    if count > MAX_CAPABILITIES {
        return Err(Failure::Lost(format!(
            "the server listed {count} capabilities"
        )));
    }
    let list = (0..count).map(|_| wire::array(stream).map_err(Failure::Lost));
    list.collect()
}

fn no_login() -> Failure {
    Failure::Login("the server asks for a user name and a password, and one is not set".to_string())
}

fn no_password() -> Failure {
    Failure::Login("the server asks for a password and none is set".to_string())
}

/// A security type as the operator can look it up.
fn security_name(number: u8) -> String {
    let name = match number {
        5 | 6 => "RA2",
        18 => "TLS",
        19 => "VeNCrypt",
        20 => "SASL",
        33 | 35 | 36 => "Apple",
        _ => return format!("type {number}"),
    };
    format!("{name} ({number})")
}

/// Read the result of the security handshake. A server that hangs up over a login may well have
/// refused it.
fn result(stream: &mut impl Read, version: Version, proof: Proof) -> Result<(), Failure> {
    let status = wire::u32(stream).map_err(|why| match proof {
        Proof::None => Failure::Lost(why),
        _ => Failure::TurnedAway(format!("{why} in place of an answer to the login")),
    })?;
    if status == 0 {
        return Ok(());
    }
    let mut why = match (proof, status) {
        (_, 2) => "the server takes no more attempts for now",
        (Proof::Challenge, _) => "the server refused the password",
        (Proof::Login | Proof::DiffieHellman | Proof::MsLogon, _) => {
            "the server refused the user name or the password"
        }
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
        Proof::None => Failure::TurnedAway(why),
        _ => Failure::Login(why),
    })
}

/// Read why the server refused.
fn reason(stream: &mut impl Read) -> Result<String, String> {
    let length = wire::u32(stream)?;
    wire::line(stream, length, MAX_LINE, MAX_LINE_READ)
}

/// The answer to VNC authentication's challenge: its two blocks under DES, the key the password's
/// first eight bytes, padded with zeros.
fn response(password: &str, challenge: [u8; 16]) -> [u8; 16] {
    let mut key = [0; 8];
    for (key, byte) in key.iter_mut().zip(password.bytes()) {
        *key = byte;
    }
    let cipher = logins::vnc_des(key);
    let mut answer = challenge;
    for block in answer.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(block.into());
    }
    answer
}

pub fn send(stream: &mut impl Write, bytes: &[u8]) -> Result<(), String> {
    stream
        .write_all(bytes)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vnc::Trouble;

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
        /// How often VeNCrypt was left for a type without encryption.
        stayed_clear: std::cell::Cell<usize>,
    }

    impl Stream for Script<'_> {
        fn encrypted(&self) -> bool {
            self.clear.is_some()
        }

        fn stays_clear(&self) {
            self.stayed_clear.set(self.stayed_clear.get() + 1);
        }

        fn exposes(&self, _: Proof) {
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
            weak_login: false,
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
        // One that lists a type with a certificate all the same refuses it.
        let (opened, heard, clear) = shake_encrypted(&[258, 261, 2], &[&[0]], &with("", "pw"));
        assert_eq!((opened, clear), (Err(Failure::Anonymous), None));
        assert_eq!(heard, [VENCRYPT, 0, 2, 0, 0, 1, 5]);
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
        assert!(matches!(opened, Err(Failure::Certificate(_))), "{opened:?}");
        assert_eq!(heard.len(), 12, "the version alone");
    }

    #[test]
    fn a_login_without_encryption_is_taken_where_vencrypt_lists_it() {
        let init = init();
        let picked = |kind: u32| [&[VENCRYPT, 0, 2][..], &kind.to_be_bytes()].concat();
        let password = with("", "pw");
        let (opened, heard, clear) =
            shake_encrypted(&[258, 2], &[&CHALLENGE, OK, &init], &password);
        assert!(opened.is_ok(), "{opened:?}");
        assert_eq!((&heard[..7], clear), (&picked(2)[..], None));
        assert_eq!(heard[7..23], response("pw", CHALLENGE));

        let (opened, heard, _) = shake_encrypted(&[257, 1], &[OK, &init], &password);
        assert!(opened.is_ok(), "{opened:?}");
        assert_eq!(heard, [picked(1), vec![1]].concat());

        // One that speaks 3.7 has no result for it.
        let says = [b"RFB 003.007\n\x01\x13\0\x02\0\x01\0\0\0\x01", &init[..]].concat();
        let mut script = Script {
            says: &says,
            tls: true,
            ..Script::default()
        };
        assert_eq!(open(&mut script, &password).unwrap().name, "ab");

        // Not where the connection has to be encrypted, and not without a password for it.
        let demanding = Credentials {
            encrypted: Some(Demand::Certificate),
            ..password
        };
        for credentials in [demanding, with("", "")] {
            let (opened, heard, _) = shake_encrypted(&[258, 2], &[], &credentials);
            assert_eq!(opened, Err(Failure::Anonymous));
            assert_eq!(heard, [VENCRYPT, 0, 2]);
        }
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
            for (demand, kind) in [
                (Demand::Certificate, Trouble::Certificate),
                (Demand::Username, Trouble::Refused),
            ] {
                let (opened, heard, exposed) = shake(Some(demand));
                assert_eq!(Trouble::from(&opened.unwrap_err()), kind);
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
    fn a_connection_left_in_the_clear_is_told_with_and_without_a_password() {
        let shake = |kinds: [u8; 5], rest: &[&[u8]]| {
            let says = [b"RFB 003.008\n\x01\x13\0\x02\0", &kinds[..], &rest.concat()].concat();
            let mut script = Script {
                says: &says,
                tls: true,
                ..Script::default()
            };
            assert!(open(&mut script, &with("", "pw")).is_ok());
            (script.stayed_clear.get(), script.exposed.get())
        };
        let init = init();
        assert_eq!(shake([1, 0, 0, 0, NONE], &[OK, &init]), (1, 0));
        let answered = [&CHALLENGE[..], OK, &init];
        assert_eq!(shake([1, 0, 0, 0, VNC_AUTHENTICATION], &answered), (1, 1));
        let encrypted = [&[1u8][..], &CHALLENGE, OK, &init];
        assert_eq!(shake([1, 0, 0, 1, 5], &encrypted), (0, 0));
    }

    #[test]
    fn a_login_the_server_refuses_is_not_repeated() {
        let why = text("no");
        let (opened, _, _) =
            shake_encrypted(&[262], &[&[1], &[0, 0, 0, 1], &why], &with("me", "secret"));
        let refused = "the server refused the user name or the password: no";
        assert_eq!(opened, Err(Failure::Login(refused.into())));
        for credentials in [with("me", ""), with("", "secret")] {
            let (opened, heard, _) = shake_encrypted(&[262], &[], &credentials);
            assert!(matches!(opened, Err(Failure::Login(_))), "{opened:?}");
            assert_eq!(heard, [VENCRYPT, 0, 2]);
        }
    }

    /// The credentials of a user whose settings take a weak login.
    fn weak() -> Credentials<'static> {
        Credentials {
            encrypted: Some(Demand::Username),
            weak_login: true,
            ..with("me", "secret")
        }
    }

    /// Shake hands with a server of version 3.8 that says `parts` past it: how it went, what was
    /// heard past the version, and how often the password was about to be answered in the clear.
    fn shake_as(
        parts: &[&[u8]],
        credentials: &Credentials,
    ) -> (Result<Init, Failure>, Vec<u8>, usize) {
        let says = [b"RFB 003.008\n", &parts.concat()[..]].concat();
        let mut script = Script {
            says: &says,
            tls: true,
            ..Script::default()
        };
        let opened = open(&mut script, credentials);
        (opened, script.heard.split_off(12), script.exposed.get())
    }

    /// The parameters of a type 30 server and of a type 113 one, and the bytes they are answered.
    fn groups() -> [(u8, Vec<u8>, usize); 2] {
        let apple = [&[0, 5, 0, 128][..], &[0xfb; 128], &[0x31; 128]].concat();
        let ms = [5, 0xffff_ffff_ffff_ffc5, 77_u64].map(u64::to_be_bytes);
        [(DIFFIE_HELLMAN, apple, 256), (MS_LOGON, ms.concat(), 328)]
    }

    #[test]
    fn a_login_without_a_proven_server_takes_the_setting_for_it() {
        let init = init();
        for (kind, group, answered) in groups() {
            // Beside types a user name is not for, which are not picked.
            let parts: [&[u8]; 4] = [&[3, 1, 2, kind], &group, OK, &init];
            let (opened, heard, exposed) = shake_as(&parts, &weak());
            assert!(opened.is_ok(), "{opened:?}");
            assert_eq!((heard[0], heard.len()), (kind, 1 + answered + 1));
            assert!(!heard.windows(6).any(|part| part == b"secret"));
            assert_eq!(exposed, 1, "the operator is told");

            let off = Credentials {
                weak_login: false,
                ..weak()
            };
            let (opened, heard, exposed) = shake_as(&parts, &off);
            let why = opened.unwrap_err();
            assert!(matches!(&why, Failure::Refused(why) if why.contains("vnc_weak_login")));
            assert_eq!((heard.len(), exposed), (0, 0));

            let why = text("no");
            let parts: [&[u8]; 4] = [&[1, kind], &group, &[0, 0, 0, 1], &why];
            let refused = "the server refused the user name or the password: no";
            let opened = shake_as(&parts, &weak()).0;
            assert_eq!(opened, Err(Failure::Login(refused.into())));
        }
    }

    /// Someone between, who leaves VeNCrypt out of the list.
    #[test]
    fn a_weak_login_does_not_stand_in_for_encryption_the_server_is_known_to_have() {
        let init = init();
        for (kind, group, _) in groups() {
            let parts: [&[u8]; 4] = [&[1, kind], &group, OK, &init];
            for demand in [Demand::Certificate, Demand::Before] {
                let credentials = Credentials {
                    encrypted: Some(demand),
                    ..weak()
                };
                let (opened, heard, exposed) = shake_as(&parts, &credentials);
                assert!(opened.is_err(), "{demand:?}");
                assert_eq!((heard.len(), exposed), (0, 0), "{demand:?}");
            }
            // Beside VeNCrypt it is not picked.
            let parts: [&[u8]; 3] = [&[2, kind, VENCRYPT], b"\0\x02\0\x01\0\0\x01\x06\x01", OK];
            let (_, heard, exposed) = shake_as(&parts, &weak());
            assert_eq!((heard[0], exposed), (VENCRYPT, 0));
        }
        // No other type is taken with a user name, weak login or not.
        for offered in [&[1, 1][..], &[1, 2], &[1, TIGHT], &[2, 1, 2]] {
            let (opened, heard, _) = shake_as(&[offered, &CHALLENGE, OK, &init], &weak());
            assert!(matches!(opened, Err(Failure::Refused(_))), "{opened:?}");
            assert!(heard.is_empty(), "{offered:?}");
        }
    }

    #[test]
    fn a_login_within_an_encrypted_connection_needs_no_setting() {
        let init = init();
        for (kind, group, answered) in groups() {
            let says = [b"RFB 003.008\n\x02\x02", &[kind][..], &group, OK, &init].concat();
            let mut script = Script {
                says: &says,
                clear: Some(0),
                ..Script::default()
            };
            let credentials = Credentials {
                encrypted: Some(Demand::Username),
                ..with("me", "secret")
            };
            let opened = open(&mut script, &credentials);
            assert!(opened.is_ok(), "{opened:?}");
            assert_eq!(script.heard.len(), 12 + 1 + answered + 1);
            assert_eq!(script.exposed.get(), 0);
        }
    }

    #[test]
    fn a_login_whose_numbers_are_of_no_use_ends_the_connection() {
        let apple = |size: [u8; 2]| [&[1, DIFFIE_HELLMAN, 0, 5][..], &size, &[0; 2048]].concat();
        for size in [[0, 0], [0, 8], [0, 127], [2, 1], [0xff, 0xff]] {
            let (opened, heard, _) = shake_as(&[&apple(size)], &weak());
            assert!(matches!(opened, Err(Failure::Refused(_))), "{opened:?}");
            assert_eq!(heard, [DIFFIE_HELLMAN]);
        }
        for says in [
            apple([0, 128]),
            [&[1, MS_LOGON][..], &[0; 24]].concat(),
            vec![1, MS_LOGON, 7],
        ] {
            let (opened, heard, _) = shake_as(&[&says], &weak());
            assert!(matches!(opened, Err(Failure::Lost(_))), "{opened:?}");
            assert_eq!(heard.len(), 1);
        }
        let nobody = Credentials {
            encrypted: None,
            ..with("", "secret")
        };
        let (opened, heard, _) = shake_as(&[&[1, DIFFIE_HELLMAN]], &nobody);
        assert!(opened.unwrap_err().reason().contains("a user name and"));
        assert!(heard.is_empty());
    }

    /// A list of Tight's capabilities.
    fn list(capabilities: &[&[u8; 16]]) -> Vec<u8> {
        let count = (capabilities.len() as u32).to_be_bytes();
        let entries = capabilities.iter().flat_map(|entry| entry.iter());
        count.iter().chain(entries).copied().collect()
    }

    /// ServerInit as a server of Tight's security type sends it, naming one message and two
    /// encodings, with a bell behind it.
    fn tight_init() -> Vec<u8> {
        [&init()[..], &[0, 1, 0, 0, 0, 2, 0, 0], &[7; 48], &[2]].concat()
    }

    #[test]
    fn tights_security_leads_to_no_authentication_or_to_the_challenge() {
        let unix = b"\0\0\0\x81TGHTULGNAUTH";
        let other = b"\0\0\0\x01SICRSCHANNEL";
        let init = tight_init();
        // No tunnel and nothing to prove, or both picked from a list.
        let sessions: [(Vec<u8>, &[u8]); 3] = [
            ([list(&[]), list(&[])].concat(), &[]),
            (
                [list(&[]), list(&[unix, &TIGHT_NONE])].concat(),
                &[0, 0, 0, 1],
            ),
            (
                [list(&[other, &NO_TUNNEL]), list(&[&TIGHT_VNC, &TIGHT_NONE])].concat(),
                &[0, 0, 0, 0, 0, 0, 0, 1],
            ),
        ];
        for (lists, answers) in sessions {
            for version in [b"RFB 003.008\n", b"RFB 003.007\n"] {
                let result = if version[10] == b'8' { OK } else { &[] };
                let says = [version, &[1, TIGHT][..], &lists, result, &init].concat();
                let mut script = Script {
                    says: &says,
                    ..Script::default()
                };
                let opened = open(&mut script, &with("", "pw"));
                assert_eq!(opened.unwrap().name, "ab");
                assert_eq!(script.heard[12..], [&[TIGHT][..], answers, &[1]].concat());
                assert_eq!((script.says, script.exposed.get()), (&[2][..], 0));
            }
        }
        let lists = [list(&[&NO_TUNNEL]), list(&[unix, &TIGHT_VNC])].concat();
        let parts: [&[u8]; 5] = [&[1, TIGHT], &lists, &CHALLENGE, OK, &init];
        let (opened, heard, exposed) = shake_as(&parts, &with("", "pw"));
        assert!(opened.is_ok(), "{opened:?}");
        let answer = response("pw", CHALLENGE);
        assert_eq!(
            heard,
            [&[TIGHT, 0, 0, 0, 0, 0, 0, 0, 2][..], &answer, &[1]].concat()
        );
        assert_eq!(exposed, 1);
        assert_eq!(
            shake_as(&parts, &with("", "")).0,
            Err(no_password()),
            "none is made up"
        );
        // So is a server that has the challenge under its own number as well.
        let parts: [&[u8]; 5] = [&[2, 2, TIGHT], &lists, &CHALLENGE, OK, &init];
        assert_eq!(shake_as(&parts, &with("", "pw")).1, heard);
    }

    #[test]
    fn a_clipboard_in_utf_8_is_known_by_its_three_messages() {
        let [sends, takes, told] = UTF8_CLIPBOARD;
        let bell = *b"\0\0\0\x02STDVBELL____";
        for (named, has) in [
            (&[bell, sends, takes, told][..], true),
            (&[bell, sends, takes], false),
            (&[], false),
        ] {
            let counts = [0, named.len() as u8, 0, 0, 0, 0, 0, 0];
            let init = [&init()[..], &counts, named.as_flattened()].concat();
            let opened = shake_as(&[&[1, TIGHT], &[0; 8], OK, &init], &with("", "")).0;
            assert_eq!(opened.unwrap().utf8_clipboard, has);
        }
    }

    #[test]
    fn a_tight_security_of_nothing_known_or_without_end_is_refused() {
        let forged = b"\0\0\0\x01STDVnoauth__";
        for (lists, why) in [
            (list(&[b"\0\0\0\x01SICRSCHANNEL"]), "tunnel"),
            ([list(&[]), list(&[forged])].concat(), "only STDVnoauth__"),
            (vec![0xff; 4096], "4294967295 capabilities"),
            (
                [vec![0; 4], vec![0, 0, 0, 65], vec![0; 2048]].concat(),
                "65 cap",
            ),
            (list(&[&NO_TUNNEL])[..9].to_vec(), "closed"),
        ] {
            let opened = shake_as(&[&[1, TIGHT], &lists], &with("", "pw")).0;
            let refused = opened.unwrap_err();
            assert!(refused.reason().contains(why), "{refused:?}");
        }
        // The lists behind ServerInit may be as long as they can be said to be, and are not kept.
        let mut endless = [&init()[..], &[0xff; 8]].concat();
        endless.resize(4096, 0);
        let parts: [&[u8]; 4] = [&[1, TIGHT], &[0; 8], OK, &endless];
        let opened = shake_as(&parts, &with("", "")).0;
        assert!(opened.unwrap_err().reason().contains("closed"));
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
            Failure::Login(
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
        assert!(matches!(&refused, Failure::Login(why) if why.contains("password")));
        let refused = shake(&[b"RFB 003.008\n", &[2, 19, 200]], "pw")
            .0
            .unwrap_err();
        assert!(
            matches!(&refused, Failure::Refused(why) if why.contains("VeNCrypt (19), type 200")),
            "{refused:?}"
        );
    }

    #[test]
    fn a_server_that_turns_the_connection_away_has_refused_no_login() {
        let why = text("Too many connections");
        for (greeting, none) in [(b"RFB 003.008\n", &[0][..]), (b"RFB 003.003\n", &[0; 4])] {
            let refused = shake(&[greeting, none, &why], "").0.unwrap_err();
            assert_eq!(
                refused,
                Failure::TurnedAway(
                    "the server refused the connection: Too many connections".into()
                )
            );
        }
    }

    #[test]
    fn a_server_that_hangs_up_over_a_login_may_have_refused_it() {
        let asks: [&[u8]; 3] = [b"RFB 003.008\n", &[1, VNC_AUTHENTICATION], &CHALLENGE];
        let (before, heard) = shake(&asks[..2], "secret");
        assert!(matches!(before, Err(Failure::Lost(_))), "{before:?}");
        assert_eq!(heard.len(), 13);
        let (over, heard) = shake(&asks, "secret");
        assert!(matches!(over, Err(Failure::TurnedAway(_))), "{over:?}");
        assert_eq!(heard.len(), 13 + 16);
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
