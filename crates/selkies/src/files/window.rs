/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an upload's pacing reads of its socket and sets on it, on Linux: the segments that
//! arrived, the window the kernel advertises, and a hold on it ([`super::pacing`]).

pub use std::os::fd::RawFd;

use super::gauge::window_step;
use super::pacing::Segments;

/// The receive window of an upload's socket, held to its allowance at each piece and given back as
/// it was when the upload ends ([`super::pacing::UplinkGauge::release_window`]): the connection
/// outlives the request. Not on drop: a request dropped with its connection has no socket to give
/// back. The listener speaks HTTP/1.1, so the request has its connection to itself, and its handler
/// runs in the connection's own task, so the descriptor is the connection's for as long as the
/// window is.
///
/// What holds the window is the receive buffer: a socket advertises no more than its buffer
/// has free, and a buffer the process sized stays that size (`SO_RCVBUF`). The clamp
/// (`TCP_WINDOW_CLAMP`) is set beside it, at each piece since the kernel moves it with the
/// buffer; by itself it holds little: the kernel stops lowering a window at four of the
/// segments the socket announces and rounds it up to the window scale's step. So the window
/// is held only where the buffer can be it. A kernel that cannot hand a sized buffer's sizing
/// back (`SO_BUF_LOCK`, Linux 5.14) would keep the connection's later requests at that
/// size, and its sockets are left alone ([`Window::of`]); and past what the kernel lets a
/// process size a buffer to (`net.core.rmem_max`), which a fast path with a long round trip
/// needs, the window is held at that limit, and the upload moves no faster than the limit
/// over its round trip. Handing the socket back to the kernel there would let the upload
/// stand the client's first hop full beside the session, or, where the clamp found at its
/// first piece is small, stall it at that clamp: the kernel raises a clamp only as its
/// tuning grows the buffer, and does not grow one already past what the clamp lets through.
///
/// A clamp set while the window stands at zero, where a sender faster than the allowance keeps
/// it, shuts the socket for good on Linux 5.15 to 6.6 (mended in 6.1.68 and 6.6.7, in no 5.15):
/// no read opens the window again. So the clamp is set only where the kernel tells that the
/// window is open ([`Window::offered`]). A kernel that does not tell, before Linux 6.2, has it
/// raised out of the way instead ([`Window::raise_clamp`]) and the window held by the buffer
/// alone, half of which is all it advertises, or by the raised clamp where that is less.
pub(super) struct Window {
    fd: RawFd,
    pub(super) mss: u32,
    /// The clamp and the receive buffer as found.
    was: (libc::c_int, libc::c_int),
    /// The window asked for last, 0 before any.
    pub(super) set: u32,
    /// Whether the receive buffer is held to the window, the kernel's sizing of it off.
    pub(super) held: bool,
    /// The most the kernel has shown it sizes a buffer for, once it has refused a window.
    most: Option<libc::c_int>,
}

/// `SO_BUF_LOCK` and its receive bit (Linux 5.14): which of a socket's buffers the process
/// sized, cleared to hand the sizing back to the kernel.
pub(crate) const SO_BUF_LOCK: libc::c_int = 72;
pub(crate) const SOCK_RCVBUF_LOCK: libc::c_int = 2;
/// Where `struct tcp_info` keeps the least round trip the connection has measured, in
/// microseconds (`tcpi_min_rtt`, Linux 4.6), all ones before any.
const TCPI_MIN_RTT: usize = 148;
/// The segments that brought data (`tcpi_data_segs_in`, Linux 4.6), those of them that came out of
/// order (`tcpi_rcv_ooopack`, Linux 5.4), and the window last advertised (Linux 6.2).
const TCPI_DATA_SEGS_IN: usize = 152;
const TCPI_RCV_OOOPACK: usize = 224;
pub(super) const TCPI_RCV_WND: usize = 232;

