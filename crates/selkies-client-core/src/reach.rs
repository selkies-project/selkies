/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where a connection may lead.
//!
//! A server names addresses that this client then connects to: that of its catalog of apps, and, of a
//! SealSkin server, those of the sessions it starts. Such a request goes out from this device, which
//! reaches what the server does not: the programs that listen on it, and the router and the printers
//! of its network. So a server on the internet has this client connect to places on the internet
//! alone ([`Reach::Abroad`]), whatever it names. One that is itself on this device or its network is
//! there already, and what counts is the address it answered from, not its name ([`Reach::of`]).
//!
//! The address that is connected to is judged, and not the text that led to it. A name is looked up
//! once, by the connection itself, so that it cannot lead elsewhere after it was judged. No request of
//! this client follows a redirect, and none goes by a proxy but one that takes over the device's
//! network as a whole: the addresses of 198.18.0.0/15 that such a one gives to names pass for places on
//! the internet.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::vec::IntoIter;

use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tower_service::Service;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const AT_HOME: &str = "it leads to this device or its network, not to the internet";

/// What a connection may lead to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// Any address, as its user gave it.
    #[default]
    Anywhere,
    /// Places on the internet, as somebody there named it.
    Abroad,
}

impl Reach {
    /// What a server that answered from `ip` may name.
    #[must_use]
    pub fn of(ip: Option<IpAddr>) -> Self {
        if ip.is_some_and(|ip| !is_abroad(ip) || is_here(ip)) {
            Self::Anywhere
        } else {
            Self::Abroad
        }
    }

    /// The `places` that `host` may be connected at.
    ///
    /// # Errors
    ///
    /// Where there are none left, of the kind [`io::ErrorKind::PermissionDenied`].
    fn among(self, host: &str, mut places: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
        if self == Self::Abroad && !places.is_empty() {
            places.retain(|place| is_abroad(place.ip()) && !is_here(place.ip()));
            if places.is_empty() {
                log::info!(target: "reach", "{host:?} is not connected to: {AT_HOME}");
                let why = format!("{host}: {AT_HOME}");
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
            }
        }
        Ok(places)
    }

    /// Looks up where `host`, a name or an address without brackets, is to be connected at.
    ///
    /// # Errors
    ///
    /// Where it is not found, or leads to no place that may be connected to.
    pub async fn look_up(self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let found = tokio::net::lookup_host((host, port)).await?.collect();
        self.among(host, found)
    }

    /// What connects a HTTP client.
    #[must_use]
    pub fn connector(self) -> Ways {
        let mut http = HttpConnector::new_with_resolver(Names(GaiResolver::new(), self));
        http.enforce_http(false);
        Ways(http, self)
    }
}

/// Connects a HTTP client as far as a [`Reach`] goes.
#[derive(Clone, Debug)]
pub struct Ways(HttpConnector<Names>, Reach);

impl Service<http::Uri> for Ways {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        // One that is an address already is never looked up.
        let host = uri.host().unwrap_or_default();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let judged = host.parse::<IpAddr>().map_or(Ok(()), |ip| {
            let place = SocketAddr::new(ip, uri.port_u16().unwrap_or(0));
            self.1.among(host, vec![place]).map(drop)
        });
        let connecting = judged.map(|()| self.0.call(uri));
        Box::pin(async move { Ok(connecting?.await?) })
    }
}

/// The system's names, as far as they lead where they may.
#[derive(Clone, Debug)]
pub struct Names(GaiResolver, Reach);

impl Service<Name> for Names {
    type Response = IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let (host, reach) = (name.as_str().to_owned(), self.1);
        let found = self.0.call(name);
        Box::pin(async move { Ok(reach.among(&host, found.await?.collect())?.into_iter()) })
    }
}

