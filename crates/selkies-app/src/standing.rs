/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which server a word of the user's that stands from one session to the next is for.
//!
//! Such a word lets a server do something without asking again, so it is kept only for a server that no
//! other can pass for ([`Server`]): by its whole address, scheme and path included, as several may
//! share a host, and by its certificate where the user trusted that by hand.
//!
//! - Over plain HTTP anybody on the way can answer in a server's place, so none is known there.
//! - A certificate the system's roots accept vouches for the name, and the address is enough.
//! - A loopback address names whatever listens there just now: a forwarded port leads to one server
//!   today and to another tomorrow. What a server says of itself does not tell them apart, since it has
//!   no name of its own but its title, which is the same for most and anybody's to choose. There only
//!   the certificate the user trusted does, and what is done by the word is done with the server that
//!   shows that one and no other ([`Server::alone`]), whatever the system's roots accept.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use selkies_client_core::http::parse_base_endpoint;
use selkies_client_core::tls::normalize_sha256_pin;
use selkies_client_core::{ClientConfig, TlsPolicy};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// A server that no other can pass for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Server {
    /// Its scheme, host, port, and path.
    pub address: String,
    /// The fingerprint of its certificate, where the user trusted that by hand.
    pub certificate: Option<String>,
}

/// The address of the server at `endpoint`, however its scheme and its end are written.
pub fn address_of(endpoint: &str) -> Option<String> {
    let (base, path, host) = parse_base_endpoint(endpoint).ok()?;
    Some(format!("{}://{host}{path}", base.scheme()))
}

/// Whether an address names this machine, and so whatever listens or is forwarded there. The address
/// that stands for all of a machine's own is taken to it as well.
fn is_loopback(base: &Url) -> bool {
    let loops = |ip: IpAddr| ip.is_loopback() || ip.is_unspecified();
    match base.host() {
        None => true,
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => loops(ip.into()),
        Some(Host::Ipv6(ip)) => loops(ip.into()) || mapped(ip).is_some_and(loops),
    }
}

/// The ends of names that are given out within a network and lead to nothing outside it.
const OWN_NAMES: [&str; 4] = [".local", ".lan", ".home.arpa", ".internal"];

/// Whether an address is of this machine or of the network it is in, a private one between machines
/// included, so that what is sent there does not cross the internet.
pub fn is_near(address: &str) -> bool {
    // A provider's own range, which networks between one's own machines use as well.
    let is_shared = |ip: Ipv4Addr| ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
    let near = |ip: Ipv4Addr| ip.is_private() || ip.is_link_local() || is_shared(ip);
    let Ok(url) = Url::parse(address) else {
        return false;
    };
    match url.host() {
        None => false,
        Some(_) if is_loopback(&url) => true,
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            !name.contains('.') || OWN_NAMES.iter().any(|end| name.ends_with(end))
        }
        Some(Host::Ipv4(ip)) => near(ip),
        Some(Host::Ipv6(ip)) => match ip.to_ipv4_mapped() {
            Some(ip) => near(ip),
            None => ip.is_unique_local() || ip.is_unicast_link_local(),
        },
    }
}

fn mapped(ip: Ipv6Addr) -> Option<IpAddr> {
    ip.to_ipv4_mapped().map(IpAddr::V4)
}

impl Server {
    /// The server a session with `config` is with, or `None` where another could pass for it.
    pub fn of(config: &ClientConfig) -> Option<Self> {
        let (base, _, host) = parse_base_endpoint(&config.endpoint).ok()?;
        if base.scheme() != "https" {
            return None;
        }
        let trusted = match config.effective_tls_policy() {
            TlsPolicy::SystemRoots => None,
            TlsPolicy::Tofu { store } => store.get_pin(&host),
            TlsPolicy::PinnedSha256(pin) => Some(pin),
        };
        let certificate = trusted.as_deref().and_then(normalize_sha256_pin);
        if certificate.is_none() && (trusted.is_some() || is_loopback(&base)) {
            return None;
        }
        Some(Self {
            address: address_of(&config.endpoint)?,
            certificate,
        })
    }

