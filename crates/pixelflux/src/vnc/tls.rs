/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! TLS over the connection to a server, for `wss://` and for VeNCrypt, by rustls (the `tls`
//! feature; `no_tls` stands in for a build without it).
//!
//! The server proves who it is or the connection ends: its certificate is for the host the URL
//! names and leads to a root this system trusts, or it is the one certificate the settings pin
//! ([`Trust`]), whatever name, issuer, or dates that one has. A machine's console often has a
//! certificate it signed itself, so a refusal names the fingerprint to pin, which is worth
//! comparing with the server's own before it is.
//!
//! One TLS state serves the two threads of a connection. It is locked for the time it takes to
//! turn bytes into records and back, never while the socket is waited for, so a key leaves while
//! the reader waits. Records reach the socket in the order they were made because a writer holds
//! the socket's lock from before it makes them.

use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error, OtherError,
    RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};

use super::handshake::Failure;
use super::transport::Heard;

/// Whether this build has TLS.
pub const AVAILABLE: bool = true;

/// Plain bytes asked of a connection at a time.
const READ_BUFFER: usize = 64 * 1024;

/// The SHA-256 of a certificate, by which one is pinned.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Fingerprint([u8; 32]);

impl Fingerprint {
    fn of(certificate: &CertificateDer<'_>) -> Self {
        Self(Sha256::digest(certificate).into())
    }

    /// Read 64 hexadecimal digits, with colons or spaces between them or not.
    fn parse(text: &str) -> Option<Self> {
        let digits: Vec<u8> = text
            .chars()
            .filter(|c| !matches!(c, ':' | ' '))
            .map(|c| c.to_digit(16).map(|digit| digit as u8))
            .collect::<Option<_>>()?;
        let digits: [u8; 64] = digits.try_into().ok()?;
        let mut bytes = [0; 32];
        for (byte, [high, low]) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = high << 4 | low;
        }
        Some(Self(bytes))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            let colon = if i == 0 { "" } else { ":" };
            write!(f, "{colon}{byte:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Which certificate a server may show, and whether it has to show one.
#[derive(Clone, Debug, Default)]
pub struct Trust {
    pinned: Option<Fingerprint>,
    demanded: bool,
}

impl Trust {
    /// Trust the certificate of the SHA-256 fingerprint `wanted` alone, or what the system trusts,
    /// where `wanted` is empty or, if the server has to show one, `trusted`.
    pub fn new(wanted: &str) -> Result<Self, String> {
        let wanted = wanted.trim();
        let pinned = if wanted.is_empty() || wanted.eq_ignore_ascii_case("trusted") {
            None
        } else {
            Some(Fingerprint::parse(wanted).ok_or(
                "the VNC server's certificate is pinned by its SHA-256 fingerprint, 64 hexadecimal digits, or is \
                 any this system trusts with the word trusted",
            )?)
        };
        Ok(Self {
            pinned,
            demanded: !wanted.is_empty(),
        })
    }

    /// Whether the server has to show a certificate, without which nothing may be sent then.
    pub fn demanded(&self) -> bool {
        self.demanded
    }

    fn config(&self) -> Result<ClientConfig, String> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let known = match self.pinned {
            Some(pinned) => Known::Pinned(pinned),
            None => {
                let mut roots = RootCertStore::empty();
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                let roots = Arc::new(roots);
                let verifier =
                    WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build();
                verifier.map_or(Known::Nothing, Known::Roots)
            }
        };
        let verifier = Arc::new(Verifier {
            known,
            provider: provider.clone(),
        });
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Ok(config)
    }
}

/// What a server's certificate is held against.
#[derive(Debug)]
enum Known {
    Pinned(Fingerprint),
    Roots(Arc<WebPkiServerVerifier>),
    /// The system trusts no root.
    Nothing,
}

/// Checks a server's certificate, and says how to trust one it refuses.
#[derive(Debug)]
struct Verifier {
    known: Known,
    provider: Arc<CryptoProvider>,
}

/// Why a certificate was refused, as the operator reads it.
#[derive(Debug)]
struct Untrusted(String);

impl fmt::Display for Untrusted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Untrusted {}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let shown = Fingerprint::of(end_entity);
        let why = match &self.known {
            Known::Pinned(pinned) if *pinned == shown => {
                return Ok(ServerCertVerified::assertion());
            }
            Known::Pinned(_) => "it is not the one pinned".to_string(),
            Known::Nothing => "this system has no roots to check it against".to_string(),
            Known::Roots(roots) => {
                let checked = roots.verify_server_cert(
                    end_entity,
                    intermediates,
                    server_name,
                    ocsp_response,
                    now,
                );
                match checked {
                    Ok(verified) => return Ok(verified),
                    Err(Error::InvalidCertificate(why)) => why.to_string(),
                    Err(e) => e.to_string(),
                }
            }
        };
        let why = Untrusted(format!(
            "the server's certificate is not trusted: {why}. Its SHA-256 fingerprint, to pin it \
             if the server's own is the same: {shown}"
        ));
        let why = CertificateError::Other(OtherError(Arc::new(why)));
        Err(Error::InvalidCertificate(why))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

/// What both halves of a connection share.
struct Session {
    /// Locked before `tls` where both are held.
    to: Mutex<TcpStream>,
    tls: Mutex<ClientConnection>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    /// Send `plain` and whatever records are waiting.
    fn send(&self, mut to: MutexGuard<'_, TcpStream>, plain: &[u8]) -> io::Result<()> {
        let mut records = Vec::with_capacity(plain.len() + 64);
        let mut tls = lock(&self.tls);
        tls.writer().write_all(plain)?;
        while tls.wants_write() {
            tls.write_tls(&mut records)?;
        }
        drop(tls);
        to.write_all(&records)
    }
}

/// The plain bytes from the server.
pub struct Reading {
    from: BufReader<Heard>,
    session: Arc<Session>,
}

impl Read for Reading {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            match lock(&self.session.tls).reader().read(bytes) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                read => return read,
            }
            let records = self.from.fill_buf()?;
            let mut tls = lock(&self.session.tls);
            let used = tls.read_tls(&mut &records[..])?;
            let taken = tls.process_new_packets();
            let owes = tls.wants_write();
            drop(tls);
            self.from.consume(used);
            taken.map_err(io::Error::other)?;
            // Where another thread writes, what is owed goes with it.
            if owes && let Ok(to) = self.session.to.try_lock() {
                self.session.send(to, &[])?;
            }
        }
    }
}

