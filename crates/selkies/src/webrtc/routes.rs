/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The signaling socket's route and its bridge from axum to the `PeerRegistry`.
//!
//! Every endpoint lives under `/api`, so the single proxy rule fronting them forwards the socket
//! too. A plain GET is the page's probe before it reloads: answered 204 when the transport is up,
//! rather than with an error status every browser logs as a failed load; 409 is the other transport
//! serving and 503 a service starting or stopping.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use selkies_rtc::signaling::{
    ClientType, Inbound, MESSAGE_MAX_BYTES, Outbound, PeerRegistry, socket,
};
use tokio::sync::mpsc;
use tokio_websockets::Message;

use crate::http::access::{Access, Routes};
use crate::http::auth::Principal;
use crate::http::listen::ConnInfo;
use crate::webrtc::service::WebRtcService;
use crate::ws::client::close_message;
use crate::ws::upgrade::{UpgradeRejection, WebSocket, WebSocketUpgrade};

/// How long a page's socket has to take what was queued for it once its service ended.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a page's socket waits for a service that is starting, as its `/api/turn` beside it does.
const START_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(15)
};

/// The routes this transport mounts: `/api/ws` and `/api/webrtc/signaling`. `/api/turn` is served by
/// `crate::http`, which reads the service as its `TurnSource`.
pub fn routes() -> Routes<Arc<WebRtcService>> {
    Routes::new()
        .get("/api/ws", Access::Socket, signaling_handler)
        .get("/api/webrtc/signaling", Access::Socket, signaling_handler)
        .get("/api/webrtc/signaling/", Access::Socket, signaling_handler)
}