/// The `u32` fields of `struct tcp_info` at the offsets `at` for the socket `fd`, or `None` where
/// it is no TCP socket or its kernel's struct ends before one of them.
pub(super) fn tcp_info<const N: usize>(fd: RawFd, at: [usize; N]) -> Option<[u32; N]> {
    let mut info = [0u8; TCPI_RCV_WND + 4];
    let mut len = libc::socklen_t::try_from(info.len()).ok()?;
    // SAFETY: getsockopt writes at most `len` bytes into the buffer it is given.
    let done = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    let told = info.get(..usize::try_from(len).ok()?)?;
    let mut fields = [0; N];
    for (field, at) in fields.iter_mut().zip(at) {
        *field = u32::from_ne_bytes(told.get(at..at + 4)?.try_into().ok()?);
    }
    (done == 0).then_some(fields)
}

/// How many segments with data have arrived on the TCP socket `fd`, and how many of them out of
/// order, or `None` where its kernel does not count those (before Linux 5.4).
pub fn segments(fd: RawFd) -> Option<Segments> {
    let [arrived, disordered] = tcp_info(fd, [TCPI_DATA_SEGS_IN, TCPI_RCV_OOOPACK])?;
    Some(Segments {
        arrived,
        disordered,
    })
}

impl Window {
    /// The socket's window as it stands and its segment size, or `None` where the
    /// descriptor is no TCP socket or its kernel cannot hand a buffer's sizing back.
    pub(super) fn of(fd: RawFd) -> Option<Window> {
        let clamp = socket_option(fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP)?;
        let mss = socket_option(fd, libc::IPPROTO_TCP, libc::TCP_MAXSEG)?;
        let buffer = socket_option(fd, libc::SOL_SOCKET, libc::SO_RCVBUF)?;
        socket_option(fd, libc::SOL_SOCKET, SO_BUF_LOCK)?;
        Some(Window {
            fd,
            mss: u32::try_from(mss).ok()?,
            was: (clamp, buffer),
            set: 0,
            held: false,
            most: None,
        })
    }

    /// Whether the window asked for last is past the most the kernel sizes a buffer for.
    pub(super) fn short(&self) -> bool {
        self.most
            .is_some_and(|most| i64::from(self.set) > i64::from(most))
    }

    /// The least round trip the socket's own connection has measured, in seconds: its
    /// handshake's at the least, from before the upload's first byte.
    pub(super) fn least_round_trip(&self) -> Option<f64> {
        let us = tcp_info(self.fd, [TCPI_MIN_RTT])?[0];
        (us != u32::MAX).then(|| f64::from(us) / 1e6)
    }

    /// The window the socket last advertised (`tcpi_rcv_wnd`, Linux 6.2), or `None` where
    /// the kernel does not tell it. It stays over the window held until what was advertised
    /// before the hold has been used up.
    pub(super) fn offered(&self) -> Option<u32> {
        Some(tcp_info(self.fd, [TCPI_RCV_WND])?[0])
    }

    /// Advertise no more than `window` bytes from here on, moved where that differs from
    /// the window set by an eighth or more, and no more than the most the kernel sizes a
    /// buffer for once it has refused one.
    pub(super) fn hold(&mut self, window: u32) {
        let window = window_step(self.set, window);
        let mut wanted = libc::c_int::try_from(window).unwrap_or(libc::c_int::MAX);
        wanted = self.most.map_or(wanted, |most| wanted.min(most));
        if wanted > 0 && (window != self.set || !self.held) {
            if !self.held && self.offered().is_none() {
                self.raise_clamp();
            }
            // The kernel keeps twice what it is asked for, for its own bookkeeping, and no
            // more than its limit for a process: short of twice, the buffer is that limit,
            // which holds the window there and is not asked past again. A buffer the kernel
            // would not size at all leaves the socket the kernel's.
            let kept = set_socket_option(self.fd, libc::SOL_SOCKET, libc::SO_RCVBUF, wanted)
                .then(|| socket_option(self.fd, libc::SOL_SOCKET, libc::SO_RCVBUF))
                .flatten();
            match kept {
                Some(kept) if kept >= wanted.saturating_mul(2) => self.held = true,
                Some(kept) if kept > 1 => {
                    wanted = kept / 2;
                    self.most = Some(wanted);
                    self.held = true;
                }
                _ => {
                    self.most = Some(0);
                    self.loosen();
                }
            }
        }
        if self.held
            && self.offered().is_some_and(|offered| offered > 0)
            && socket_option(self.fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP) != Some(wanted)
        {
            set_socket_option(self.fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP, wanted);
        }
        self.set = window;
    }