/// Takes the plain bytes to the server.
#[derive(Clone)]
pub struct Writing(Arc<Session>);

impl Write for Writing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.send(lock(&self.0.to), bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Shake hands over a connection with the server that `host` names, and give its two halves.
pub fn wrap(
    mut from: BufReader<Heard>,
    mut to: TcpStream,
    host: &str,
    trust: &Trust,
) -> Result<(BufReader<Reading>, Writing), Failure> {
    let config = trust.config().map_err(Failure::Refused)?;
    let name = ServerName::try_from(host.to_string())
        .map_err(|_| Failure::Refused(format!("{host:?} is no name a certificate can have")))?;
    let mut tls = ClientConnection::new(Arc::new(config), name)
        .map_err(|e| Failure::Refused(format!("TLS: {e}")))?;
    tls.set_buffer_limit(None);
    let broken = |e: io::Error| Failure::Lost(format!("TLS handshake: {e}"));
    while tls.is_handshaking() || tls.wants_write() {
        while tls.wants_write() {
            tls.write_tls(&mut to).map_err(broken)?;
        }
        if !tls.is_handshaking() {
            break;
        }
        let records = from.fill_buf().map_err(broken)?;
        if records.is_empty() {
            return Err(broken(ErrorKind::UnexpectedEof.into()));
        }
        let used = tls.read_tls(&mut &records[..]).map_err(broken)?;
        from.consume(used);
        if let Err(e) = tls.process_new_packets() {
            // The alert that tells the server why; it may not listen any more.
            let _ = tls.write_tls(&mut to);
            return Err(match e {
                Error::InvalidCertificate(CertificateError::Other(OtherError(why))) => {
                    Failure::Certificate(why.to_string())
                }
                e => Failure::Lost(format!("TLS handshake: {e}")),
            });
        }
    }
    let session = Arc::new(Session {
        to: Mutex::new(to),
        tls: Mutex::new(tls),
    });
    let from = Reading {
        from,
        session: session.clone(),
    };
    Ok((
        BufReader::with_capacity(READ_BUFFER, from),
        Writing(session),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fingerprint_is_read_as_the_tools_that_show_one_write_it() {
        let shown = Fingerprint::of(&CertificateDer::from(b"abc".to_vec()));
        let text = "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:\
                    B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD";
        assert_eq!(shown.to_string(), text);
        for text in [text.to_string(), text.replace(':', "").to_lowercase()] {
            assert_eq!(Fingerprint::parse(&text), Some(shown), "{text}");
        }
        for text in ["", "BA:78", &text[1..], &format!("{text}00"), "x"] {
            assert_eq!(Fingerprint::parse(text), None, "{text}");
        }
        let of = |wanted| {
            let trust: Trust = Trust::new(wanted).unwrap();
            (trust.pinned.is_some(), trust.demanded())
        };
        assert_eq!(of(" "), (false, false));
        assert_eq!(of(text), (true, true));
        assert_eq!(of("trusted"), (false, true));
        assert!(Trust::new("sha256").is_err());
    }
}
