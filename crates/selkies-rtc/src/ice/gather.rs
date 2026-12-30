/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The host addresses a gatherer offers and the sockets it binds for them.
//!
//! `host_addresses` filters the interfaces: loopback is left out, and so are the link-local IPv6
//! addresses, which mean nothing without a zone. The address tells them, not its scope id, which on
//! Windows every IPv6 address is listed with. Left out too is every address of an interface the
//! integrator names, by name or by a prefix of names: a container or VM bridge (`docker0`) is
//! reached from the host's other networks only through the NAT its runtime installs, which rewrites
//! the source address and port of a check sent from the bridge address anywhere but onto the
//! bridge, so a peer paired with that address meets the server at an address and port it was never
//! offered. A name is what marks such a bridge: its address is private like any LAN's, and the NAT
//! rule lives in the kernel's tables, out of an unprivileged server's sight. `bind_udp` is the
//! port-window rule: with a configured range the bind is the reservation, the ports are tried in
//! random order and the kernel rejects occupied ones, so concurrent sessions sharing one range
//! spread without coordination; only an occupied port is cured by trying another, since anything
//! else (address gone, permissions) would fail across the whole window identically. Every ICE
//! socket gets the receive and send buffers libwebrtc gives its own (`UDP_SOCKET_BUFFER_SIZE`),
//! clamped by the kernel where its per-socket ceiling is lower.

use std::io;
use std::net::{IpAddr, SocketAddr};

use rand::seq::SliceRandom;
use socket2::{Domain, Socket, Type};

/// Asked for both directions, the size libwebrtc gives its own UDP sockets.
pub const UDP_SOCKET_BUFFER_SIZE: usize = 262_144;

/// The local addresses host candidates are gathered on, but those of the interfaces `ignored`
/// names: each entry an interface name, or a prefix of names ending in `*`. On Windows the name is
/// the one the network connections show (`vEthernet (WSL)`).
///
/// Windows lists an address whose duplicate-address detection still runs, and refuses a bind of it
/// until that ends. Each is bound once at an ephemeral port, which sends nothing and closes at
/// once, and one that cannot be is left out here, before a mux fails to open its port.
pub fn host_addresses(use_ipv4: bool, use_ipv6: bool, ignored: &[String]) -> Vec<IpAddr> {
    let interfaces = interfaces();
    let addresses = gatherable(
        interfaces.iter().map(|(name, addr)| (name.as_str(), *addr)),
        use_ipv4,
        use_ipv6,
        ignored,
    );
    #[cfg(target_os = "windows")]
    let addresses = addresses
        .into_iter()
        .filter(|address| std::net::UdpSocket::bind((*address, 0)).is_ok())
        .collect();
    addresses
}

/// Every interface's name with one of its addresses.
#[cfg(not(target_os = "windows"))]
pub(super) fn interfaces() -> Vec<(String, SocketAddr)> {
    let listed = rtc_shared::ifaces::ifaces().unwrap_or_default();
    listed
        .into_iter()
        .filter_map(|interface| Some((interface.name, interface.addr?)))
        .collect()
}

/// Every interface that is up, by the name its user knows, with one of its addresses. `rtc-shared`
/// lists the addresses here without the names.
#[cfg(target_os = "windows")]
pub(super) fn interfaces() -> Vec<(String, SocketAddr)> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    let mut found = Vec::new();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    // What Microsoft advises to start with; the call says how much it wants where that is short.
    let mut length = 15_000u32;
    for _ in 0..4 {
        // Aligned as the structures in it are.
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is as long as said.
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC.0),
                flags,
                None,
                Some(first),
                &mut length,
            )
        };
        if status == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if status != ERROR_SUCCESS.0 {
            break;
        }
        // SAFETY: the call filled the buffer with two lists, of adapters and of each one's
        // addresses, that end in null and point into the buffer.
        unsafe {
            let mut next = first.cast_const();
            while let Some(adapter) = next.as_ref() {
                next = adapter.Next;
                if adapter.OperStatus != IfOperStatusUp {
                    continue;
                }
                let name = adapter.FriendlyName.to_string().unwrap_or_default();
                let mut address = adapter.FirstUnicastAddress.cast_const();
                while let Some(unicast) = address.as_ref() {
                    address = unicast.Next;
                    let sockaddr = unicast.Address.lpSockaddr.cast();
                    let length = unicast.Address.iSockaddrLength;
                    if let Some(addr) = socket_address(sockaddr, length) {
                        found.push((name.clone(), addr));
                    }
                }
            }
        }
        break;
    }
    found
}

