/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! PipeWire sink: an input as a `Midi/Source` node with one output port.
//!
//! The node is a `pw_filter`, as in PipeWire's own MIDI example, for two reasons: its port can say
//! that it is a physical one, which is what programs look for when they connect the MIDI inputs by
//! themselves, and its process callback is handed the cycle's clock. That callback runs on
//! PipeWire's real-time thread, so it takes messages off a queue made beforehand, allocates
//! nothing, and waits for nothing.
//!
//! A cycle plays what fell due during the one before it, each message on its own frame
//! ([`Cycle::frame`]), which is what PipeWire's bridge does for the machine's own MIDI devices.
//! Played on the first frame of the next cycle instead, a message would sound sooner by a different
//! amount every time, up to a whole cycle (21 ms at 1024 frames and 48 kHz), and an even run of
//! notes would come out uneven.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use super::{Event, MAX_MESSAGE};
use crate::pipewire::*;

/// The size asked for the port's buffers: any message fits beside what else a cycle plays.
const BUFFER_SIZE: usize = 2 * MAX_MESSAGE;
/// The least a buffer may be, as in PipeWire's own MIDI nodes.
const BUFFER_MIN: i32 = 4096;
/// The most the messages of one cycle come to in a reader, whose mixer writes them, as MIDI 2.0
/// packets for some, into a buffer that may be as small as this, and loses the whole cycle where
/// they do not fit.
const CYCLE_MAX: usize = 4096;
/// Messages the process callback has at hand, more than one cycle plays.
const READY: usize = 256;
/// How long a new node may take to reach the graph.
const CONNECT: Duration = Duration::from_secs(3);
/// How long a graph that runs may go without a cycle before messages are no longer kept for it:
/// several of the longest cycles there are.
const STALL: Duration = Duration::from_millis(500);

/// `SPA_PARAM_EnumFormat`: a stream of controls, their kind left open.
///
/// PipeWire adds a format of its own for the port's `format.dsp`, and from 1.4 on that one is
/// MIDI 1.0 bytes alone. It does not link to a port that takes MIDI 2.0 packets, as those of 1.4's
/// own tools and ALSA bridge do. Offered this format as well the two agree, and the graph converts.
fn format_pod() -> Vec<u8> {
    object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT, |p| {
        prop(p, SPA_FORMAT_MEDIA_TYPE, |v| {
            pod_id(v, SPA_MEDIA_TYPE_APPLICATION)
        });
        prop(p, SPA_FORMAT_MEDIA_SUBTYPE, |v| {
            pod_id(v, SPA_MEDIA_SUBTYPE_CONTROL)
        });
    })
}

/// `SPA_PARAM_Buffers`: the size of a cycle's buffer.
fn buffers_pod() -> Vec<u8> {
    object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, |p| {
        prop(p, SPA_PARAM_BUFFERS_SIZE, |v| {
            pod_choice_int(
                v,
                SPA_CHOICE_RANGE,
                &[BUFFER_SIZE as i32, BUFFER_MIN, i32::MAX],
            )
        });
    })
}

/// A sequence pod written in place into a port's buffer: MIDI messages, each with its frame.
struct Sequence<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl<'a> Sequence<'a> {
    /// The pod's header and its unit, which is frames.
    const HEAD: usize = 16;
    /// A control's frame, kind, and the header of the bytes it carries.
    const CONTROL: usize = 16;

    /// An empty sequence in `out`, or `None` where not even that fits.
    fn new(out: &'a mut [u8]) -> Option<Self> {
        let head = out.get_mut(..Self::HEAD)?;
        head.fill(0);
        head[4..8].copy_from_slice(&SPA_TYPE_SEQUENCE.to_ne_bytes());
        Some(Self {
            out,
            len: Self::HEAD,
        })
    }

    fn is_empty(&self) -> bool {
        self.len == Self::HEAD
    }