/// Whether an address of the internet is this device's own, or of the network it is in: with IPv6 the
/// devices at home have such addresses. Nothing is sent to find out.
fn is_here(ip: IpAddr) -> bool {
    let any = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    let from = UdpSocket::bind((any, 0)).and_then(|socket| {
        socket.connect((ip, 9))?;
        socket.local_addr()
    });
    from.is_ok_and(|from| is_beside(ip, from.ip()))
}

/// Whether `ip` is that of the device at `own`, or, with IPv6, in its network.
fn is_beside(ip: IpAddr, own: IpAddr) -> bool {
    match (ip, own) {
        (IpAddr::V6(ip), IpAddr::V6(own)) => ip.segments()[..4] == own.segments()[..4],
        (ip, own) => ip == own,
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
                (
                    None,
                    [0x64, 0xff9b, 0 | 1, _, _, _, high, low]
                    | [0, 0, 0, 0, 0xffff, 0, high, low]
                    | [0x2002, high, low, ..],
                ) => from(high, low),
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
    // Between a provider and its customer's router, and within a device that has IPv6 alone
    let of_a_provider = (first == 100 && second & 0xc0 == 64) || ip.octets()[..3] == [192, 0, 0];
    !(first == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || first >= 240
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
            "192.0.0.2",
            "192.168.1.1",
            "224.0.0.251",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:192.168.1.1",
            "::ffff:0:c0a8:101",
            "64:ff9b::c0a8:101",
            "64:ff9b:1::c0a8:101",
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
            "198.18.0.5",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
            "64:ff9b:1::101:101",
            "192.0.1.1",
            "2606:4700:4700::1111",
        ] {
            assert!(judged(ip), "{ip}");
        }
    }

    #[test]
    fn a_device_of_the_same_network_is_here_by_an_address_of_the_internet_too() {
        let beside = |ip: &str, own: &str| {
            let [ip, own] = [ip, own].map(|ip| ip.parse().expect("an address"));
            is_beside(ip, own)
        };
        assert!(beside("2001:db8:1:2::1", "2001:db8:1:2:a:b:c:d"));
        assert!(!beside("2001:db8:1:3::1", "2001:db8:1:2:a:b:c:d"));
        assert!(beside("203.0.113.7", "203.0.113.7"));
        assert!(!beside("203.0.113.8", "203.0.113.7"));
        assert!(is_here("127.0.0.1".parse().expect("an address")));
    }

    #[test]
    fn a_server_names_what_is_near_where_it_is_near_itself() {
        let of = |ip: &str| Reach::of(Some(ip.parse().expect("an address")));
        for near in ["127.0.0.1", "192.168.1.9", "100.101.1.1", "fd7a::1"] {
            assert_eq!(of(near), Reach::Anywhere, "{near}");
        }
        assert_eq!(of("1.1.1.1"), Reach::Abroad);
        assert_eq!(Reach::of(None), Reach::Abroad, "it is not known");
    }

    #[tokio::test]
    async fn what_leads_home_is_not_connected_to() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("its address").port();
        for host in ["localhost", "127.0.0.1", "[::ffff:127.0.0.1]"] {
            let uri = || format!("http://{host}:{port}/").parse::<http::Uri>();
            let connect = async |reach: Reach| reach.connector().call(uri().expect("a URI")).await;
            let why = connect(Reach::Abroad).await.expect_err("refused");
            assert!(format!("{why:?}").contains(AT_HOME), "{host}: {why:?}");
            let nobody = listener.accept().expect_err("nobody came");
            assert_eq!(nobody.kind(), io::ErrorKind::WouldBlock, "{host}");

            let bare = host.trim_matches(['[', ']']);
            let why = Reach::Abroad.look_up(bare, port).await;
            let why = why.expect_err("refused").kind();
            assert_eq!(why, io::ErrorKind::PermissionDenied, "{host}");
            if host != "[::ffff:127.0.0.1]" {
                connect(Reach::Anywhere).await.expect("its user's word");
                let _ = listener.accept();
            }
        }
    }
}
