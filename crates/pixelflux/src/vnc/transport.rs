/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where a server is and the connection to it: plain TCP, or a WebSocket (`websocket`) over it,
//! either of them over TLS (`tls`) where the URL says so. A connection in the clear can still be
//! encrypted while the handshake runs, as VeNCrypt has it ([`Both`]).
//!
//! A connection is one socket used by two threads, the session's reading and the writer's, each
//! with a half of its own. A third ends it through a [`Switch`], and whoever waits on the socket
//! fails at once.

use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::mem;
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use super::handshake::{self, Failure, Proof};
use super::tls::{self, Trust};
use super::websocket::{self, Masker};

/// The port a URL without one means.
const DEFAULT_PORT: u16 = 5900;
/// How long one address may take to accept.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the server may stay silent during the handshake. A console bridged over a cluster's
/// API was measured taking 20 s to its first framebuffer size.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the server may leave the client's messages unread.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a read waits before it looks whether the connection was ended: not every system has a
/// shutdown wake a read that is under way.
const READ_TICK: Duration = Duration::from_millis(500);
/// Bytes asked of the socket at a time.
const READ_BUFFER: usize = 64 * 1024;

/// The state of a connection its threads share.
#[derive(Default)]
struct Line {
    ended: AtomicBool,
    /// The handshake is done, and the server may stay silent for as long as it likes.
    established: AtomicBool,
    /// When the server last sent anything, on the capture clock.
    heard: AtomicI64,
}

/// Ends a connection from any thread. The bytes already read off the socket count as gone too, or
/// a reader would work through what they ask for after nobody wants it.
#[derive(Clone)]
pub struct Switch {
    socket: Arc<TcpStream>,
    line: Arc<Line>,
}

impl Switch {
    pub fn end(&self) {
        self.line.ended.store(true, Ordering::Relaxed);
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// A VNC server's address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    host: String,
    port: u16,
    /// Whether the connection is encrypted from its first byte on.
    tls: bool,
    /// The request path of a WebSocket, None for plain TCP.
    path: Option<String>,
}

impl Target {
    /// Read `tcp://host[:port]`, `vnc://host[:port]`, `ws://host[:port]/path`, or
    /// `wss://host[:port]/path`. A URL naming a user is refused without being repeated, since it may hold a password.
    pub fn parse(url: &str) -> Result<Self, String> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or("the VNC URL names no scheme: tcp://host:port or ws://host:port/path")?;
        let (authority, path) = match rest.find('/') {
            Some(slash) => rest.split_at(slash),
            None => (rest, "/"),
        };
        if authority.contains('@') {
            return Err("the VNC URL names a user; the password has a setting of its own".into());
        }
        if rest.contains(|c: char| c.is_control() || c.is_whitespace()) {
            return Err("the VNC URL has a space or a control character in it".into());
        }
        let (tls, path, default_port) = match scheme {
            "tcp" | "vnc" => (false, None, DEFAULT_PORT),
            "ws" => (false, Some(path.to_string()), 80),
            "wss" if tls::AVAILABLE => (true, Some(path.to_string()), 443),
            "wss" => {
                return Err(
                    "wss:// needs TLS, which this build's VNC client does not have; \
                            use ws:// or tcp:// through a tunnel"
                        .into(),
                );
            }
            other => {
                return Err(format!(
                    "the VNC URL's scheme {other:?} is none of tcp, vnc, ws, and wss"
                ));
            }
        };
        // An IPv6 address keeps its colons in brackets.
        let (host, port) = match authority.rfind(':') {
            Some(colon) if !authority[colon..].contains(']') => {
                (&authority[..colon], Some(&authority[colon + 1..]))
            }
            _ => (authority, None),
        };
        let port = match port {
            Some(port) => port
                .parse()
                .map_err(|_| format!("the VNC URL's port {port:?} is no port"))?,
            None => default_port,
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err("the VNC URL names no host".into());
        }
        Ok(Self {
            host: host.to_string(),
            port,
            tls,
            path,
        })
    }