/// The registry of a service that is up, its RTC configuration known. While it starts this waits,
/// up to [`START_WAIT`], and gives the registry as it is then, as long as the transport is this one.
async fn started_registry(service: &WebRtcService) -> Option<Arc<PeerRegistry>> {
    let until = tokio::time::Instant::now() + START_WAIT;
    loop {
        let registry = service.peer_registry();
        let up = registry.as_ref().is_some_and(|r| r.rtc_config().is_some());
        if up
            || tokio::time::Instant::now() >= until
            || service.current_mode().as_deref() != Some("webrtc")
        {
            return registry;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `GET /api/ws`: refuse while this transport is inactive, answer the probe, and upgrade once
/// the encoder menu holds the host's answer ([`crate::settings::encoder_probe`]).
pub async fn signaling_handler(
    State(service): State<Arc<WebRtcService>>,
    parts: Parts,
    upgrade: Result<WebSocketUpgrade, UpgradeRejection>,
) -> Response {
    if service.current_mode().as_deref() != Some("webrtc") {
        return (StatusCode::CONFLICT, "WebRTC mode is inactive").into_response();
    }
    let wants_upgrade = parts
        .headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let registry = if wants_upgrade {
        started_registry(&service).await
    } else {
        service.peer_registry()
    };
    let Some(registry) = registry else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            "WebRTC service is starting or stopping",
        )
            .into_response();
    };
    if !wants_upgrade {
        return StatusCode::NO_CONTENT.into_response();
    }
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    // Secure mode's HELLO token governs; elsewhere only a controller's credential is one.
    let ceiling = match Principal::of(&parts.extensions) {
        Principal::Controller(_) => Some(ClientType::Controller),
        Principal::Anonymous if service.deps.tokens.is_secure() => None,
        _ => Some(ClientType::Viewer),
    };
    let raddr = parts
        .extensions
        .get::<ConnInfo>()
        .and_then(|c| c.remote)
        .map(|a| a.to_string())
        .or_else(|| {
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    crate::settings::encoder_probe::resolved().await;
    upgrade
        .max_message_size(MESSAGE_MAX_BYTES)
        .on_upgrade(move |ws| serve_signaling(registry, ws, raddr, host, ceiling))
}

/// The IP address a request's `Host` header names, with or without its port (`203.0.113.7:8080`,
/// `[2001:db8::1]:8080`, `203.0.113.7`); `None` for a host name.
pub fn entry_address(host: &str) -> Option<IpAddr> {
    let host = host.trim();
    host.parse::<SocketAddr>()
        .map(|address| address.ip())
        .or_else(|_| host.trim_start_matches('[').trim_end_matches(']').parse())
        .ok()
}

/// Serve one signaling WebSocket through the registry until it ends. `host` is the request's
/// `Host` header and `ceiling` the highest role the credential behind the connection grants.
pub async fn serve_signaling(
    registry: Arc<PeerRegistry>,
    ws: WebSocket,
    raddr: String,
    host: Option<String>,
    ceiling: Option<ClientType>,
) {
    let (peer_socket, mut outbox) = socket();
    let (inbound_tx, inbound_rx) = mpsc::channel(64);
    let (mut sink, mut stream) = ws.split();
    let mut writer = tokio::spawn(async move {
        while let Some(outbound) = outbox.recv().await {
            let sent = match outbound {
                Outbound::Text(text) => sink.send(Message::text(text)).await,
                Outbound::Ping(data) => sink.send(Message::ping(data)).await,
                Outbound::Pong(data) => sink.send(Message::pong(data)).await,
                Outbound::Close { code, reason } => {
                    let _ = sink.send(close_message(code, &reason)).await;
                    return;
                }
                Outbound::Abort => return,
            };
            if sent.is_err() {
                return;
            }
        }
    });
    let reader = tokio::spawn(async move {
        loop {
            let inbound = match stream.next().await {
                Some(Ok(message)) if message.is_close() => {
                    let _ = inbound_tx.send(Inbound::CloseFrame).await;
                    return;
                }
                Some(Ok(message)) => match message.as_text() {
                    Some(text) => Inbound::Text(text.to_string()),
                    None if message.is_binary() => Inbound::Binary,
                    None if message.is_ping() => Inbound::Ping(message.as_payload().to_vec()),
                    None => Inbound::Pong(message.as_payload().to_vec()),
                },
                Some(Err(_)) | None => {
                    let _ = inbound_tx.send(Inbound::Cut).await;
                    return;
                }
            };
            if inbound_tx.send(inbound).await.is_err() {
                return;
            }
        }
    });
    registry
        .serve(peer_socket, inbound_rx, &raddr, host.as_deref(), ceiling)
        .await;
    reader.abort();
    // A page that stopped reading takes neither its close nor what waits ahead of it.
    if tokio::time::timeout(CLOSE_TIMEOUT, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use selkies_rtc::signaling::{OUTBOX_MAX_BYTES, SignalingOptions};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// A WebSocket the server of a registry with `options` took, over TCP.
    async fn page(options: SignalingOptions) -> tokio::net::TcpStream {
        let registry = PeerRegistry::new(options);
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: WebSocketUpgrade| async move {
                upgrade
                    .on_upgrade(move |ws| serve_signaling(registry, ws, "page".into(), None, None))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let mut page = tokio::net::TcpStream::connect(address).await.unwrap();
        page.write_all(
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\
              Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = [0; 12];
        page.read_exact(&mut head).await.unwrap();
        assert_eq!(&head, b"HTTP/1.1 101");
        page
    }

    /// A socket that never says who it is is closed at the deadline, whatever else it sends.
    #[tokio::test]
    async fn a_socket_that_says_no_hello_is_closed() {
        let mut page = page(SignalingOptions {
            hello_timeout: Duration::from_millis(500),
            ..SignalingOptions::default()
        })
        .await;
        let (mut read, mut write) = page.split();
        let mut seen = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                end = read.read_to_end(&mut seen) => Some(end.map_err(|why| why.kind())),
                () = async {
                    loop {
                        let _ = write.write_all(&[0x89, 0x80, 0, 0, 0, 0]).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                } => None,
            }
        })
        .await;
        match ended.expect("closed within 5 s") {
            // A ping that crosses the close is answered with a reset, which ends it as well, and
            // which has Windows throw away what was not read yet.
            Some(Err(std::io::ErrorKind::ConnectionReset)) => {}
            Some(Ok(_)) => assert!(
                seen.windows(4).any(|w| w == [0x88, 10, 0x03, 0xEA]),
                "1002 and a reason: {seen:x?}"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// A page that has the server queue pongs and reads none of them is let go of, its socket
    /// with it, before it said who it is.
    #[tokio::test]
    async fn a_page_that_reads_no_pong_loses_its_socket() {
        let mut page = page(SignalingOptions::default()).await;
        let mut ping = vec![0x89, 0x80 | 125, 0, 0, 0, 0];
        ping.resize(6 + 125, 0);
        let pings = ping.repeat(1000);
        let mut sent = 0;
        let ended = tokio::time::timeout(Duration::from_secs(20), async {
            while page.write_all(&pings).await.is_ok() {
                sent += pings.len();
                if sent > 4 * OUTBOX_MAX_BYTES {
                    return false;
                }
            }
            true
        })
        .await;
        assert_eq!(ended, Ok(true), "{sent} bytes of pings taken");
    }

    #[test]
    fn a_host_header_names_its_address_with_or_without_a_port() {
        for (host, address) in [
            ("203.0.113.7:8080", Some("203.0.113.7")),
            ("203.0.113.7", Some("203.0.113.7")),
            ("[2001:db8::1]:8080", Some("2001:db8::1")),
            ("[2001:db8::1]", Some("2001:db8::1")),
            ("desktop.example.test:8080", None),
            ("desktop.example.test", None),
            ("", None),
        ] {
            assert_eq!(
                entry_address(host),
                address.map(|a| a.parse().unwrap()),
                "{host}"
            );
        }
    }
}