/// The address `length` bytes at `sockaddr` spell, `None` for a family that is no IP.
///
/// # Safety
/// `sockaddr` points to `length` readable bytes, aligned for a socket address.
#[cfg(target_os = "windows")]
unsafe fn socket_address(sockaddr: *const u8, length: i32) -> Option<SocketAddr> {
    let length = usize::try_from(length).ok()?;
    let mut storage = socket2::SockAddrStorage::zeroed();
    if length > size_of_val(&storage) {
        return None;
    }
    // SAFETY: the storage is longer than what is copied, and any bytes are one.
    let address = unsafe {
        std::ptr::copy_nonoverlapping(sockaddr, (&raw mut storage).cast(), length);
        socket2::SockAddr::new(storage, length as i32)
    };
    address.as_socket()
}

/// The addresses among `interfaces`, each an interface name and one of its addresses, that
/// [`host_addresses`] gathers on.
fn gatherable<'a>(
    interfaces: impl IntoIterator<Item = (&'a str, SocketAddr)>,
    use_ipv4: bool,
    use_ipv6: bool,
    ignored: &[String],
) -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    for (name, addr) in interfaces {
        if ignored.iter().any(|pattern| names_interface(pattern, name)) {
            continue;
        }
        match addr {
            SocketAddr::V4(v4) if use_ipv4 => {
                if !v4.ip().is_loopback() {
                    addresses.push(IpAddr::V4(*v4.ip()));
                }
            }
            SocketAddr::V6(v6)
                if use_ipv6 && !v6.ip().is_loopback() && !v6.ip().is_unicast_link_local() =>
            {
                addresses.push(IpAddr::V6(*v6.ip()));
            }
            _ => {}
        }
    }
    addresses.dedup();
    addresses
}