    /// Connect, encrypt the connection where the URL says so, its server showing a certificate
    /// `trust` takes, and for a WebSocket upgrade it. `opened` is handed the connection's
    /// switch as soon as there is one, to end it with while the rest is still going on.
    pub fn connect(
        &self,
        trust: &Trust,
        opened: impl FnOnce(Switch),
    ) -> Result<Connection, Failure> {
        let addresses = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve {self}: {e}"))?;
        let mut failure = "the name has no address".to_string();
        let socket = addresses
            .into_iter()
            .find_map(|address| {
                TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
                    .map_err(|e| failure = e.to_string())
                    .ok()
            })
            .ok_or_else(|| format!("cannot connect: {failure}"))?;
        let setup = || -> io::Result<_> {
            socket.set_nodelay(true)?;
            socket.set_read_timeout(Some(READ_TICK))?;
            socket.set_write_timeout(Some(WRITE_TIMEOUT))?;
            Ok((socket.try_clone()?, socket.try_clone()?))
        };
        let (reading, writing) = setup().map_err(|e| format!("cannot set up the socket: {e}"))?;
        let line = Arc::new(Line {
            heard: AtomicI64::new(crate::clock::now_ns()),
            ..Line::default()
        });
        let switch = Switch {
            socket: Arc::new(socket),
            line: line.clone(),
        };
        opened(switch.clone());
        let heard = Heard {
            socket: reading,
            line,
        };
        let from = ReadHalf::Plain(BufReader::with_capacity(READ_BUFFER, heard));
        let (from, to) = if self.tls {
            encrypt(from, WriteHalf::Plain(writing), &self.host, trust)?
        } else {
            (from, WriteHalf::Plain(writing))
        };
        let mut connection = Connection {
            from,
            to,
            switch,
            masker: None,
        };
        if let Some(path) = &self.path {
            websocket::upgrade(&mut connection, &self.to_string(), path)?;
            connection.masker = Some(Masker::default());
        }
        Ok(connection)
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// The reading half of a connection: the socket, or TLS over it.
enum ReadHalf {
    Plain(BufReader<Heard>),
    Encrypted(BufReader<tls::Reading>),
    /// An attempt to encrypt it failed, and the connection with it.
    Broken,
}

impl ReadHalf {
    fn reader(&mut self) -> io::Result<&mut dyn BufRead> {
        match self {
            Self::Plain(from) => Ok(from),
            Self::Encrypted(from) => Ok(from),
            Self::Broken => Err(ErrorKind::ConnectionAborted.into()),
        }
    }
}

impl Read for ReadHalf {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.reader()?.read(bytes)
    }
}

impl BufRead for ReadHalf {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.reader()?.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        if let Ok(from) = self.reader() {
            from.consume(amount);
        }
    }
}

/// The writing half of a connection.
enum WriteHalf {
    Plain(TcpStream),
    Encrypted(tls::Writing),
    /// As [`ReadHalf::Broken`].
    Broken,
}

impl WriteHalf {
    /// Another handle of the same half.
    fn again(&self) -> Self {
        match self {
            Self::Plain(to) => to.try_clone().map_or(Self::Broken, Self::Plain),
            // Without `tls` there is no such half, and a clone of it counts as unreachable.
            Self::Encrypted(to) => Some(to).cloned().map_or(Self::Broken, Self::Encrypted),
            Self::Broken => Self::Broken,
        }
    }
}

