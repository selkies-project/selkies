/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Reads of a client's shared memory from every thread of an encode.
//!
//! A client may shrink the file behind its `wl_shm` pool at any moment, and a read past the end
//! of it then raises SIGBUS. smithay's guard turns that into an error on the thread that took the
//! buffer (`with_buffer_contents`), and lets it end the process on any other, where the encoders
//! read most of a frame. A [`SharedReads`] covers the pool for all of them: the handler here maps
//! zeros over a pool cut short, as smithay's does, and hands a fault anywhere else on to
//! smithay's, which it is placed after.

use std::ffi::{c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Pools read at once, over what the captures of every display could.
const POOLS: usize = 64;

/// A pool being read: `start..end`, empty while the slot is free or being filled.
struct Slot {
    taken: AtomicBool,
    start: AtomicUsize,
    end: AtomicUsize,
    cut: AtomicBool,
}

static READS: [Slot; POOLS] = [const {
    Slot {
        taken: AtomicBool::new(false),
        start: AtomicUsize::new(0),
        end: AtomicUsize::new(0),
        cut: AtomicBool::new(false),
    }
}; POOLS];

/// The action in place before the handler here.
static BEFORE: OnceLock<libc::sigaction> = OnceLock::new();

/// A pool's mapping, readable from any thread until this is dropped.
pub(crate) struct SharedReads(&'static Slot);

impl SharedReads {
    /// Cover the `len` bytes mapped at `ptr`, from inside smithay's own access to them; `None`
    /// where no slot is free or the handler could not be placed.
    pub(crate) fn of(ptr: *const u8, len: usize) -> Option<Self> {
        if !placed() {
            return None;
        }
        let slot = READS
            .iter()
            .find(|slot| !slot.taken.swap(true, Ordering::SeqCst))?;
        slot.cut.store(false, Ordering::SeqCst);
        slot.start.store(ptr as usize, Ordering::SeqCst);
        slot.end.store(ptr as usize + len, Ordering::SeqCst);
        Some(Self(slot))
    }

    /// Whether the file was found cut short, so some of what was read is not the client's.
    pub(crate) fn cut(&self) -> bool {
        self.0.cut.load(Ordering::SeqCst)
    }
}

impl Drop for SharedReads {
    fn drop(&mut self) {
        self.0.end.store(0, Ordering::SeqCst);
        self.0.start.store(0, Ordering::SeqCst);
        self.0.taken.store(false, Ordering::SeqCst);
    }
}

/// Place the handler, once.
fn placed() -> bool {
    static PLACED: OnceLock<bool> = OnceLock::new();
    *PLACED.get_or_init(|| {
        // SAFETY: reads the action in place, then replaces it with a handler that touches
        // atomics and makes system calls alone; `BEFORE` is set before the handler can run.
        unsafe {
            let mut before: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGBUS, std::ptr::null(), &mut before) != 0 {
                return false;
            }
            let _ = BEFORE.set(before);
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigbus as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER | libc::SA_ONSTACK;
            libc::sigaction(libc::SIGBUS, &action, std::ptr::null_mut()) == 0
        }
    })
}

extern "C" fn on_sigbus(signal: c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: the kernel hands a SA_SIGINFO handler the fault's siginfo.
    let at = unsafe { (*info).si_addr() } as usize;
    let mut covered = false;
    for slot in &READS {
        let start = slot.start.load(Ordering::SeqCst);
        let end = slot.end.load(Ordering::SeqCst);
        if !(start..end).contains(&at) || slot.start.load(Ordering::SeqCst) != start {
            continue;
        }
        slot.cut.store(true, Ordering::SeqCst);
        // SAFETY: the pool's own mapping, which its reader keeps in place, replaced whole by
        // zeros at the same address and size.
        let zeros = unsafe {
            libc::mmap(
                start as *mut c_void,
                end - start,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        covered |= zeros != libc::MAP_FAILED;
    }
    if covered {
        return;
    }
    let Some(before) = BEFORE.get() else { return };
    // SAFETY: the action read before this one replaced it, called as its flags say, or put back
    // for the fault to raise again.
    unsafe {
        if before.sa_sigaction == libc::SIG_DFL
            || before.sa_sigaction == libc::SIG_IGN
            || before.sa_flags & libc::SA_SIGINFO == 0
        {
            libc::sigaction(libc::SIGBUS, before, std::ptr::null_mut());
        } else {
            let next: extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void) =
                std::mem::transmute(before.sa_sigaction);
            next(signal, info, context);
        }
    }
}
