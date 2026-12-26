/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The certificate WebTransport is served from, and the hashes a page pins it by.
//!
//! A page connects to a certificate its browser does not trust by naming the certificate's
//! SHA-256 hash (`serverCertificateHashes`), which browsers take only for an X.509v3
//! certificate with an ECDSA P-256 key that is valid for less than two weeks. The HTTPS
//! listener's certificate is neither, and the server cannot know whether a browser trusts it,
//! so WebTransport always has its own: made in memory as the port opens, never written, and
//! replaced as a page asks for the hashes once it is [`RENEW_EVERY`] old. Pages are told of the
//! next one for [`ON_ITS_WAY`] before it is served and of the one before for as long after, so a
//! page that read the hashes just before knows the certificate it meets, and none is told of more
//! than three.

use std::sync::Arc;

use aws_lc_rs::digest::{SHA256, digest};
use jiff::{SignedDuration, Timestamp};
use parking_lot::Mutex;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;

use crate::http::tls::{CertResolver, TlsError, provider, ymd};

/// How long a certificate is valid from its start, a day under the two weeks browsers allow.
const VALID: SignedDuration = SignedDuration::from_hours(13 * 24);
/// How far before now its validity starts, for a browser whose clock runs behind.
const BACKDATED: SignedDuration = SignedDuration::from_hours(24);
/// How old a certificate may grow before the next takes its place.
const RENEW_EVERY: SignedDuration = SignedDuration::from_hours(24);
/// How long a page may take from reading the hashes to its handshake: a new certificate is told
/// of for as long before it is served, or a page would meet one it was not told of.
const ON_ITS_WAY: SignedDuration = SignedDuration::from_secs(60);

/// One certificate's hash, when it was made, and until when it is sure to be valid.
#[derive(Clone, Copy, Debug)]
struct Pinned {
    hash: [u8; 32],
    from: Timestamp,
    until: Timestamp,
}

/// The certificate being served, and the ones on either side of it.
pub struct Certificates {
    pub resolver: Arc<CertResolver>,
    known: Mutex<Known>,
}

/// The certificates a page may meet between reading their hashes and its handshake.
struct Known {
    served: Pinned,
    /// The one pages are already told of, to be served next.
    next: Option<(CertifiedKey, Pinned)>,
    /// The one served before, and until when pages are still told of it.
    before: Option<(Pinned, Timestamp)>,
}

impl Certificates {
    pub fn new() -> Result<Certificates, TlsError> {
        let (key, served) = issue(Timestamp::now())?;
        Ok(Certificates {
            resolver: Arc::new(CertResolver::new(key)),
            known: Mutex::new(Known {
                served,
                next: None,
                before: None,
            }),
        })
    }

    /// The SHA-256 hashes, in lowercase hex, of the certificates a handshake may meet from now on.
    /// They are renewed here, as a page asks, and by no timer: however long nobody came or the
    /// machine slept, the first page is given a certificate that is valid.
    pub fn hashes(&self) -> Result<Vec<String>, TlsError> {
        self.hashes_at(Timestamp::now())
    }

    fn hashes_at(&self, now: Timestamp) -> Result<Vec<String>, TlsError> {
        let mut known = self.known.lock();
        let expired = known.served.until <= now;
        let told = |next: &mut (CertifiedKey, Pinned)| now >= next.1.from + ON_ITS_WAY;
        if let Some((key, next)) = known.next.take_if(|next| expired || told(next)) {
            self.resolver.swap(key);
            known.before = Some((known.served, now + ON_ITS_WAY));
            known.served = next;
        }
        if known.served.until <= now {
            let (key, new) = issue(now)?;
            self.resolver.swap(key);
            known.served = new;
        } else if known.next.is_none() && now >= known.served.from + RENEW_EVERY {
            known.next = Some(issue(now)?);
        }
        let before = known
            .before
            .filter(|(p, told)| p.until > now && *told > now);
        known.before = before;
        let before = before.map(|(p, _)| p);
        let next = known.next.as_ref().map(|(_, p)| *p);
        let hex = |p: Pinned| p.hash.iter().map(|b| format!("{b:02x}")).collect();
        let all = [before, Some(known.served), next];
        Ok(all.into_iter().flatten().map(hex).collect())
    }
}

