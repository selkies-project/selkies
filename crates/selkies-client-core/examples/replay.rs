/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A server's side of one session over WebSockets, recorded and played back, for a system the
//! server does not run on.
//!
//! ```text
//! replay record <port> <host:port of the server> <file>
//! replay play <port> <file>
//! ```
//!
//! `record` stands between one client and a server and keeps every message of the server's with
//! its time until the client leaves, but for the padding that measures the line. `play` gives each client that connects the same messages at
//! the same times, and the video again from its first frame when the client asks for a key frame,
//! or for the picture it had stopped. It takes any password and answers nothing else. `four-fields.session` beside this file is such
//! a recording; `infra/client/README.md` says how it is made.

use std::io::{self, Write as _};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use selkies_client_core::ws::protocol::{OPCODE_PADDING, OPCODE_VIDEO};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tokio_websockets::{ClientBuilder, Limits, Message, ServerBuilder};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// What a recording starts with.
const MAGIC: &[u8] = b"selkies session 1\n";

/// One message of the server's.
struct Said {
    after: Duration,
    text: bool,
    bytes: Vec<u8>,
}

impl Said {
    fn message(&self) -> Message {
        if self.text {
            Message::text(String::from_utf8_lossy(&self.bytes).into_owned())
        } else {
            Message::binary(self.bytes.clone())
        }
    }

    fn is_video(&self) -> bool {
        !self.text && self.bytes.first() == Some(&OPCODE_VIDEO)
    }

    fn write(&self, file: &mut impl io::Write) -> io::Result<()> {
        let millis = u32::try_from(self.after.as_millis()).unwrap_or(u32::MAX);
        let length = u32::try_from(self.bytes.len()).map_err(io::Error::other)?;
        file.write_all(&millis.to_le_bytes())?;
        file.write_all(&[u8::from(self.text)])?;
        file.write_all(&length.to_le_bytes())?;
        file.write_all(&self.bytes)
    }

    /// The next one of a recording, or `None` at its end.
    fn read(rest: &mut &[u8]) -> io::Result<Option<Self>> {
        if rest.is_empty() {
            return Ok(None);
        }
        let mut head = [0; 9];
        io::Read::read_exact(rest, &mut head)?;
        let [a, b, c, d, text, e, f, g, h] = head;
        let mut bytes = vec![0; u32::from_le_bytes([e, f, g, h]) as usize];
        io::Read::read_exact(rest, &mut bytes)?;
        Ok(Some(Self {
            after: Duration::from_millis(u32::from_le_bytes([a, b, c, d]).into()),
            text: text == 1,
            bytes,
        }))
    }
}

/// Reads what a client asks without taking it from the socket: the first line's address, its
/// headers, and whether it opens a WebSocket.
async fn asked(client: &TcpStream) -> io::Result<(String, Vec<(String, String)>, bool)> {
    let mut head = vec![0; 16 * 1024];
    let length = loop {
        let length = client.peek(&mut head).await?;
        let there = head.get(..length).unwrap_or_default();
        if length == 0 || there.windows(4).any(|four| four == b"\r\n\r\n") {
            break length;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let head = String::from_utf8_lossy(head.get(..length).unwrap_or_default()).into_owned();
    let mut lines = head.lines();
    let address = lines.next().unwrap_or_default().split(' ').nth(1);
    let address = address.unwrap_or("/").to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()))
        .collect();
    let opens = headers
        .iter()
        .any(|(name, value)| name == "upgrade" && value.eq_ignore_ascii_case("websocket"));
    Ok((address, headers, opens))
}