    /// Append `message` on `frame`; false, with nothing written, where it does not fit.
    fn push(&mut self, frame: u32, message: &[u8]) -> bool {
        let len = Self::CONTROL + message.len().next_multiple_of(8);
        let Some(room) = self.out.get_mut(self.len..self.len + len) else {
            return false;
        };
        let (head, body) = room.split_at_mut(Self::CONTROL);
        let words = [
            frame,
            SPA_CONTROL_MIDI,
            message.len() as u32,
            SPA_TYPE_BYTES,
        ];
        for (cell, word) in head.as_chunks_mut().0.iter_mut().zip(words) {
            *cell = word.to_ne_bytes();
        }
        let (bytes, pad) = body.split_at_mut(message.len());
        bytes.copy_from_slice(message);
        pad.fill(0);
        self.len += len;
        true
    }

    /// Write the pod's size and return how many bytes of the buffer it takes.
    fn finish(self) -> usize {
        let size = (self.len - 8) as u32;
        self.out[..4].copy_from_slice(&size.to_ne_bytes());
        self.len
    }
}

/// What a message of `len` bytes comes to in a reader at most: a control for each MIDI 2.0 packet,
/// which holds six bytes of a SysEx, or any other message whole.
fn read_size(len: usize) -> usize {
    (Sequence::CONTROL + 8) * len.div_ceil(6)
}

/// The stretch of time whose messages one graph cycle plays: the cycle's length, up to the moment
/// it began.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cycle {
    begins: i64,
    ends: i64,
    frames: u32,
}

impl Cycle {
    /// The stretch for the cycle `clock` describes, or `None` for a clock that says nothing.
    fn of(clock: &SpaIoClock) -> Option<Cycle> {
        let SpaFraction { num, denom } = clock.rate;
        let frames = u32::try_from(clock.duration).ok()?;
        if num == 0 || denom == 0 || frames == 0 {
            return None;
        }
        let length = u128::from(frames) * u128::from(num) * 1_000_000_000 / u128::from(denom);
        let ends = i64::try_from(clock.nsec).ok()?;
        Some(Cycle {
            begins: ends - i64::try_from(length).ok()?,
            ends,
            frames,
        })
    }

    /// The frame a message due at `due` sounds on: the first for one that is late, and `None` for
    /// one the next cycle plays.
    fn frame(&self, due: i64) -> Option<u32> {
        if due >= self.ends {
            return None;
        }
        let into = i128::from((due - self.begins).max(0));
        let length = i128::from((self.ends - self.begins).max(1));
        let frame = u32::try_from(into * i128::from(self.frames) / length).unwrap_or(u32::MAX);
        Some(frame.min(self.frames - 1))
    }
}

/// A message on its way to the graph, and the run of the node it was meant for.
struct Queued {
    event: Event,
    run: u32,
}

/// What the process callback keeps from one cycle to the next.
struct Pending {
    queue: Receiver<Queued>,
    /// What has come off the queue and is not due yet. It is made as large as it gets.
    ahead: VecDeque<Queued>,
    /// Takes back what is done with, since freeing a SysEx here could wait for another thread.
    spent: SyncSender<Queued>,
}

impl Pending {
    /// Write the messages `cycle` plays into `out` and return the length of the pod, how many
    /// messages are done with, and how many of those no such buffer can hold, which are lost. A
    /// message of an earlier `run` was for a listener that is gone, and is dropped; without a cycle
    /// everything is played at once. What comes to more than [`CYCLE_MAX`] is left to the next
    /// cycle, and a message that does by itself has a cycle of its own.
    fn fill(&mut self, out: &mut [u8], cycle: Option<Cycle>, run: u32) -> (usize, usize, usize) {
        while self.ahead.len() < READY
            && let Ok(queued) = self.queue.try_recv()
        {
            self.ahead.push_back(queued);
        }
        let Some(mut pod) = Sequence::new(out) else {
            return (0, 0, 0);
        };
        let mut done = 0;
        let mut lost = 0;
        let mut size = Sequence::HEAD;
        while let Some(Queued { event, run: of }) = self.ahead.front() {
            if *of == run {
                let Some(frame) = cycle.map_or(Some(0), |c| c.frame(event.due)) else {
                    break;
                };
                size += read_size(event.message.bytes().len());
                if size > CYCLE_MAX && !pod.is_empty() {
                    break;
                }
                if !pod.push(frame, event.message.bytes()) {
                    if !pod.is_empty() {
                        break;
                    }
                    lost += 1;
                }
            }
            if let Some(queued) = self.ahead.pop_front() {
                let _ = self.spent.try_send(queued);
            }
            done += 1;
        }
        (pod.finish(), done, lost)
    }
}

