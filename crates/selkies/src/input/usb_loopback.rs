/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A single-connection loopback byte transport for a future USB/IP host.
//!
//! The listener can bind only `127.0.0.1:0`, exposes the operating system's nonzero ephemeral
//! port, and accepts one connection before closing its listening socket. Acceptance polls a
//! nonblocking socket so closing the listener also wakes a bounded waiter. Peers are checked as
//! loopback addresses before any protocol bytes are read, and every stream operation requires a
//! finite timeout. Closing either side is deterministic and starts no detached thread.
//!
//! This is only a byte-transport building block. Exchanging bytes does not validate USB/IP or
//! USB traffic, prove that physical hardware exists, or establish a successful device claim; no
//! USB response is manufactured here.

use std::io::{self, Read, Write};
#[cfg(test)]
use std::net::IpAddr;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A one-shot TCP listener restricted to an operating-system-assigned IPv4 loopback port.
#[derive(Debug)]
pub struct LoopbackListener {
    local_addr: SocketAddr,
    state: Mutex<ListenerState>,
    accept_started: AtomicBool,
}

#[derive(Debug)]
struct ListenerState {
    listener: Option<TcpListener>,
    connection: Option<Arc<AcceptedStream>>,
    closed: bool,
}

#[derive(Debug)]
struct AcceptedStream {
    stream: TcpStream,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}

/// The sole accepted loopback stream, retaining address state after either side is closed.
#[derive(Debug)]
pub struct LoopbackConnection {
    inner: Arc<AcceptedStream>,
}