/// Whether `pattern` names the interface `name`: the name itself, or, ending in `*`, every name
/// that begins with what precedes it.
fn names_interface(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// Give an ICE or relay socket its receive and send buffers.
pub fn size_udp_socket(socket: &Socket) {
    let _ = socket.set_recv_buffer_size(UDP_SOCKET_BUFFER_SIZE);
    let _ = socket.set_send_buffer_size(UDP_SOCKET_BUFFER_SIZE);
}

/// The ports a host candidate socket tries, in the order it tries them: the window shuffled,
/// or the ephemeral port alone.
pub fn bind_ports(port_range: Option<(u16, u16)>) -> Vec<u16> {
    match port_range {
        Some((lo, hi)) => {
            let mut ports: Vec<u16> = (lo..=hi).collect();
            ports.shuffle(&mut rand::rng());
            ports
        }
        None => vec![0],
    }
}

/// Bind a non-blocking UDP socket on `address` at the first of `ports` the kernel grants.
///
/// An occupied port ([`is_taken`]) costs one try; any other failure ends the attempt, since
/// no other port could cure it.
pub fn bind_udp(address: IpAddr, ports: &[u16]) -> io::Result<tokio::net::UdpSocket> {
    first_bound(ports, |port| bind_udp_once(address, port))
}

/// Whether a bind failed for its port alone. Windows refuses a port that it has set aside, as it
/// does ranges of them for Hyper-V, or that a program holds for itself with `WSAEACCES`.
fn is_taken(refusal: io::ErrorKind) -> bool {
    refusal == io::ErrorKind::AddrInUse
        || cfg!(windows) && refusal == io::ErrorKind::PermissionDenied
}

/// The first of `ports` that `bind` grants, moving past an occupied port and nothing else.
fn first_bound<T>(ports: &[u16], mut bind: impl FnMut(u16) -> io::Result<T>) -> io::Result<T> {
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no port to bind");
    for &port in ports {
        match bind(port) {
            Ok(bound) => return Ok(bound),
            Err(e) if is_taken(e.kind()) => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn bind_udp_once(address: IpAddr, port: u16) -> io::Result<tokio::net::UdpSocket> {
    let domain = if address.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, None)?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_nonblocking(true)?;
    size_udp_socket(&socket);
    socket.bind(&SocketAddr::new(address, port).into())?;
    tokio::net::UdpSocket::from_std(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_link_local_are_left_out() {
        let all = host_addresses(true, true, &[]);
        assert!(all.iter().all(|a| !a.is_loopback()));
        assert!(all.iter().all(|a| match a {
            IpAddr::V6(v6) => !v6.is_unicast_link_local(),
            IpAddr::V4(_) => true,
        }));
        assert!(host_addresses(false, false, &[]).is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn an_interface_is_listed_by_the_name_its_user_knows() {
        let listed = interfaces();
        assert!(!listed.is_empty());
        assert!(listed.iter().all(|(name, _)| !name.is_empty()));
        let everything = ["*".to_string()];
        assert!(host_addresses(true, true, &everything).is_empty());
    }

    #[test]
    fn a_scope_id_leaves_no_routable_address_out() {
        let listed = [
            "[::1%1]:0",
            "[fe80::1%7]:0",
            "[fe80::2]:0",
            "[2001:db8::81%7]:0",
        ]
        .map(|addr| ("", addr.parse().unwrap()));
        assert_eq!(
            gatherable(listed, true, true, &[]),
            ["2001:db8::81".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn an_ignored_interface_offers_none_of_its_addresses() {
        let interfaces: Vec<(&str, SocketAddr)> = [
            ("lo", "127.0.0.1:0"),
            ("eth0", "10.1.0.81:0"),
            ("eth0", "[2001:db8::81]:0"),
            ("docker0", "172.17.0.1:0"),
            ("docker0", "[fd00:dead:beef::1]:0"),
            ("br-0123456789ab", "172.18.0.1:0"),
            ("br0", "192.168.1.2:0"),
        ]
        .map(|(name, addr)| (name, addr.parse().unwrap()))
        .into();
        let ignored = ["docker0".to_string(), "br-*".to_string()];
        let expect: Vec<IpAddr> = ["10.1.0.81", "2001:db8::81", "192.168.1.2"]
            .map(|ip| ip.parse().unwrap())
            .into();
        assert_eq!(
            gatherable(interfaces.iter().copied(), true, true, &ignored),
            expect
        );
        assert_eq!(
            gatherable(interfaces.iter().copied(), true, true, &[]).len(),
            6,
            "with nothing ignored, every address but loopback's is gathered"
        );
    }

    #[test]
    fn a_pattern_names_an_interface_whole_or_by_a_trailing_asterisk() {
        assert!(names_interface("docker0", "docker0"));
        assert!(!names_interface("docker0", "docker01"));
        assert!(names_interface("br-*", "br-0123456789ab"));
        assert!(!names_interface("br-*", "br0"));
        assert!(names_interface("*", "eth0"));
        assert!(!names_interface("", "eth0"));
    }

    /// Which bind failures are worth another port, by the ports they cost: only an occupied
    /// port can be cured by trying another, which Windows also says as one it does not permit.
    #[test]
    fn what_each_refusal_costs() {
        let window = [50000, 50001, 50002, 50003];
        for (kind, expect) in [
            (io::ErrorKind::AddrInUse, 4),
            (
                io::ErrorKind::PermissionDenied,
                if cfg!(windows) { 4 } else { 1 },
            ),
            (io::ErrorKind::AddrNotAvailable, 1),
        ] {
            let mut tried = 0;
            let result: io::Result<()> = first_bound(&window, |_| {
                tried += 1;
                Err(io::Error::from(kind))
            });
            assert_eq!(result.unwrap_err().kind(), kind);
            assert_eq!(
                tried, expect,
                "{kind:?} costs {expect} of the window's ports"
            );
        }
    }

    #[test]
    fn a_window_is_shuffled_and_the_default_is_ephemeral() {
        let ports = bind_ports(Some((50000, 50003)));
        let mut sorted = ports;
        sorted.sort_unstable();
        assert_eq!(sorted, vec![50000, 50001, 50002, 50003]);
        assert_eq!(bind_ports(None), vec![0]);
    }
}