/// A new certificate valid around `now`. It names `localhost`, which no browser compares: a
/// pinned hash stands in for the name.
fn issue(now: Timestamp) -> Result<(CertifiedKey, Pinned), TlsError> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])?;
    // Whole days, which is what rcgen's dates are.
    let start = ymd(now - BACKDATED);
    let end = ymd(now - BACKDATED + VALID);
    params.not_before = rcgen::date_time_ymd(start.0, start.1, start.2);
    params.not_after = rcgen::date_time_ymd(end.0, end.1, end.2);
    // Midnight of its last day at the latest.
    let until = now - BACKDATED + VALID - SignedDuration::from_hours(24);
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    let serial: [u8; 16] = rand::random();
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&key)?.der().clone();
    let mut hash = [0; 32];
    hash.copy_from_slice(digest(&SHA256, &cert).as_ref());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let key = CertifiedKey::from_der(vec![cert], key, &provider())?;
    let from = now;
    Ok((key, Pinned { hash, from, until }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DER certificate's validity, as the two `UTCTime`s `yymmddhhmmssZ` it holds.
    fn validity(der: &[u8]) -> (Timestamp, Timestamp) {
        let mut times = der
            .windows(15)
            .filter(|w| w[0] == 0x17 && w[1] == 13 && w[14] == b'Z')
            .map(|w| {
                let text = std::str::from_utf8(&w[2..14]).unwrap();
                let part = |at: usize| &text[at..at + 2];
                format!(
                    "20{}-{}-{}T{}:{}:{}Z",
                    part(0),
                    part(2),
                    part(4),
                    part(6),
                    part(8),
                    part(10)
                )
                .parse()
                .unwrap()
            });
        (times.next().unwrap(), times.next().unwrap())
    }

    #[test]
    fn the_certificate_is_one_browsers_take_by_its_hash() {
        // Every hour of a day: the dates are whole days, whatever the moment.
        for hour in 0..24 {
            let now = Timestamp::now() + SignedDuration::from_hours(hour);
            let (key, pinned) = issue(now).unwrap();
            let der = &key.cert[0];
            let (from, until) = validity(der);
            assert!(until.duration_since(from) < SignedDuration::from_hours(14 * 24));
            assert!(from < now && now < pinned.until && pinned.until <= until);
            let renewed = now + RENEW_EVERY;
            assert!(
                pinned.until > renewed,
                "still pinned when the next is served"
            );
            assert_eq!(pinned.hash, digest(&SHA256, der).as_ref());
            // The uncompressed P-256 point's header: id-ecPublicKey, prime256v1.
            let p256 = [0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
            assert!(der.windows(p256.len()).any(|w| w == p256));
        }
    }

    /// The hash of the certificate a handshake meets now.
    fn served(certificates: &Certificates) -> String {
        let hash = digest(&SHA256, &certificates.resolver.current().cert[0]);
        hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_day_old_certificate_is_replaced_by_one_every_page_was_told_of() {
        let certificates = Certificates::new().unwrap();
        let (now, day) = (Timestamp::now(), SignedDuration::from_hours(24));
        let second = SignedDuration::from_secs(1);
        let at = |when| certificates.hashes_at(when).unwrap();
        let first = at(now);
        assert_eq!(at(now + day - second), first);
        // The next one is told of before it is met, by a page that read the hashes just before too.
        let made = now + day + second;
        let both = at(made);
        assert_eq!((both.len(), &both[0]), (2, &first[0]));
        assert_ne!(both[1], first[0]);
        assert_eq!(at(made + ON_ITS_WAY - second), both);
        assert_eq!(served(&certificates), first[0]);
        // Once served, the one before is told of for as long as a page may be on its way.
        assert_eq!(at(made + ON_ITS_WAY), both);
        assert_eq!(served(&certificates), both[1]);
        assert_eq!(at(made + ON_ITS_WAY + ON_ITS_WAY), both[1..]);
    }

    /// However often pages ask, over a month: at most three hashes, the one met among them and
    /// among those of a page that asked up to a minute before, and never one about to expire.
    #[test]
    fn pages_are_told_of_three_certificates_at_most() {
        let certificates = Certificates::new().unwrap();
        let start = Timestamp::now();
        let mut told: Vec<(Timestamp, Vec<String>)> = Vec::new();
        for seconds in (0..31 * 24 * 3600)
            .step_by(1201)
            .flat_map(|s| [s, s + 31, s + 59])
        {
            let now = start + SignedDuration::from_secs(seconds);
            let hashes = certificates.hashes_at(now).unwrap();
            assert!((1..=3).contains(&hashes.len()));
            told.retain(|(at, _)| now.duration_since(*at) < ON_ITS_WAY);
            told.push((now, hashes));
            let met = served(&certificates);
            assert!(told.iter().all(|(_, hashes)| hashes.contains(&met)));
            let left = certificates.known.lock().served.until.duration_since(now);
            assert!(left > SignedDuration::from_hours(9 * 24), "{left}");
        }
    }

    #[test]
    fn a_server_nobody_came_to_hands_out_a_valid_certificate_at_the_first_visit() {
        let day = SignedDuration::from_hours(24);
        for (due, days) in [
            (false, 11),
            (false, 12),
            (false, 14),
            (true, 3),
            (true, 14),
            (true, 40),
        ] {
            let certificates = Certificates::new().unwrap();
            let start = Timestamp::now();
            if due {
                // A next one was made, and nobody asked again.
                assert_eq!(certificates.hashes_at(start + day).unwrap().len(), 2);
            }
            let now = start + days * day;
            let hashes = certificates.hashes_at(now).unwrap();
            assert!(hashes.contains(&served(&certificates)));
            let until = certificates.known.lock().served.until;
            assert!(until > now, "after {days} days");
            // What it was told of still holds as it arrives.
            let later = certificates.hashes_at(now + ON_ITS_WAY).unwrap();
            assert!(hashes.contains(&served(&certificates)), "{later:?}");
        }
    }
}