impl Write for WriteHalf {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(to) => to.write(bytes),
            Self::Encrypted(to) => to.write(bytes),
            Self::Broken => Err(ErrorKind::ConnectionAborted.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Go on with a connection in the clear over TLS.
fn encrypt(
    from: ReadHalf,
    to: WriteHalf,
    host: &str,
    trust: &Trust,
) -> Result<(ReadHalf, WriteHalf), Failure> {
    match (from, to) {
        (ReadHalf::Plain(from), WriteHalf::Plain(to)) => {
            let (from, to) = tls::wrap(from, to, host, trust)?;
            Ok((ReadHalf::Encrypted(from), WriteHalf::Encrypted(to)))
        }
        _ => Err(Failure::Lost("the connection is encrypted already".into())),
    }
}

/// The socket's reading end, noting when it last gave bytes.
pub struct Heard {
    socket: TcpStream,
    line: Arc<Line>,
}

impl Read for Heard {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let since = Instant::now();
        loop {
            match self.socket.read(bytes) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.line.ended.load(Ordering::Relaxed) {
                        return Err(ErrorKind::ConnectionAborted.into());
                    }
                    let established = self.line.established.load(Ordering::Relaxed);
                    if !established && since.elapsed() >= HANDSHAKE_TIMEOUT {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "the server stopped answering the handshake",
                        ));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                read => {
                    self.line
                        .heard
                        .store(crate::clock::now_ns(), Ordering::Relaxed);
                    return read;
                }
            }
        }
    }
}

/// A connected socket before its handshake is done, both ends in one.
pub struct Connection {
    from: ReadHalf,
    to: WriteHalf,
    switch: Switch,
    masker: Option<Masker>,
}

/// While the WebSocket's own handshake runs, the bytes are the socket's.
impl Read for Connection {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.from.read(bytes)
    }
}

impl BufRead for Connection {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.from.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.from.consume(amount);
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.to.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

impl Connection {
    /// The two halves the protocol runs on. A ping of the WebSocket's server goes to `queue`, for
    /// the writing thread to answer ([`Outgoing::pong`]); where that gives it back, during the
    /// handshake, nobody else writes and the reader answers it itself.
    pub fn split(
        self,
        mut queue: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>> + Send + 'static,
    ) -> (Incoming, Outgoing) {
        let from = match self.masker {
            None => Source::Direct(self.from),
            Some(_) => {
                let mut own = Outgoing {
                    to: self.to.again(),
                    masker: Some(Masker::default()),
                };
                let pinged: Pinged = Box::new(move |payload| {
                    if let Err(payload) = queue(payload) {
                        // A failed write shows in the reads that follow.
                        let _ = own.pong(&payload);
                    }
                });
                Source::WebSocket(websocket::Incoming::new(self.from, pinged))
            }
        };
        (
            Incoming {
                from,
                switch: self.switch,
            },
            Outgoing {
                to: self.to,
                masker: self.masker,
            },
        )
    }
}

/// Takes a ping's payload to whoever answers it.
type Pinged = Box<dyn FnMut(Vec<u8>) + Send>;

enum Source {
    Direct(ReadHalf),
    WebSocket(websocket::Incoming<ReadHalf, Pinged>),
}

/// The protocol's bytes from the server.
pub struct Incoming {
    from: Source,
    switch: Switch,
}

impl Incoming {
    /// Whether the handshake had it encrypted.
    pub fn encrypted(&self) -> bool {
        matches!(self.from, Source::Direct(ReadHalf::Encrypted(_)))
    }

    /// Wait without end for the server from here on, as a session on a still screen does.
    pub fn established(&self) {
        self.switch.line.established.store(true, Ordering::Relaxed);
    }

    /// When the server last sent anything, on the capture clock, for another thread to ask.
    pub fn heard(&self) -> impl Fn() -> i64 + Send + 'static {
        let line = self.switch.line.clone();
        move || line.heard.load(Ordering::Relaxed)
    }
}

impl Read for Incoming {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.switch.line.ended.load(Ordering::Relaxed) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        match &mut self.from {
            Source::Direct(from) => from.read(bytes),
            Source::WebSocket(from) => from.read(bytes),
        }
    }
}

/// The protocol's bytes to the server.
pub struct Outgoing {
    to: WriteHalf,
    masker: Option<Masker>,
}

impl Outgoing {
    /// Answer a WebSocket's ping; nothing over plain TCP, which has none.
    pub fn pong(&mut self, payload: &[u8]) -> io::Result<()> {
        match &mut self.masker {
            Some(masker) => self.to.write_all(&masker.pong(payload)),
            None => Ok(()),
        }
    }
}