impl LoopbackListener {
    /// Bind only `127.0.0.1:0` and configure nonblocking acceptance.
    pub fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        let local_addr = listener.local_addr()?;
        if local_addr.port() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "the loopback listener received no ephemeral port",
            ));
        }
        listener.set_nonblocking(true)?;
        Ok(Self {
            local_addr,
            state: Mutex::new(ListenerState {
                listener: Some(listener),
                connection: None,
                closed: false,
            }),
            accept_started: AtomicBool::new(false),
        })
    }

    /// Return the actual `127.0.0.1` address and ephemeral port assigned by the operating system.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Return the nonzero ephemeral listening port.
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Accept at most one loopback peer within 30 seconds, then close the listening socket.
    ///
    /// A second acceptance attempt fails even if the first timed out. A non-loopback peer is shut
    /// down and rejected before stream configuration or protocol reads. `WouldBlock` is polled at
    /// a short interval so [`Self::close`] interrupts the wait without a helper thread.
    pub fn accept_one(&self) -> io::Result<LoopbackConnection> {
        if self.lock_state().closed {
            return Err(closed_error());
        }
        if self.accept_started.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the loopback listener already had an acceptance attempt",
            ));
        }

        let deadline = Instant::now() + ACCEPT_TIMEOUT;
        loop {
            let mut state = self.lock_state();
            if state.closed {
                return Err(closed_error());
            }
            let accepted = state.listener.as_ref().ok_or_else(closed_error)?.accept();
            match accepted {
                Ok((stream, peer_addr)) => {
                    state.listener = None;
                    if !peer_addr.ip().is_loopback() {
                        let _ = stream.shutdown(Shutdown::Both);
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "a non-loopback peer was rejected",
                        ));
                    }
                    stream.set_nonblocking(false)?;
                    let inner = Arc::new(AcceptedStream {
                        local_addr: stream.local_addr()?,
                        peer_addr,
                        stream,
                    });
                    state.connection = Some(Arc::clone(&inner));
                    return Ok(LoopbackConnection { inner });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    drop(state);
                    let now = Instant::now();
                    if now >= deadline {
                        let mut state = self.lock_state();
                        state.listener = None;
                        if state.closed {
                            return Err(closed_error());
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for a loopback connection",
                        ));
                    }
                    thread::sleep(
                        ACCEPT_POLL_INTERVAL.min(deadline.saturating_duration_since(now)),
                    );
                }
                Err(error) => {
                    state.listener = None;
                    return Err(error);
                }
            }
        }
    }

    /// Idempotently stop acceptance and shut down the accepted stream, if one exists.
    pub fn close(&self) {
        let mut state = self.lock_state();
        if state.closed {
            return;
        }
        state.closed = true;
        state.listener = None;
        if let Some(connection) = state.connection.take() {
            let _ = connection.stream.shutdown(Shutdown::Both);
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, ListenerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for LoopbackListener {
    fn drop(&mut self) {
        self.close();
    }
}

impl LoopbackConnection {
    /// Return the local address of the accepted stream.
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    /// Return the checked loopback peer address and its actual source port.
    pub fn peer_addr(&self) -> SocketAddr {
        self.inner.peer_addr
    }

    /// Read exactly the requested bytes, returning any timeout, shutdown, or short-read error.
    ///
    /// The timeout is applied afresh to every call. An error never counts as a completed request.
    pub fn read_exact(&self, buffer: &mut [u8], timeout: Duration) -> io::Result<()> {
        self.inner.stream.set_read_timeout(Some(timeout))?;
        let mut stream = &self.inner.stream;
        stream.read_exact(buffer)
    }

    /// Write all supplied bytes, returning timeout, shutdown, and partial-write failures.
    ///
    /// No response or transfer acknowledgment is inferred from a successful byte write.
    pub fn write_all(&self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        self.inner.stream.set_write_timeout(Some(timeout))?;
        let mut stream = &self.inner.stream;
        stream.write_all(bytes)
    }

    /// Disable further socket sends and receives in both directions.
    pub fn shutdown(&self) -> io::Result<()> {
        self.inner.stream.shutdown(Shutdown::Both)
    }
}

impl Drop for LoopbackConnection {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn closed_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the loopback listener is closed",
    )
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread::JoinHandle;

    use super::*;

    const TEST_IO_TIMEOUT: Duration = Duration::from_secs(1);
    const TEST_DEADLINE: Duration = Duration::from_secs(5);

    /// Run a socket scenario with a watchdog, joining it whenever it finishes or panics.
    fn bounded<T>(scenario: impl FnOnce() -> T + Send + 'static) -> T
    where
        T: Send + 'static,
    {
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let result = scenario();
            let _ = sender.send(result);
        });
        match receiver.recv_timeout(TEST_DEADLINE) {
            Ok(result) => {
                join_worker(worker);
                result
            }
            Err(RecvTimeoutError::Disconnected) => {
                join_worker(worker);
                panic!("the loopback test worker ended without reporting");
            }
            Err(RecvTimeoutError::Timeout) => {
                panic!("the loopback test exceeded {TEST_DEADLINE:?}");
            }
        }
    }

    fn join_worker(worker: JoinHandle<()>) {
        if let Err(payload) = worker.join() {
            std::panic::resume_unwind(payload);
        }
    }

    #[test]
    fn real_sockets_exchange_exact_bytes_and_close_terminates_the_peer() {
        bounded(|| {
            const REQUEST: &[u8] = b"request with nonempty payload";
            const RESPONSE: &[u8] = b"response with nonempty payload";
            let listener = LoopbackListener::bind().unwrap();
            let address = listener.local_addr();
            assert_eq!(address.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert_ne!(listener.port(), 0);

            let mut client = TcpStream::connect_timeout(&address, TEST_IO_TIMEOUT).unwrap();
            client.set_read_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
            client.set_write_timeout(Some(TEST_IO_TIMEOUT)).unwrap();
            client.write_all(REQUEST).unwrap();
            let connection = listener.accept_one().unwrap();
            assert_eq!(connection.local_addr(), address);
            assert_eq!(connection.peer_addr(), client.local_addr().unwrap());
            assert!(connection.peer_addr().ip().is_loopback());
            assert_ne!(connection.peer_addr().port(), 0);
            let mut request = [0; REQUEST.len()];
            connection
                .read_exact(&mut request, TEST_IO_TIMEOUT)
                .unwrap();
            assert_eq!(&request, REQUEST);
            connection.write_all(RESPONSE, TEST_IO_TIMEOUT).unwrap();
            let mut response = [0; RESPONSE.len()];
            client.read_exact(&mut response).unwrap();
            assert_eq!(&response, RESPONSE);
            listener.close();
            listener.close();
            let mut trailing = [0];
            match client.read(&mut trailing) {
                Ok(0) => {}
                Ok(received) => panic!("connection accepted trailing bytes: {received}"),
                Err(error) => assert!(matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                )),
            }
        });
    }

    #[test]
    fn a_closed_listener_does_not_accept_a_queued_connection() {
        bounded(|| {
            let listener = LoopbackListener::bind().unwrap();
            let _client =
                TcpStream::connect_timeout(&listener.local_addr(), TEST_IO_TIMEOUT).unwrap();
            listener.close();
            listener.close();
            let error = listener.accept_one().expect_err("close allowed acceptance");
            assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        });
    }

    #[test]
    fn reads_time_out_and_closed_connections_fail_without_hanging() {
        bounded(|| {
            let listener = LoopbackListener::bind().unwrap();
            let _client =
                TcpStream::connect_timeout(&listener.local_addr(), TEST_IO_TIMEOUT).unwrap();
            let connection = listener.accept_one().unwrap();
            let mut byte = [0];
            let error = connection
                .read_exact(&mut byte, Duration::from_millis(25))
                .expect_err("a read without data succeeded");
            assert!(matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ));
            listener.close();
            let error = connection
                .read_exact(&mut byte, Duration::from_millis(25))
                .expect_err("a read after close succeeded");
            assert!(!matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ));
            connection
                .write_all(b"not acknowledged", TEST_IO_TIMEOUT)
                .expect_err("a write after close was acknowledged");
        });
    }
}