    /// Raise the clamp where setting it could shut the window for good. An accepted socket has its
    /// first buffer's, and keeps it once the process sizes the buffer. A low-water mark takes a
    /// buffer the process has not sized along with it, the clamp too, and leaves what the socket
    /// may advertise alone; it is back at one byte before anything waits. The clamp ends at the
    /// most the kernel's own tuning gives one, half of the greatest `net.ipv4.tcp_rmem`: 3 MiB
    /// as the kernel comes, past which a hold goes only where `net.core.rmem_max` was raised.
    fn raise_clamp(&self) {
        for mark in [libc::c_int::MAX, 1] {
            set_socket_option(self.fd, libc::SOL_SOCKET, libc::SO_RCVLOWAT, mark);
        }
    }

    /// Hand the socket back to the kernel: the buffer's sizing, which grows it from where it
    /// stands for what flows, and the clamp as it was found, where a hold sets it. Where the
    /// window stands at zero both are raised instead ([`Window::raise_clamp`]): with the hold's
    /// clamp left on it, the socket could stay at that window.
    fn loosen(&mut self) {
        if let Some(locks) = socket_option(self.fd, libc::SOL_SOCKET, SO_BUF_LOCK) {
            set_socket_option(
                self.fd,
                libc::SOL_SOCKET,
                SO_BUF_LOCK,
                locks & !SOCK_RCVBUF_LOCK,
            );
        }
        match self.offered() {
            // The first hold has raised it.
            None => {}
            Some(0) => self.raise_clamp(),
            Some(_) => {
                set_socket_option(
                    self.fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_WINDOW_CLAMP,
                    self.was.0,
                );
            }
        }
        self.held = false;
    }

    /// Give the window back as it was found: the buffer no smaller than it was, or than a
    /// process may size one (`net.core.rmem_max`, past which only the kernel's own tuning
    /// grows it back), its sizing the kernel's, the clamp its value, or both more where the
    /// window stands at zero ([`Window::loosen`]). A hold loosened since leaves the buffer where
    /// it sized it, or where the kernel's tuning has grown it from there, which is left as it is.
    pub(super) fn release(&mut self) {
        if self.set == 0 {
            return;
        }
        let smaller = socket_option(self.fd, libc::SOL_SOCKET, libc::SO_RCVBUF)
            .is_some_and(|buffer| buffer < self.was.1);
        if self.held || smaller {
            set_socket_option(self.fd, libc::SOL_SOCKET, libc::SO_RCVBUF, self.was.1 / 2);
        }
        self.loosen();
        self.set = 0;
    }
}

/// An int option of a socket, or `None` where the kernel refuses.
pub(crate) fn socket_option(
    fd: RawFd,
    level: libc::c_int,
    option: libc::c_int,
) -> Option<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).ok()?;
    // SAFETY: getsockopt writes at most `len` bytes into the int it is given.
    let done =
        unsafe { libc::getsockopt(fd, level, option, (&raw mut value).cast(), &raw mut len) };
    (done == 0).then_some(value)
}

/// Set an int option of a socket; whether the kernel took it.
pub(super) fn set_socket_option(
    fd: RawFd,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> bool {
    let len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(4);
    // SAFETY: setsockopt reads `len` bytes of the int it is given.
    unsafe { libc::setsockopt(fd, level, option, (&raw const value).cast(), len) == 0 }
}

/// Whether a hold or a release has left the clamp of the socket `fd` at `at`: past it where the
/// kernel does not tell the window, the clamp raised out of its way for good there.
#[cfg(test)]
pub(super) fn clamped(fd: RawFd, at: libc::c_int) -> bool {
    let clamp = socket_option(fd, libc::IPPROTO_TCP, libc::TCP_WINDOW_CLAMP);
    clamp == Some(at) || clamp > Some(at) && tcp_info(fd, [TCPI_RCV_WND]).is_none()
}