/// State shared with the filter's callbacks (handed to PipeWire as the listener's user data).
struct Shared {
    api: Api,
    port: AtomicPtr<c_void>,
    state: AtomicI32,
    /// Counts the times the node began to run, each for a listener of its own.
    run: AtomicU32,
    /// Counts the cycles played.
    cycles: AtomicU32,
    /// Messages sent and not yet played.
    waiting: AtomicUsize,
    /// Messages longer than the port's buffers, until [`Node::tell_lost`] has told of them.
    lost: AtomicUsize,
    /// The process callback's alone.
    pending: UnsafeCell<Pending>,
}

// SAFETY: `pending` is touched by the process callback alone, which PipeWire never runs twice at
// once; everything else is atomic or never written after the node is made.
unsafe impl Sync for Shared {}

/// Follow the filter's state and count its runs.
///
/// # Safety
/// `data` is the node's [`Shared`], which outlives the filter, and `error` a C string or null.
unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    new: c_int,
    error: *const c_char,
) {
    unsafe {
        let shared = &*(data as *const Shared);
        if new == PW_FILTER_STATE_STREAMING {
            shared.run.fetch_add(1, Ordering::Release);
        }
        shared.state.store(new, Ordering::Release);
        if new == PW_FILTER_STATE_ERROR {
            let reason = if error.is_null() {
                "no reason given".into()
            } else {
                CStr::from_ptr(error).to_string_lossy()
            };
            eprintln!("[midi] PipeWire node failed: {reason}");
        }
    }
}

/// Play one cycle of the graph.
///
/// # Safety
/// `data` is the node's [`Shared`], which outlives the filter, and `clock` the cycle's or null.
/// PipeWire runs one cycle of a filter at a time.
unsafe extern "C" fn on_process(data: *mut c_void, clock: *const SpaIoClock) {
    // SAFETY: a buffer taken from the port is this function's until it is queued again, and its
    // data, mapped as the port asks, is as long as its `maxsize` says.
    unsafe {
        let shared = &*(data as *const Shared);
        let port = shared.port.load(Ordering::Acquire);
        if port.is_null() {
            return;
        }
        let buffer = (shared.api.filter_dequeue_buffer)(port);
        if buffer.is_null() {
            return;
        }
        let spa = (*buffer).buffer;
        if !spa.is_null() && (*spa).n_datas >= 1 {
            let d = &*(*spa).datas;
            if !d.data.is_null() && !d.chunk.is_null() {
                let out = slice::from_raw_parts_mut(d.data as *mut u8, d.maxsize as usize);
                let cycle = clock.as_ref().and_then(Cycle::of);
                let run = shared.run.load(Ordering::Acquire);
                let (written, done, lost) = (*shared.pending.get()).fill(out, cycle, run);
                *d.chunk = SpaChunk {
                    offset: 0,
                    size: written as u32,
                    stride: 1,
                    flags: 0,
                };
                shared.waiting.fetch_sub(done, Ordering::Release);
                shared.lost.fetch_add(lost, Ordering::Relaxed);
            }
        }
        (shared.api.filter_queue_buffer)(port, buffer);
        shared.cycles.fetch_add(1, Ordering::Release);
    }
}

/// An input's node in the graph; dropping it takes it out.
pub struct Node {
    api: Api,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    filter: *mut c_void,
    _hook: Box<[u64; 8]>,
    _events: Box<PwFilterEvents>,
    queue: SyncSender<Queued>,
    /// What the process callback is done with, to be freed here.
    spent: Receiver<Queued>,
    shared: Arc<Shared>,
    /// Whether the graph has stopped taking messages.
    stalled: bool,
}

// SAFETY: the PipeWire objects are reached under the thread loop's lock alone, from any thread.
unsafe impl Send for Node {}