impl Write for Outgoing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.masker {
            Some(masker) => self
                .to
                .write_all(&masker.binary(bytes))
                .map(|()| bytes.len()),
            None => self.to.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Both halves as the one stream the handshake speaks over, and may have encrypted.
pub struct Both<'a> {
    pub from: &'a mut Incoming,
    pub to: &'a mut Outgoing,
    pub target: &'a Target,
    pub trust: &'a Trust,
}

impl Read for Both<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.from.read(bytes)
    }
}

impl Write for Both<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.to.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

impl handshake::Stream for Both<'_> {
    fn encrypted(&self) -> bool {
        self.target.tls || self.from.encrypted()
    }

    fn stays_clear(&self) {
        println!(
            "[VNC] {}, so nothing is encrypted",
            Failure::Anonymous.reason()
        );
    }

    fn exposes(&self, how: Proof) {
        let what = match how {
            Proof::DiffieHellman => {
                "is given the user name and the password without showing that it is the server, as \
                 vnc_weak_login allows"
            }
            Proof::MsLogon => {
                "is given the user name and the password under a key that whoever reads the connection \
                 can find out, as vnc_weak_login allows"
            }
            _ => {
                "is answered with the password in the clear, whose first eight characters whoever \
                 reads the connection can find out"
            }
        };
        eprintln!(
            "[VNC] warning: {} {what}; use wss:// or a server with VeNCrypt and a certificate, or a tunnel, \
             and set vnc_certificate to take nothing less",
            self.target
        );
    }

    /// Not within a WebSocket, whose own TLS is `wss://`.
    fn can_encrypt(&self) -> bool {
        tls::AVAILABLE && matches!(self.from.from, Source::Direct(ReadHalf::Plain(_)))
    }

    fn encrypt(&mut self) -> Result<(), Failure> {
        let Source::Direct(from) = &mut self.from.from else {
            return Err(Failure::Lost("a WebSocket is encrypted as wss://".into()));
        };
        let from = mem::replace(from, ReadHalf::Broken);
        let to = mem::replace(&mut self.to.to, WriteHalf::Broken);
        let (from, to) = encrypt(from, to, &self.target.host, self.trust)?;
        (self.from.from, self.to.to) = (Source::Direct(from), to);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_names_a_host_a_port_and_a_websockets_path() {
        let shown = |url: &str| {
            let target = Target::parse(url).unwrap();
            (target.to_string(), target.path)
        };
        let path = |p: &str| Some(p.to_string());
        assert_eq!(shown("tcp://host:5901"), ("host:5901".into(), None));
        assert_eq!(shown("vnc://10.0.0.1/"), ("10.0.0.1:5900".into(), None));
        assert_eq!(shown("tcp://[::1]:5902"), ("[::1]:5902".into(), None));
        assert_eq!(shown("tcp://[::1]"), ("[::1]:5900".into(), None));
        assert_eq!(shown("ws://host"), ("host:80".into(), path("/")));
        if tls::AVAILABLE {
            assert_eq!(shown("wss://host/a"), ("host:443".into(), path("/a")));
        }
        assert_eq!(
            shown("ws://host:80/vm/vnc?a=b"),
            ("host:80".into(), path("/vm/vnc?a=b"))
        );
    }

    #[test]
    fn a_url_that_cannot_be_dialed_is_refused_with_the_reason() {
        for url in [
            "host:5900",
            "tcp://",
            "tcp://:5900",
            "tcp://host:port",
            "tcp://host:70000",
            "https://host/",
            "ws://host/a\r\nX: y",
        ] {
            assert!(Target::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_password_in_the_url_is_not_repeated_by_its_refusal() {
        let refusal = Target::parse("vnc://me:hunter2@host").unwrap_err();
        assert!(!refusal.contains("hunter2"), "{refusal}");
    }
}
