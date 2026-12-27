/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A document at an address the server names, as that of its catalog of apps.
//!
//! The request goes out from this device, which reaches what the server does not: the programs that
//! listen on it, and the router and the printers of its network. So it goes without a login, over
//! HTTPS, and to a place on the internet; none other is even connected to. A name is looked up once,
//! by the connection itself, so that it cannot lead elsewhere after it was judged.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::vec::IntoIter;

use bytes::Bytes;
use http_body_util::Full;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::rt::TokioExecutor;
use tower_service::Service;
use url::{Host, Url};

use crate::tls::build_rustls_client_config;
use crate::types::{ClientCoreError, Result, TlsPolicy};

/// A client that connects to places on the internet alone.
pub(super) type Abroad = Client<HttpsConnector<HttpConnector<Names>>, Full<Bytes>>;

const AT_HOME: &str = "it leads to this device or its network, not to the internet";

/// The client that may be sent to `url`.
///
/// # Errors
///
/// Where `url` is without HTTPS, or an address that is not on the internet.
pub(super) fn client_for(url: &Url) -> Result<Abroad> {
    let refused = |why| ClientCoreError::InvalidUrl(format!("{url} is not asked: {why}"));
    let ip = match url.host() {
        _ if url.scheme() != "https" => return Err(refused("it is no address with https")),
        None => return Err(refused("it names no host")),
        Some(Host::Domain(_)) => None,
        Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
    };
    if ip.is_some_and(|ip| !is_abroad(ip)) {
        return Err(refused(AT_HOME));
    }
    let host = url.host_str().unwrap_or_default();
    let tls = build_rustls_client_config(&TlsPolicy::SystemRoots, host)?;
    let mut http = HttpConnector::new_with_resolver(Names(GaiResolver::new()));
    http.enforce_http(false);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config((*tls).clone())
        .https_only()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

/// The system's names, as far as they lead to the internet.
#[derive(Clone, Debug)]
pub(super) struct Names(GaiResolver);

impl Service<Name> for Names {
    type Response = IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let found = self.0.call(name);
        Box::pin(async move {
            let mut places: Vec<_> = found.await?.collect();
            places.retain(|place| is_abroad(place.ip()));
            if places.is_empty() {
                return Err(io::Error::other(AT_HOME));
            }
            Ok(places.into_iter())
        })
    }
}

/// Whether an address is one on the internet, and none of this device or of a network of its own.
fn is_abroad(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(ip) => {
            let from = |high: u16, low: u16| Ipv4Addr::from(u32::from(high) << 16 | u32::from(low));
            match (ip.to_ipv4(), ip.segments()) {
                (Some(within), _) => within,
                // An IPv4 address, by way of a network's translator or of a tunnel
                (None, [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..]) => {
                    from(high, low)
                }
                (None, [head, ..]) => {
                    let of_a_site = head & 0xffc0 == 0xfec0;
                    return !(ip.is_multicast()
                        || ip.is_unique_local()
                        || ip.is_unicast_link_local()
                        || of_a_site);
                }
            }
        }
    };
    let [first, second, ..] = ip.octets();
    let of_a_provider = first == 100 && second & 0xc0 == 64;
    !(first == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || of_a_provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_of_this_device_or_its_network_is_not_abroad() {
        let judged = |ip: &str| is_abroad(ip.parse().expect("an address"));
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "224.0.0.251",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:192.168.1.1",
            "64:ff9b::c0a8:101",
            "2002:c0a8:101::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::fb",
        ] {
            assert!(!judged(ip), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "185.199.108.133",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
            "2606:4700:4700::1111",
        ] {
            assert!(judged(ip), "{ip}");
        }
    }

    #[test]
    fn a_client_is_made_for_https_on_the_internet_alone() {
        let made = |url: &str| client_for(&Url::parse(url).expect("a URL")).is_ok();
        assert!(made("https://apps.example/metadata.yml"));
        assert!(made("https://1.1.1.1/metadata.yml"));
        for url in [
            "http://apps.example/metadata.yml",
            "https://192.168.1.1/metadata.yml",
            "https://2130706433/metadata.yml",
            "https://[::1]:8443/metadata.yml",
        ] {
            assert!(!made(url), "{url}");
        }
    }

    #[tokio::test]
    async fn a_name_that_leads_home_is_not_connected_to() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("its address").port();
        let url = Url::parse(&format!("https://localhost:{port}/")).expect("a URL");
        let asked = client_for(&url).expect("a name says nothing yet");
        let uri = url.as_str().parse().expect("a URI");
        let why = asked.get(uri).await.expect_err("refused");
        assert!(format!("{why:?}").contains(AT_HOME), "{why:?}");
        let nobody = listener.accept().expect_err("nobody came");
        assert_eq!(nobody.kind(), io::ErrorKind::WouldBlock);
    }
}