impl Node {
    /// Connect to the PipeWire daemon and publish a source called `name`; fails where the library
    /// or the daemon is missing.
    pub fn open(name: &str) -> Result<Node, String> {
        let api = *api()?;
        let name = CString::new(name).map_err(|_| "a name cannot hold a NUL".to_string())?;
        let (queue, received) = sync_channel(READY);
        // Room for all there can be between two messages: a full queue, as many off it, and one sent.
        let (done, spent) = sync_channel(2 * READY + 1);
        let shared = Arc::new(Shared {
            api,
            port: AtomicPtr::new(ptr::null_mut()),
            state: AtomicI32::new(PW_FILTER_STATE_UNCONNECTED),
            run: AtomicU32::new(0),
            cycles: AtomicU32::new(0),
            waiting: AtomicUsize::new(0),
            lost: AtomicUsize::new(0),
            pending: UnsafeCell::new(Pending {
                queue: received,
                ahead: VecDeque::with_capacity(READY),
                spent: done,
            }),
        });
        unsafe {
            let thread_loop = (api.thread_loop_new)(c"pixelflux-midi-pw".as_ptr(), ptr::null());
            if thread_loop.is_null() {
                return Err("pw_thread_loop_new failed".into());
            }
            let mut node = Node {
                api,
                thread_loop,
                context: ptr::null_mut(),
                core: ptr::null_mut(),
                filter: ptr::null_mut(),
                _hook: Box::new([0; 8]),
                _events: Box::new(PwFilterEvents {
                    state_changed: Some(on_state_changed),
                    process: Some(on_process),
                    ..PwFilterEvents::empty()
                }),
                queue,
                spent,
                shared,
                stalled: false,
            };
            let pw_loop = (api.thread_loop_get_loop)(thread_loop);
            node.context = (api.context_new)(pw_loop, ptr::null_mut(), 0);
            if node.context.is_null() {
                return Err("pw_context_new failed".into());
            }
            if (api.thread_loop_start)(thread_loop) < 0 {
                return Err("pw_thread_loop_start failed".into());
            }
            (api.thread_loop_lock)(thread_loop);
            let connected = node.connect(&name);
            (api.thread_loop_unlock)(thread_loop);
            connected?;
            let deadline = Instant::now() + CONNECT;
            while node.state() < PW_FILTER_STATE_PAUSED {
                if node.state() == PW_FILTER_STATE_ERROR {
                    return Err("the node was refused".into());
                }
                if Instant::now() >= deadline {
                    return Err("the daemon does not answer".into());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok(node)
        }
    }

    /// Make the filter and its port and put them in the graph.
    ///
    /// # Safety
    /// The thread loop's lock is held.
    unsafe fn connect(&mut self, name: &CStr) -> Result<(), String> {
        let api = self.api;
        unsafe {
            self.core = (api.context_connect)(self.context, ptr::null_mut(), 0);
            if self.core.is_null() {
                return Err("no PipeWire daemon reachable".into());
            }
            let of_node = properties(
                &api,
                &[
                    (c"media.class", c"Midi/Source"),
                    (c"node.name", name),
                    (c"node.description", name),
                    (c"node.virtual", c"true"),
                ],
            );
            self.filter = (api.filter_new)(self.core, name.as_ptr(), of_node);
            if self.filter.is_null() {
                return Err("pw_filter_new failed".into());
            }
            (api.filter_add_listener)(
                self.filter,
                self._hook.as_mut_ptr() as *mut c_void,
                &*self._events,
                Arc::as_ptr(&self.shared) as *mut c_void,
            );
            let of_port = properties(
                &api,
                &[
                    (c"format.dsp", c"8 bit raw midi"),
                    (c"port.name", c"output"),
                    (c"port.physical", c"true"),
                    (c"port.terminal", c"true"),
                ],
            );
            let pods = [format_pod(), buffers_pod()];
            let mut params = pods.each_ref().map(|pod| pod.as_ptr() as *const c_void);
            let port = (api.filter_add_port)(
                self.filter,
                PW_DIRECTION_OUTPUT,
                PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                size_of::<*mut c_void>(),
                of_port,
                params.as_mut_ptr(),
                params.len() as u32,
            );
            if port.is_null() {
                return Err("pw_filter_add_port failed".into());
            }
            self.shared.port.store(port, Ordering::Release);
            let rc =
                (api.filter_connect)(self.filter, PW_FILTER_FLAG_RT_PROCESS, ptr::null_mut(), 0);
            if rc < 0 {
                return Err(format!("pw_filter_connect failed ({rc})"));
            }
        }
        Ok(())
    }

    fn state(&self) -> c_int {
        self.shared.state.load(Ordering::Acquire)
    }

    /// Whether the node has left the graph: the daemon went away, or refused it.
    pub fn failed(&self) -> bool {
        self.state() <= PW_FILTER_STATE_UNCONNECTED
    }

    fn cycles(&self) -> u32 {
        self.shared.cycles.load(Ordering::Acquire)
    }

    /// Hand a message to the graph, which plays it one cycle after it is due, waiting for room
    /// while the graph takes messages at all. False where it is lost: while nothing is linked to
    /// the node, as a key pressed on an instrument nobody plugged in, or the graph stands still.
    pub fn send(&mut self, event: Event) -> bool {
        self.tell_lost();
        while self.spent.try_recv().is_ok() {}
        let mut queued = Queued { event, run: 0 };
        let mut last = (self.cycles(), Instant::now());
        while self.state() == PW_FILTER_STATE_STREAMING {
            // After the state, since a run is counted before the node is seen to stream.
            queued.run = self.shared.run.load(Ordering::Acquire);
            // Counted first, since the graph may play it before this returns.
            self.shared.waiting.fetch_add(1, Ordering::Release);
            match self.queue.try_send(queued) {
                Ok(()) => {
                    self.stalled = false;
                    return true;
                }
                Err(TrySendError::Full(back) | TrySendError::Disconnected(back)) => queued = back,
            }
            self.shared.waiting.fetch_sub(1, Ordering::Release);
            if self.cycles() != last.0 {
                last = (self.cycles(), Instant::now());
            }
            if self.stalled || last.1.elapsed() >= STALL {
                self.stalled = true;
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    /// Log the messages the process callback found too long for a buffer, which may not log itself.
    fn tell_lost(&self) {
        let lost = self.shared.lost.swap(0, Ordering::Relaxed);
        if lost > 0 {
            eprintln!("[midi] Messages longer than PipeWire's buffers, and lost: {lost}.");
        }
    }

    /// Wait until everything sent has been played and read, for `limit` at most.
    pub fn drain(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut last = None;
        while self.state() == PW_FILTER_STATE_STREAMING && Instant::now() < deadline {
            let cycles = self.cycles();
            if self.shared.waiting.load(Ordering::Acquire) == 0 {
                // The listener reads the last message in the cycle that plays it, and its node
                // runs after this one.
                if cycles.wrapping_sub(*last.get_or_insert(cycles)) >= 2 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.tell_lost();
    }
}

/// A set of PipeWire properties, which the call it is handed to takes over.
///
/// # Safety
/// `api` is the loaded library's.
unsafe fn properties(api: &Api, entries: &[(&CStr, &CStr)]) -> *mut c_void {
    unsafe {
        let set = (api.properties_new)(ptr::null::<c_char>());
        if !set.is_null() {
            for (key, value) in entries {
                (api.properties_set)(set, key.as_ptr(), value.as_ptr());
            }
        }
        set
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        unsafe {
            (self.api.thread_loop_lock)(self.thread_loop);
            if !self.filter.is_null() {
                (self.api.filter_disconnect)(self.filter);
                self.shared.port.store(ptr::null_mut(), Ordering::Release);
                (self.api.filter_destroy)(self.filter);
            }
            if !self.core.is_null() {
                (self.api.core_disconnect)(self.core);
            }
            (self.api.thread_loop_unlock)(self.thread_loop);
            (self.api.thread_loop_stop)(self.thread_loop);
            if !self.context.is_null() {
                (self.api.context_destroy)(self.context);
            }
            (self.api.thread_loop_destroy)(self.thread_loop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Message;
    use super::*;

    fn word(pod: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(pod[at..at + 4].try_into().unwrap())
    }

    /// The frames and messages of a sequence pod.
    fn read(pod: &[u8]) -> Vec<(u32, Vec<u8>)> {
        assert_eq!(word(pod, 0) as usize, pod.len() - 8, "the size it states");
        assert_eq!(word(pod, 4), SPA_TYPE_SEQUENCE);
        assert_eq!((word(pod, 8), word(pod, 12)), (0, 0), "counted in frames");
        let mut controls = Vec::new();
        let mut at = 16;
        while at < pod.len() {
            assert_eq!(word(pod, at + 4), SPA_CONTROL_MIDI);
            assert_eq!(word(pod, at + 12), SPA_TYPE_BYTES);
            let len = word(pod, at + 8) as usize;
            controls.push((word(pod, at), pod[at + 16..at + 16 + len].to_vec()));
            at += 16 + len.next_multiple_of(8);
        }
        assert_eq!(at, pod.len(), "every control ends on eight bytes");
        controls
    }

    /// A cycle of 1024 frames at 48 kHz that began at `nsec`.
    fn clock(nsec: u64) -> SpaIoClock {
        SpaIoClock {
            flags: 0,
            id: 0,
            name: [0; 64],
            nsec,
            rate: SpaFraction {
                num: 1,
                denom: 48_000,
            },
            position: 0,
            duration: 1024,
        }
    }

    fn pending(events: &[(i64, &[u8], u32)]) -> Pending {
        let (queue, received) = sync_channel(READY);
        for (due, bytes, run) in events {
            let message = Message::new(bytes).unwrap();
            let event = Event { due: *due, message };
            queue.send(Queued { event, run: *run }).unwrap();
        }
        Pending {
            queue: received,
            ahead: VecDeque::with_capacity(READY),
            spent: sync_channel(READY).0,
        }
    }

    #[test]
    fn a_cycle_plays_what_fell_due_during_the_one_before() {
        const START: i64 = 1_000_000_000;
        let cycle = Cycle::of(&clock(START as u64)).unwrap();
        assert_eq!(cycle.begins, START - 21_333_333);
        for (due, frame) in [
            (START - 21_333_333, Some(0)),
            (START - 10_666_666, Some(512)),
            (START - 1, Some(1023)),
            (START, None),
            (START - 60_000_000, Some(0)),
        ] {
            assert_eq!(cycle.frame(due), frame, "due {} ns before", START - due);
        }
    }

    #[test]
    fn an_even_run_stays_even_across_cycles() {
        // Notes 5 ms apart, over cycles of 21.3 ms: 240 frames between each two, whatever cycle
        // each of them falls in.
        const FIRST: i64 = 1_000_003_000;
        const LENGTH: i64 = 21_333_333;
        let mut heard = Vec::new();
        for n in 0..12 {
            let nsec = 1_000_000_000 + n * LENGTH;
            let cycle = Cycle::of(&clock(nsec as u64)).unwrap();
            for note in 0..40 {
                let due = FIRST + note * 5_000_000;
                if due >= nsec - LENGTH && due < nsec {
                    heard.push(n * 1024 + i64::from(cycle.frame(due).unwrap()));
                }
            }
        }
        assert_eq!(heard.len(), 40);
        for pair in heard.windows(2) {
            assert!((239..=241).contains(&(pair[1] - pair[0])), "{heard:?}");
        }
    }

    #[test]
    fn a_clock_that_says_nothing_places_nothing() {
        for change in [
            |c: &mut SpaIoClock| c.rate.denom = 0,
            |c: &mut SpaIoClock| c.rate.num = 0,
            |c: &mut SpaIoClock| c.duration = 0,
            |c: &mut SpaIoClock| c.nsec = u64::MAX,
        ] {
            let mut silent = clock(5);
            change(&mut silent);
            assert_eq!(Cycle::of(&silent), None);
        }
    }

    #[test]
    fn a_cycle_s_pod_carries_its_messages_and_leaves_the_rest() {
        let nsec = 1_000_000_000;
        let cycle = Cycle::of(&clock(nsec));
        let sysex = [0xF0, 1, 2, 3, 4, 5, 6, 7, 0xF7];
        let mut pending = pending(&[
            (nsec as i64 - 10_666_666, &[0x90, 60, 100], 1),
            (nsec as i64 - 10_666_666, &sysex, 1),
            (nsec as i64 - 1, &[0xF8], 1),
            (nsec as i64 + 1, &[0x80, 60, 0], 1),
        ]);
        let mut out = vec![0xAA; 256];
        let (len, done, _) = pending.fill(&mut out, cycle, 1);
        assert_eq!(done, 3);
        assert_eq!(
            read(&out[..len]),
            [
                (512, vec![0x90, 60, 100]),
                (512, sysex.to_vec()),
                (1023, vec![0xF8]),
            ]
        );
        let (len, done, _) = pending.fill(&mut out, cycle, 1);
        assert_eq!((read(&out[..len]).len(), done), (0, 0), "nothing twice");
        let next = Cycle::of(&clock(nsec + 21_333_333));
        let (len, done, _) = pending.fill(&mut out, next, 1);
        assert_eq!((read(&out[..len]).len(), done), (1, 1));
    }

    #[test]
    fn what_an_earlier_listener_was_to_hear_is_dropped() {
        let mut pending = pending(&[(0, &[0x90, 60, 100], 1), (0, &[0x90, 62, 100], 2)]);
        let mut out = [0; 64];
        let (len, done, lost) = pending.fill(&mut out, None, 2);
        assert_eq!((done, lost), (2, 0));
        assert_eq!(read(&out[..len]), [(0, vec![0x90, 62, 100])]);
    }

    #[test]
    fn what_a_cycle_is_done_with_is_freed_elsewhere() {
        let sysex = [0xF0, 1, 2, 3, 0xF7];
        let mut pending = pending(&[(0, &sysex, 1), (0, &sysex, 2), (0, &sysex, 2)]);
        let (done, spent) = sync_channel(READY);
        pending.spent = done;
        // Room for one: one is dropped, one played, and one left.
        assert_eq!(pending.fill(&mut [0; 48], None, 2).1, 2);
        assert_eq!(spent.try_iter().count(), 2);
    }

    #[test]
    fn a_cycle_is_no_more_than_a_reader_holds() {
        let sysex = [&[0xF0][..], &[1; 4000], &[0xF7]].concat();
        let mut events: Vec<(i64, &[u8], u32)> = vec![(0, &[0xB0, 1, 5], 1); 200];
        events.extend([(0, &sysex[..], 1), (0, &[0x80, 60, 0], 1)]);
        let mut pending = pending(&events);
        let mut out = vec![0; BUFFER_SIZE];
        let mut played = Vec::new();
        while played.iter().sum::<usize>() < events.len() {
            let (len, done, lost) = pending.fill(&mut out, None, 1);
            assert_eq!((read(&out[..len]).len(), lost), (done, 0));
            played.push(done);
        }
        assert_eq!(played, [170, 30, 1, 1], "the SysEx in a cycle of its own");
    }

    #[test]
    fn a_full_buffer_leaves_the_rest_to_the_next_cycle() {
        let long = [&[0xF0][..], &[1; 40], &[0xF7]].concat();
        let mut pending = pending(&[
            (0, &long, 1),
            (0, &[0x90, 60, 100], 1),
            (0, &[0x90, 62, 100], 1),
            (0, &[0x90, 64, 100], 1),
        ]);
        // Room for the head and two short messages.
        let mut out = [0; 16 + 2 * 24];
        let (len, done, lost) = pending.fill(&mut out, None, 1);
        assert_eq!((done, lost), (3, 1), "a message no buffer could hold");
        assert_eq!(read(&out[..len]).len(), 2);
        let (len, done, lost) = pending.fill(&mut out, None, 1);
        assert_eq!((read(&out[..len]).len(), done, lost), (1, 1, 0));
        assert_eq!(pending.fill(&mut [0; 8], None, 1), (0, 0, 0), "no room");
    }
}