    /// `config` for this server and no other that answers at its address.
    pub fn alone(&self, config: &ClientConfig) -> ClientConfig {
        let mut config = config.clone();
        let base = parse_base_endpoint(&config.endpoint);
        if let Some(certificate) = &self.certificate
            && base.is_ok_and(|(base, ..)| is_loopback(&base))
        {
            config.tls_policy = TlsPolicy::PinnedSha256(certificate.clone());
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use selkies_client_core::{MemoryPinStore, TlsPinStore};

    use super::*;

    #[test]
    fn an_address_of_the_users_own_network_is_told_from_one_across_the_internet() {
        for near in [
            "localhost",
            "work.localhost",
            "127.0.0.1:8080",
            "127.9.9.9",
            "[::1]:8080",
            "[::ffff:127.0.0.1]",
            "10.0.0.7:8080",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.20",
            "169.254.3.4",
            "100.64.0.1",
            "100.127.255.255",
            "[fd12:3456::1]",
            "[fe80::1]",
            "[::ffff:192.168.1.20]",
            "workshop",
            "workshop.:8080",
            "workshop.local",
            "Workshop.LAN",
            "workshop.home.arpa",
            "workshop.corp.internal/desk",
        ] {
            assert!(is_near(&format!("http://{near}")), "{near}");
        }
        for far in [
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "[2001:db8::1]",
            "[::ffff:8.8.8.8]",
            "desk.example",
            "desk.example:8080",
            "local.example",
            "desk.notlocal",
            "workshop.local.desk.example",
            "desk.example/workshop.local",
            "workshop.local@desk.example",
        ] {
            assert!(!is_near(&format!("http://{far}")), "{far}");
        }
        assert!(!is_near("workshop"), "what is no address is nobody's");
    }

    /// A session with `endpoint`, whose user trusted `pins` by hand.
    fn session(endpoint: &str, pins: &[(&str, char)]) -> ClientConfig {
        let store = MemoryPinStore::new();
        for (host, digit) in pins {
            store.set_pin(host, print(*digit));
        }
        let mut config = ClientConfig::new(endpoint);
        config.tls_policy = TlsPolicy::Tofu {
            store: Arc::new(store),
        };
        config
    }

    fn print(digit: char) -> String {
        format!("sha256:{}", digit.to_string().repeat(64))
    }

    #[test]
    fn a_server_is_known_by_its_whole_address_and_the_certificate_trusted_for_it() {
        let of = |endpoint: &str, pins: &[(&str, char)]| Server::of(&session(endpoint, pins));
        let plain = of("https://desk.example/team", &[]).expect("vouched for by its name");
        assert_eq!(plain.address, "https://desk.example:443/team");
        assert_eq!(plain.certificate, None);
        // The same one, written otherwise.
        for same in [
            "https://DESK.example:443/team/",
            "wss://desk.example/team/websockets",
            "https://me:secret@desk.example/team?token=abc#top",
        ] {
            assert_eq!(of(same, &[]).as_ref(), Some(&plain), "{same}");
        }
        for other in [
            "https://desk.example/",
            "https://desk.example/team2",
            "https://desk.example/TEAM",
            "https://desk.example:8443/team",
            "https://desk.example.net/team",
        ] {
            assert_ne!(of(other, &[]), Some(plain.clone()), "{other}");
        }
        let pinned = of("https://desk.example/team", &[("desk.example:443", 'a')]);
        assert_eq!(pinned.clone().expect("known").certificate, Some(print('a')));
        assert_ne!(pinned, Some(plain));
        let changed = of("https://desk.example/team", &[("desk.example:443", 'b')]);
        assert_ne!(pinned, changed);
        // The one trusted for another port says nothing.
        let elsewhere = of("https://desk.example/team", &[("desk.example:8443", 'a')]);
        assert_eq!(elsewhere.expect("known").certificate, None);
    }

    #[test]
    fn no_server_is_known_over_plain_http_or_at_a_loopback_address_without_its_certificate() {
        for endpoint in [
            "http://desk.example/",
            "ws://desk.example/websockets",
            "http://127.0.0.1:8080/",
            "http://localhost:8080/",
            "ftp://desk.example/",
            "not an address",
        ] {
            let pins = [
                ("desk.example:80", 'a'),
                ("127.0.0.1:8080", 'a'),
                ("localhost:8080", 'a'),
            ];
            assert_eq!(Server::of(&session(endpoint, &pins)), None, "{endpoint}");
        }
        for host in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "localhost",
            "LocalHost.",
            "desk.localhost",
            "[::1]",
            "[::]",
            "[::ffff:127.0.0.1]",
        ] {
            let endpoint = format!("https://{host}:8443/");
            assert_eq!(Server::of(&session(&endpoint, &[])), None, "{host}");
            // By its address alone, though the system's roots may accept what is shown there.
            assert_eq!(Server::of(&ClientConfig::new(&endpoint)), None, "{host}");
            let mut config = ClientConfig::new(&endpoint);
            config.tls_fingerprint = Some(print('a'));
            let one = Server::of(&config).expect("known by its certificate");
            config.tls_fingerprint = Some(print('b'));
            assert_ne!(Server::of(&config), Some(one), "{host}");
        }
        let mut config = ClientConfig::new("https://desk.example/");
        config.tls_fingerprint = Some("no fingerprint".to_owned());
        assert_eq!(Server::of(&config), None);
    }

    #[test]
    fn what_a_standing_word_does_is_done_with_the_server_it_is_for() {
        let config = session("https://127.0.0.1:8443/", &[("127.0.0.1:8443", 'a')]);
        let server = Server::of(&config).expect("known by its certificate");
        // The session itself would take one that the system's roots accept as well.
        assert!(matches!(
            config.effective_tls_policy(),
            TlsPolicy::Tofu { .. }
        ));
        match server.alone(&config).effective_tls_policy() {
            TlsPolicy::PinnedSha256(pin) => assert_eq!(pin, print('a')),
            other => panic!("another may answer: {other:?}"),
        }
        // Elsewhere the roots vouch for the name, and a certificate may be renewed under them.
        let config = session("https://desk.example/", &[("desk.example:443", 'a')]);
        let server = Server::of(&config).expect("known");
        let policy = server.alone(&config).effective_tls_policy();
        assert!(matches!(policy, TlsPolicy::Tofu { .. }));
    }
}
