/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The threads QUIC runs on.
//!
//! A frame takes QUIC's connection and the lane that feeds it (`wt::link`) a few turns each, and
//! every acknowledgment two tasks of QUIC's. On the server's runtime each of these turns may be
//! another thread's, which has to be woken for it, and that costs more than what the turn does. So a
//! page's connection and its lane share one thread, where they follow one another. What a page's
//! messages set off, input and the display's settings, stays with the server's runtime.
//!
//! Pages on one thread wait for each other's turns: a frame of 60 Mbit/s takes one of an old CPU's
//! about a millisecond to send, and what another page said meanwhile is read after it. So there are
//! up to [`PAGES`] of them, and a page gets the one with the fewest ([`EndpointThreads::seat`]).
//! Nothing that runs here may go on without giving way, however much a page sends.
//!
//! The sockets have a thread of their own. All pages' packets come through them, and what one page
//! uploads fills them within the time another's frames take to send: Linux then drops what any page
//! says, and it is said again some 50 ms later.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use quinn::{AsyncTimer, AsyncUdpSocket, Runtime, TokioRuntime};
use tokio::runtime::{Builder, Handle};
use tokio::sync::oneshot;

/// The most threads pages are on. One without a page costs nothing but its stack.
const PAGES: usize = 8;

/// The threads, which end with this: the sockets', then the pages'. A single CPU has one for both.
#[derive(Debug)]
pub struct QuicThreads {
    threads: Arc<[Thread]>,
    _ends: Vec<oneshot::Sender<()>>,
}

#[derive(Debug)]
struct Thread {
    handle: Handle,
    pages: AtomicUsize,
}

impl QuicThreads {
    pub fn start() -> io::Result<QuicThreads> {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let (mut threads, mut ends) = (Vec::new(), Vec::new());
        for _ in 0..(1 + PAGES).min(cpus) {
            let runtime = Builder::new_current_thread().enable_all().build()?;
            let handle = runtime.handle().clone();
            let (end, ended) = oneshot::channel();
            std::thread::Builder::new()
                .name("webtransport".into())
                .spawn(move || {
                    let _ = runtime.block_on(ended);
                })?;
            threads.push(Thread {
                handle,
                pages: AtomicUsize::new(0),
            });
            ends.push(end);
        }
        Ok(QuicThreads {
            threads: threads.into(),
            _ends: ends,
        })
    }

    /// The threads as one endpoint takes them.
    pub fn runtime(&self) -> Arc<EndpointThreads> {
        Arc::new(EndpointThreads {
            threads: self.threads.clone(),
            next: AtomicUsize::new(0),
        })
    }
}

/// quinn's runtime of one endpoint: its own task runs on the sockets' thread, that of a connection
/// on the one [`EndpointThreads::seat`] gave last.
#[derive(Debug)]
pub struct EndpointThreads {
    threads: Arc<[Thread]>,
    next: AtomicUsize,
}

impl EndpointThreads {
    /// A place on the thread with the fewest pages, for the connection accepted next. Only the
    /// task that accepts the endpoint's connections asks.
    pub fn seat(&self) -> Seat {
        let pages = |i: &usize| self.threads[*i].pages.load(Ordering::Relaxed);
        let first = usize::from(self.threads.len() > 1);
        let at = (first..self.threads.len()).min_by_key(pages).unwrap_or(0);
        self.threads[at].pages.fetch_add(1, Ordering::Relaxed);
        self.next.store(at, Ordering::Relaxed);
        Seat {
            threads: self.threads.clone(),
            at,
            #[cfg(windows)]
            _tick: FineTick::new(),
        }
    }
}

impl Runtime for EndpointThreads {
    fn new_timer(&self, at: Instant) -> Pin<Box<dyn AsyncTimer>> {
        // Asked for by the task that waits for it, on its own thread.
        TokioRuntime.new_timer(at)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let at = self.next.load(Ordering::Relaxed);
        self.threads[at].handle.spawn(future);
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let _here = self.threads[0].handle.enter();
        TokioRuntime.wrap_udp_socket(socket)
    }

    fn now(&self) -> Instant {
        TokioRuntime.now()
    }
}

/// A page's place on its thread, until dropped.
#[derive(Debug)]
pub struct Seat {
    threads: Arc<[Thread]>,
    at: usize,
    #[cfg(windows)]
    _tick: FineTick,
}

impl Seat {
    pub fn handle(&self) -> &Handle {
        &self.threads[self.at].handle
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.threads[self.at].pages.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The system's finer tick, for as long as this lives. Without it a wait on Windows ends up to two
/// ticks of 15.6 ms late, and a path whose packets leave evenly (`wt::link`) gets a fraction of its
/// rate. A capture asks for it as well, where there is one.
#[cfg(windows)]
#[derive(Debug)]
struct FineTick;

#[cfg(windows)]
impl FineTick {
    fn new() -> FineTick {
        // SAFETY: the call only counts this user of the tick.
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        FineTick
    }
}

#[cfg(windows)]
impl Drop for FineTick {
    fn drop(&mut self) {
        // SAFETY: the tick was asked for once.
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_gets_the_thread_with_the_fewest() {
        let threads = QuicThreads::start().unwrap();
        let (one, other) = (threads.runtime(), threads.runtime());
        // The sockets' is no page's, but where it is the only one.
        let first = usize::from(threads.threads.len() > 1);
        let count = threads.threads.len() - first;
        let mut seats: Vec<Seat> = (0..count).map(|_| one.seat()).collect();
        let at: Vec<usize> = seats.iter().map(|seat| seat.at).collect();
        assert_eq!(at, (first..first + count).collect::<Vec<_>>());
        // Both endpoints fill the same threads.
        seats.push(other.seat());
        assert_eq!(seats[count].at, first);
        let left = seats.remove(count - 1).at;
        assert_eq!(other.seat().at, left, "one that left makes room");
    }

    #[test]
    fn the_tasks_run_there_and_end_with_the_threads() {
        let threads = QuicThreads::start().unwrap();
        let runtime = threads.runtime();
        let _seat = runtime.seat();
        let (tell, told) = std::sync::mpsc::channel();
        runtime.spawn(Box::pin(async move {
            let name = std::thread::current().name().map(str::to_string);
            tell.send(name).unwrap();
            std::future::pending::<()>().await;
            drop(tell);
        }));
        assert_eq!(told.recv().unwrap().as_deref(), Some("webtransport"));
        drop(threads);
        assert!(told.recv().is_err(), "the task is gone");
    }
}