async fn record(port: u16, server: &str, path: &str) -> Result<(), Failure> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let (client, address, headers) = loop {
        let (mut client, _) = listener.accept().await?;
        let (address, headers, opens) = asked(&client).await?;
        if opens {
            break (client, address, headers);
        }
        println!("passed on, not kept: {address}");
        let mut upstream = TcpStream::connect(server).await?;
        tokio::spawn(
            async move { tokio::io::copy_bidirectional(&mut client, &mut upstream).await },
        );
    };
    let mut builder = ClientBuilder::new()
        .uri(&format!("ws://{server}{address}"))?
        .limits(Limits::unlimited());
    for (name, value) in &headers {
        if matches!(name.as_str(), "authorization" | "cookie" | "origin") {
            builder = builder.add_header(name.parse()?, value.parse()?)?;
        }
    }
    let (upstream, _) = builder.connect().await?;
    let (_, client) = ServerBuilder::new()
        .limits(Limits::unlimited())
        .accept(client)
        .await?;
    let (mut to_server, mut from_server) = upstream.split();
    let (mut to_client, mut from_client) = client.split();
    let began = Instant::now();
    let mut file = std::fs::File::create(path)?;
    file.write_all(MAGIC)?;
    loop {
        tokio::select! {
            said = from_server.next() => {
                let Some(Ok(message)) = said else { break };
                if message.is_text() || message.is_binary() {
                    let said = Said {
                        after: began.elapsed(),
                        text: message.is_text(),
                        bytes: message.as_payload().to_vec(),
                    };
                    if message.is_text() || said.bytes.first() != Some(&OPCODE_PADDING) {
                        said.write(&mut file)?;
                    }
                    if to_client.send(message).await.is_err() {
                        break;
                    }
                }
            }
            said = from_client.next() => {
                let Some(Ok(message)) = said else { break };
                if (message.is_text() || message.is_binary()) && to_server.send(message).await.is_err() {
                    break;
                }
            }
        }
    }
    println!("recorded {:.1} s to {path}", began.elapsed().as_secs_f32());
    Ok(())
}

async fn play_to(mut client: TcpStream, session: &[Said]) -> Result<(), Failure> {
    let (address, _, opens) = asked(&client).await?;
    if !opens {
        println!("not played: {address}");
        let mut request = [0; 16 * 1024];
        let _ = client.read(&mut request).await?;
        let answer = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        client.write_all(answer.as_bytes()).await?;
        return Ok(());
    }
    println!("plays to {address}");
    let (_, client) = ServerBuilder::new().accept(client).await?;
    let (mut to_client, mut from_client) = client.split();
    let first_frame = session.iter().position(Said::is_video);
    let mut began = Instant::now();
    let (mut next, mut again) = (0, false);
    loop {
        let due = session.get(next).map(|said| began + said.after);
        tokio::select! {
            () = async { tokio::time::sleep_until(due.unwrap_or(began)).await }, if due.is_some() => {
                if let Some(said) = session.get(next)
                    && (!again || said.is_video())
                {
                    to_client.send(said.message()).await?;
                }
                next += 1;
            }
            said = from_client.next() => {
                let Some(Ok(message)) = said else { return Ok(()) };
                let asks = message.as_text().unwrap_or_default();
                if matches!(asks, "START_VIDEO" | "STOP_VIDEO") {
                    println!("Received {asks}");
                }
                if asks == "STOP_VIDEO" {
                    next = session.len();
                }
                if matches!(asks, "REQUEST_KEYFRAME" | "START_VIDEO")
                    && let Some(first) = first_frame
                    && next > first
                    && let Some(said) = session.get(first)
                {
                    (next, again) = (first, true);
                    began = Instant::now().checked_sub(said.after).unwrap_or(began);
                }
            }
        }
    }
}

async fn play(port: u16, path: &str) -> Result<(), Failure> {
    let file = std::fs::read(path)?;
    let mut rest = file
        .strip_prefix(MAGIC)
        .ok_or("this is no recorded session")?;
    let mut session = Vec::new();
    while let Some(said) = Said::read(&mut rest)? {
        session.push(said);
    }
    let session = std::sync::Arc::new(session);
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("{} messages, on port {port}", session.len());
    loop {
        let (client, _) = listener.accept().await?;
        let session = std::sync::Arc::clone(&session);
        tokio::spawn(async move {
            if let Err(err) = play_to(client, &session).await {
                println!("a client left: {err}");
            }
        });
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["record", port, server, path] => record(port.parse()?, server, path).await,
        ["play", port, path] => play(port.parse()?, path).await,
        _ => Err("replay record <port> <host:port> <file> | replay play <port> <file>".into()),
    }
}
