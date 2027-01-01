/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! libei (EIS) input injection for the portal host-capture rung.
//!
//! GNOME and KDE hand a RemoteDesktop session an EIS socket through
//! `ConnectToEIS`; this drives keyboard, pointer, and touch over that socket
//! instead of the portal's `Notify*` D-Bus methods. It is the lower-latency
//! channel — one socket write per event, no bus round trip — and the one the
//! backends develop, so it is preferred wherever the portal offers it. The
//! frontend makes the choice permanent: once `ConnectToEIS` succeeds the
//! `Notify*` methods are refused for the life of the session, so the injector
//! is taken only after its handshake binds a usable device, and a portal that
//! never answers `ConnectToEIS` keeps the `Notify*` path (`portal.rs`).
//!
//! All socket I/O runs on one thread: it completes the handshake, binds the
//! seat's capabilities, tracks the devices the server creates, and emits queued
//! events, waking from a pipe the moment an event is queued so injection does
//! not wait on a poll tick. The compositor reads every key through its own keymap, which
//! arrives over EIS with each keyboard, so a key is placed in that keymap once, by the caller,
//! and sent here as it is: the worker publishes the keymap and the active layout
//! ([`EiInjector::keymap`], [`crate::wayland::keymap::host_keymap_generation`]) and adds no
//! modifier of its own. Placed a second time here, a key the caller had already put on its level
//! would be read at the level of the key it landed on.
//!
//! Text is typed as keys too. A character the active layout has goes on its own key; one no
//! layout has goes on a spare key bound to it in a copy of the compositor's keymap
//! ([`TextKeymap`]) handed to the compositor through a [`KeymapSetter`], Mutter's `SetKeymap`,
//! on a thread of its own so the socket keeps being read. Mutter answers every keymap change
//! by removing the keyboard and adding one with the new keymap; a key sent between the call
//! and the new keyboard's resume is lost or read against the old keymap (measured on 50.1:
//! 4 to 12 of 20 bound keys right behind their bind arrived). So from the call until the
//! replacement keyboard is resumed every command, the user's keys and the pointer's included,
//! waits in order, at most [`KEYMAP_CYCLE_LIMIT`]. A spare key whose bind is taken for a new
//! character waits [`SPARE_QUARANTINE`] after its last press, since a keymap change reaches
//! clients ahead of the keys sent before it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use reis::handshake::{EiHandshaker, HandshakeResp};
use smithay::input::keyboard::xkb;

use crate::wayland::eikeymap::TextKeymap;
use crate::wayland::keymap::{compile_keymap, host_keymap_changed, keysym_for_char};
use crate::wayland::wlclient::wake_pipe;

/// evdev keycodes carry an 8-count offset from xkb keycodes.
const EVDEV_OFFSET: u32 = 8;

/// How long a silent or stalled EIS peer has to finish its handshake. The injector is asked for
/// once a session, so a desktop that answers late under load has to fit in it too.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long input is held for a keymap change before the change counts as failed. Mutter
/// 50.1 resumed the replacement keyboard 12 ms after the call at the median and 25 ms at most
/// (n=131).
const KEYMAP_CYCLE_LIMIT: Duration = Duration::from_millis(500);

/// How long after its last press a spare key is kept from a new bind: a keymap change reaches
/// clients at once, while the key ahead of it may still wait for the compositor's next frame.
const SPARE_QUARANTINE: Duration = Duration::from_millis(50);

/// How long the keymap with binds stays after the last key before the user's own is given
/// back, so a keymap the user reads in a settings panel or an application is theirs.
const IDLE_RESET: Duration = Duration::from_secs(60);

/// How long after a keymap change failed none is asked for, the characters it would bind not
/// typed meanwhile, so a compositor that refuses does not hold every text for its timeout.
const KEYMAP_RETRY: Duration = Duration::from_secs(30);

/// The pause before a dead key, after it, and after the key it composes with: some clients put
/// a dead key and letter sent back to back before the key typed ahead of them. The keys behind
/// wait it out; the worker and the pointer do not.
const DEAD_KEY_GAP: Duration = Duration::from_millis(10);

/// The worker's one-shot readiness report to `spawn`: ready once a device bound, else the reason
/// the session yielded no injector.
type Ready = Arc<(Mutex<Option<Result<(), String>>>, std::sync::Condvar)>;

/// One injection request, produced on selkies' input threads and drained on the EIS thread.
enum Cmd {
    /// A point in the compositor's logical space, and where the host knows it, the point as a
    /// fraction of the one output under it (`HostSession::pointer_motion_abs`).
    MotionAbsolute {
        x: f32,
        y: f32,
        output_fraction: Option<(f64, f64)>,
    },
    MotionRelative {
        dx: f32,
        dy: f32,
    },
    Button {
        button: u32,
        pressed: bool,
    },
    Scroll {
        dx: f32,
        dy: f32,
        finish: bool,
    },
    ScrollDiscrete {
        x: i32,
        y: i32,
    },
    /// A key by xkb keycode, already placed in the compositor's own keymap by the caller.
    Key {
        xkb_keycode: u32,
        pressed: bool,
    },
    /// Text typed as keys, binding what the layout lacks.
    Text(String),
}

/// Sets the keymap of the compositor behind the EIS socket: Mutter's `SetKeymap`.
pub(crate) trait KeymapSetter: Send + 'static {
    /// Set `keymap` (XKB text) to start on layout `layout`, or give the compositor its own
    /// keymap back with `None`.
    fn set(&self, keymap: Option<&str>, layout: u32) -> Result<(), String>;
}

/// A handle to a live EIS session: input methods push commands and wake the worker.
pub(crate) struct EiInjector {
    queue: Arc<Mutex<Vec<Cmd>>>,
    /// The worker's wake pipe; dropped first when the injector goes, which ends the worker.
    wake: Option<OwnedFd>,
    alive: Arc<AtomicBool>,
    /// Whether the compositor's keymap can be set, so text any layout lacks can be typed.
    texts: bool,
    /// Whether a text with characters not typed has been warned of; later ones go to debug.
    warned: Arc<AtomicBool>,
    /// Set by the worker once it has ended, its keymap given back.
    finished: Arc<(Mutex<bool>, Condvar)>,
    /// The compositor's keymap and active layout, as the worker last saw them.
    keymap: HostKeymap,
}

/// The keymap of the keyboard that takes the keys and its active layout, which the worker
/// publishes for whoever places keys before they reach it: the compositor's own, never one
/// carrying binds of ours where the own one is known.
type HostKeymap = Arc<Mutex<Option<(String, u32)>>>;

impl EiInjector {
    /// Bring up an injector over an EIS socket (from the portal's `ConnectToEIS`), returning it
    /// only once the handshake has bound a keyboard or a pointer. The worker thread owns the
    /// socket for the session's life. A silent peer is bounded by the handshake deadline.
    pub(crate) fn spawn(
        fd: OwnedFd,
        setter: Option<Box<dyn KeymapSetter>>,
    ) -> Result<Self, String> {
        Self::spawn_tuned(fd, setter, IDLE_RESET, KEYMAP_CYCLE_LIMIT, KEYMAP_RETRY)
    }

    /// [`EiInjector::spawn`], giving the user's keymap back after `idle` with no key, holding
    /// input for a keymap change at most `cycle_limit`, and asking for none for `retry` after
    /// one failed.
    fn spawn_tuned(
        fd: OwnedFd,
        setter: Option<Box<dyn KeymapSetter>>,
        idle: Duration,
        cycle_limit: Duration,
        retry: Duration,
    ) -> Result<Self, String> {
        let texts = setter.is_some();
        let warned = Arc::new(AtomicBool::new(false));
        let link = setter.map(KeymapLink::spawn).transpose()?;
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let keymap = HostKeymap::default();
        let stream = std::os::unix::net::UnixStream::from(fd);
        let context = ei::Context::new(stream).map_err(|e| format!("EIS context: {e}"))?;
        let (wake_rd, wake_wr) = wake_pipe()?;
        let queue = Arc::new(Mutex::new(Vec::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let ready = Arc::new((
            Mutex::new(None::<Result<(), String>>),
            std::sync::Condvar::new(),
        ));

        let (q, a, r) = (queue.clone(), alive.clone(), ready.clone());
        let ends = Ends {
            link,
            idle,
            cycle_limit,
            retry,
            warned: warned.clone(),
            finished: finished.clone(),
            keymap: keymap.clone(),
        };
        std::thread::Builder::new()
            .name("pf-host-eis".into())
            .spawn(move || Worker::run(context, wake_rd, q, a, r, ends))
            .map_err(|e| format!("spawn EIS thread: {e}"))?;

        let (lock, cvar) = &*ready;
        let mut slot = lock.lock().unwrap();
        while slot.is_none() {
            slot = cvar.wait(slot).unwrap();
        }
        slot.take().unwrap()?;
        Ok(Self {
            queue,
            wake: Some(wake_wr),
            alive,
            texts,
            warned,
            finished,
            keymap,
        })
    }

    /// The compositor's own keymap and active layout, once a keyboard has brought it: what a key
    /// is placed in before [`Self::key`] sends it, since the compositor reads every keycode
    /// through it.
    pub(crate) fn keymap(&self) -> Option<(String, u32)> {
        self.keymap.lock().unwrap().clone()
    }

    pub(crate) fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Queue `cmd` for the worker; whether it was queued, the worker still running.
    fn push(&self, cmd: Cmd) -> bool {
        if !self.alive() {
            return false;
        }
        self.queue.lock().unwrap().push(cmd);
        if let Some(wake) = &self.wake {
            let _ = nix_write(wake.as_raw_fd());
        }
        true
    }

    /// Queue absolute motion to the logical point (`x`, `y`). `output_fraction`, the point as a
    /// fraction of the output under it, is placed in the region of the device the point goes to
    /// where that device has exactly one: the device's region follows the output's mode, where
    /// the logical point is built from the stream geometry the portal announced at Start.
    pub(crate) fn pointer_motion_abs(&self, x: f64, y: f64, output_fraction: Option<(f64, f64)>) {
        self.push(Cmd::MotionAbsolute {
            x: x as f32,
            y: y as f32,
            output_fraction,
        });
    }

    pub(crate) fn pointer_motion(&self, dx: f64, dy: f64) {
        self.push(Cmd::MotionRelative {
            dx: dx as f32,
            dy: dy as f32,
        });
    }

    pub(crate) fn pointer_button(&self, button: i32, pressed: bool) {
        self.push(Cmd::Button {
            button: button as u32,
            pressed,
        });
    }

    pub(crate) fn pointer_axis(&self, dx: f64, dy: f64, finish: bool) {
        self.push(Cmd::Scroll {
            dx: dx as f32,
            dy: dy as f32,
            finish,
        });
    }

    pub(crate) fn pointer_axis_discrete(&self, axis: u32, steps: i32) {
        // EIS scroll_discrete counts in 120ths of a wheel notch on each axis, like wl_pointer.
        let v = steps * 120;
        let (x, y) = if axis == 0 { (0, v) } else { (v, 0) };
        self.push(Cmd::ScrollDiscrete { x, y });
    }

    /// Whether text any layout lacks can be typed here: the compositor's keymap can be set.
    pub(crate) fn types_text(&self) -> bool {
        self.texts
    }

    /// Type `text` as keys after the keys queued before it, binding the characters the active
    /// layout lacks to spare keys; whether the worker took it, false once the session ended.
    pub(crate) fn type_text(&self, text: &str) -> bool {
        self.push(Cmd::Text(text.to_string()))
    }

    /// Say that `count` characters go to another way of typing text, this Mutter session having
    /// no `SetKeymap` (Mutter 46 to 49, or one reached through the portal): a warning the first
    /// time in the session, debug lines after.
    pub(crate) fn note_unbindable(&self, count: usize) {
        warn_once(
            &self.warned,
            &format!(
                "{count} characters of text go around the EIS keyboard: this Mutter session cannot set the desktop's keymap"
            ),
        );
    }

    /// Press or release a key (xkb keycode) as it is: the caller placed it in the compositor's
    /// keymap ([`Self::keymap`]), so nothing here places it again.
    pub(crate) fn key(&self, xkb_keycode: u32, pressed: bool) {
        self.push(Cmd::Key {
            xkb_keycode,
            pressed,
        });
    }
}

impl Drop for EiInjector {
    /// End the worker and wait, a second at most, for it to give the compositor its keymap
    /// back while the session that set it still stands.
    fn drop(&mut self) {
        drop(self.wake.take());
        let (lock, cvar) = &*self.finished;
        let done = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(done, Duration::from_secs(1), |done| !*done);
    }
}

/// Withdraw the compositor's keymap once no keyboard of the session takes keys, so that keys
/// are placed in the seat's keymap again, as the route they take then reads them.
fn withdraw_keymap(keymap: &HostKeymap) {
    if keymap.lock().unwrap().take().is_some() {
        host_keymap_changed();
    }
}

/// Say that `count` characters of a text were not typed and why: a warning the first time
/// `warned` is clear, debug lines after.
fn note_untyped(warned: &AtomicBool, count: usize, why: &str) {
    if count > 0 {
        warn_once(warned, &format!("{count} characters not typed: {why}"));
    }
}

/// Log `what` as a warning the first time `warned` is clear, at debug level after.
fn warn_once(warned: &AtomicBool, what: &str) {
    if warned.swap(true, Ordering::Relaxed) {
        crate::log::debug!("[HostCapture] {what}.");
    } else {
        eprintln!("[HostCapture] {what}. Later ones are logged at debug level.");
    }
}

/// A keymap to set, `None` for the user's own, on a layout, the call's number, and where to
/// answer it instead of the replies.
type KeymapCall = (Option<String>, u32, u64, Option<mpsc::Sender<()>>);

/// The setter's answer to a call, with the call's number.
type KeymapAnswer = (u64, Result<(), String>);

/// The thread that makes the [`KeymapSetter`]'s calls, each answered into `replies` with the
/// call's number and signaled on a pipe the worker polls, so the worker keeps reading the socket
/// meanwhile.
struct KeymapLink {
    tx: mpsc::Sender<KeymapCall>,
    replies: Arc<Mutex<VecDeque<KeymapAnswer>>>,
    wake: OwnedFd,
    /// The number of the last call asked for.
    asked: u64,
}

impl KeymapLink {
    fn spawn(setter: Box<dyn KeymapSetter>) -> Result<Self, String> {
        let (wake, signal) = wake_pipe()?;
        let (tx, rx) = mpsc::channel::<KeymapCall>();
        let replies = Arc::new(Mutex::new(VecDeque::new()));
        let answered = replies.clone();
        std::thread::Builder::new()
            .name("pf-host-keymap".into())
            .spawn(move || {
                for (keymap, layout, call, done) in rx {
                    let result = setter.set(keymap.as_deref(), layout);
                    match done {
                        Some(done) => drop(done.send(())),
                        None => {
                            answered.lock().unwrap().push_back((call, result));
                            let _ = nix_write(signal.as_raw_fd());
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn keymap thread: {e}"))?;
        Ok(Self {
            tx,
            replies,
            wake,
            asked: 0,
        })
    }

    /// Ask for `keymap` on `layout`, the user's own for `None`; the call's number, where the
    /// thread took it.
    fn ask(&mut self, keymap: Option<String>, layout: u32) -> Option<u64> {
        self.asked += 1;
        self.tx
            .send((keymap, layout, self.asked, None))
            .is_ok()
            .then_some(self.asked)
    }

    /// Give the user's keymap back on `layout` and wait, `limit` at most, for the answer.
    fn give_back(&self, layout: u32, limit: Duration) {
        let (done, answered) = mpsc::channel();
        if self.tx.send((None, layout, 0, Some(done))).is_ok() {
            let _ = answered.recv_timeout(limit);
        }
    }

    /// The oldest answer not taken yet, with its call's number.
    fn answer(&self) -> Option<KeymapAnswer> {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(self.wake.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {
        }
        self.replies.lock().unwrap().pop_front()
    }
}

/// What the worker shares with the injector and owns beyond the socket.
struct Ends {
    link: Option<KeymapLink>,
    idle: Duration,
    cycle_limit: Duration,
    retry: Duration,
    warned: Arc<AtomicBool>,
    finished: Arc<(Mutex<bool>, Condvar)>,
    keymap: HostKeymap,
}

/// A keymap change of ours, from the moment it is due until the replacement keyboard is
/// resumed; every command waits behind it.
struct Cycle {
    /// The keysyms the replacement keyboard is to carry; none for the user's own keymap.
    want: Vec<u32>,
    /// The keymap to ask for, `None` for the user's own, and from when, until asked.
    ask: Option<(Option<String>, Instant)>,
    /// Whether the user switched layouts after it was asked for, so the keymap it brings is
    /// built on a layout no longer theirs.
    stale: bool,
    /// When the change counts as failed, once asked.
    deadline: Option<Instant>,
    /// Set once the server has taken everything sent before the change ([`Worker::round_trip`]);
    /// the keymap is asked for only then.
    taken: Option<Rc<Cell<bool>>>,
    /// The number of the call that asked for it ([`KeymapLink::ask`]): an answer to an earlier
    /// one, given up on, is not its answer.
    call: Option<u64>,
}

/// A wake byte on the pipe; a full pipe already carries the pending signal.
fn nix_write(fd: i32) -> std::io::Result<()> {
    let one = [1u8];
    let n = unsafe { libc::write(fd, one.as_ptr() as *const libc::c_void, 1) };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != ErrorKind::WouldBlock {
            return Err(e);
        }
    }
    Ok(())
}

/// One device the server created: its proto object and the emulation state we keep for it.
struct Device {
    device: ei::Device,
    resumed: bool,
    emulating: bool,
    sequence: u32,
    pointer: Option<ei::Pointer>,
    pointer_abs: Option<ei::PointerAbsolute>,
    button: Option<ei::Button>,
    scroll: Option<ei::Scroll>,
    keyboard: Option<ei::Keyboard>,
    /// The keymap a keyboard reads its keys through.
    keymap: Option<String>,
    /// Whether it is the keyboard the keymap change waited for asked for.
    ours: bool,
    /// Whether it has been resumed before: the keys the user holds are pressed on a keyboard
    /// once, as it is first resumed.
    taken_held: bool,
    /// The logical rectangles this device's absolute motion may land in; none means anywhere.
    regions: Vec<Rect>,
}

/// A logical rectangle (x, y, width, height) of the compositor's space, where EIS regions lie.
type Rect = (u32, u32, u32, u32);

/// Whether `r` holds the logical point (`x`, `y`), its far edges excluded. The edges are summed
/// in `f64`, which holds any `u32` sum exactly.
fn holds(r: &Rect, x: f32, y: f32) -> bool {
    let (x, y) = (f64::from(x), f64::from(y));
    let (left, top) = (f64::from(r.0), f64::from(r.1));
    x >= left && y >= top && x < left + f64::from(r.2) && y < top + f64::from(r.3)
}

/// The point at fraction (`fx`, `fy`) of region `r`, clamped inside it, or `None` for an empty
/// region.
fn place_in_region(r: &Rect, (fx, fy): (f64, f64)) -> Option<(f32, f32)> {
    let axis = |fraction: f64, offset: u32, length: u32| {
        let size = f64::from(length);
        (f64::from(offset) + (fraction * size).clamp(0.0, size - 1.0)) as f32
    };
    (r.2 > 0 && r.3 > 0).then(|| (axis(fx, r.0, r.2), axis(fy, r.1, r.3)))
}

/// The absolute device for a point, as an index into `devices` (whether each can take motion
/// now, and its regions): the first ready one whose region holds the point, else the first
/// ready one without regions, which takes a point anywhere, else the first ready one. Mutter
/// gives each screencast stream its own absolute device and drops motion outside a device's
/// regions, so a second monitor needs its own device picked.
fn abs_target<'a>(
    devices: impl IntoIterator<Item = (bool, &'a [Rect])>,
    x: f32,
    y: f32,
) -> Option<usize> {
    devices
        .into_iter()
        .enumerate()
        .filter(|(_, (ready, _))| *ready)
        .min_by_key(|(_, (_, regions))| {
            if regions.iter().any(|r| holds(r, x, y)) {
                0
            } else if regions.is_empty() {
                1
            } else {
                2
            }
        })
        .map(|(i, _)| i)
}

struct Worker {
    context: ei::Context,
    converter: EiEventConverter,
    devices: Vec<Device>,
    last_serial: u32,
    /// The evdev keys pressed through here and not yet released.
    pressed: HashSet<u32>,
    /// Those released while no keyboard took keys, which the next one releases: Mutter goes on
    /// counting the keys of a keyboard it removed as down.
    owed: HashSet<u32>,
    /// Commands taken from the queue, waiting behind a keymap change.
    pending: VecDeque<Cmd>,
    /// The keymap setter's thread, where the compositor's keymap can be set.
    link: Option<KeymapLink>,
    /// The compositor's own keymap, and the binds of ours over it.
    text: Option<TextKeymap>,
    /// The active layout, as the keyboard's modifiers last reported it.
    layout: u32,
    /// The keymap change waited for.
    cycle: Option<Cycle>,
    /// The modifiers the host's keyboard holds, as it last reported them and as the keys sent
    /// since then move them, over the keymap of the keyboard last added.
    mirror: Option<xkb::State>,
    /// The depressed, latched, and locked modifiers and the layout the keyboard last reported.
    reported: (u32, u32, u32, u32),
    /// When each spare key was last pressed.
    sent: HashMap<u32, Instant>,
    warned: Arc<AtomicBool>,
    /// When the last key that is no modifier went down or up, and how many of the next ones a
    /// dead key has wait for it.
    last_tap: Option<Instant>,
    composing: u8,
    /// Until when the key at the head of `pending` waits, a [`DEAD_KEY_GAP`].
    gap_until: Option<Instant>,
    /// Whether the compositor holds a keymap with binds of ours.
    standing: bool,
    /// When the last key or text was taken.
    last_key: Instant,
    /// How long a keymap with binds stays after the last key.
    idle: Duration,
    /// How long input is held for a keymap change: [`KEYMAP_CYCLE_LIMIT`].
    cycle_limit: Duration,
    /// Until when no keymap change is asked for, after one failed.
    retry_at: Option<Instant>,
    /// How long no keymap change is asked for after one failed: [`KEYMAP_RETRY`].
    retry: Duration,
    /// The keyboard [`Worker::lift_held`] released the held keys on, until they are pressed
    /// again.
    lifted: Option<ei::Device>,
    /// The text keymap the desktop holds, binds and all, as of the last keyboard taken: what
    /// [`Worker::text`] goes back to when a change is refused.
    applied: Option<TextKeymap>,
    /// Where the compositor's own keymap and active layout are published
    /// ([`EiInjector::keymap`]).
    keymap: HostKeymap,
}

/// Bound the wait for a silent or stalled EIS handshake, including one begun but not finished.
/// The blocking reis helper has no deadline and can hold session setup forever.
fn handshake(context: &ei::Context) -> Result<HandshakeResp, String> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut handshaker = EiHandshaker::new("pixelflux", ei::handshake::ContextType::Sender);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out".into());
        }
        let timeout = i32::try_from(remaining.as_millis())
            .unwrap_or(i32::MAX)
            .max(1);
        let mut fd = libc::pollfd {
            fd: context.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` points to one initialized pollfd for the duration of the call.
        let n = unsafe { libc::poll(&mut fd, 1, timeout) };
        if n < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {error}"));
        }
        if n == 0 {
            continue;
        }
        context.read().map_err(|e| e.to_string())?;
        while let Some(event) = context.pending_event() {
            let event = match event {
                reis::PendingRequestResult::Request(event) => event,
                other => return Err(format!("event: {other:?}")),
            };
            if let Some(response) = handshaker.handle_event(event).map_err(|e| e.to_string())? {
                return Ok(response);
            }
        }
    }
}

impl Worker {
    fn run(
        context: ei::Context,
        wake_rd: OwnedFd,
        queue: Arc<Mutex<Vec<Cmd>>>,
        alive: Arc<AtomicBool>,
        ready: Ready,
        ends: Ends,
    ) {
        let Ends {
            link,
            idle,
            cycle_limit,
            retry,
            warned,
            finished,
            keymap,
        } = ends;
        let resp = match handshake(&context) {
            Ok(resp) => resp,
            Err(e) => {
                Self::signal(&ready, Err(format!("EIS handshake: {e}")));
                alive.store(false, Ordering::Relaxed);
                return;
            }
        };
        let mut worker = Worker {
            last_serial: resp.serial,
            converter: EiEventConverter::new(&context, resp),
            context,
            devices: Vec::new(),
            pressed: HashSet::new(),
            owed: HashSet::new(),
            pending: VecDeque::new(),
            link,
            text: None,
            layout: 0,
            cycle: None,
            mirror: None,
            reported: (0, 0, 0, 0),
            sent: HashMap::new(),
            warned,
            last_tap: None,
            composing: 0,
            gap_until: None,
            standing: false,
            last_key: Instant::now(),
            idle,
            cycle_limit,
            retry_at: None,
            retry,
            lifted: None,
            applied: None,
            keymap,
        };
        let _ = worker.context.flush();

        // Give the server its round to advertise the seat and create devices before reporting
        // what bound, so the caller's rung decision sees the real capability set.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let mut reported = false;
        loop {
            if !reported && (worker.has(|d| d.resumed) || std::time::Instant::now() >= deadline) {
                let bound = worker.devices.iter().any(|d| {
                    d.keyboard.is_some() || d.pointer.is_some() || d.pointer_abs.is_some()
                });
                if !bound {
                    Self::signal(
                        &ready,
                        Err("EIS session bound no keyboard or pointer".into()),
                    );
                    alive.store(false, Ordering::Relaxed);
                    return;
                }
                Self::signal(&ready, Ok(()));
                reported = true;
            }
            let timeout = if reported { worker.timeout() } else { 100 };
            if !worker.poll(wake_rd.as_raw_fd(), timeout) {
                break;
            }
            if worker.pump_socket().is_err() {
                break;
            }
            if reported {
                worker.answers();
                worker.tick();
                worker.drain(&queue);
            }
        }
        alive.store(false, Ordering::Relaxed);
        withdraw_keymap(&worker.keymap);
        if !reported {
            Self::signal(&ready, Err("EIS session closed before it was ready".into()));
        }
        worker.give_back();
        let (lock, cvar) = &*finished;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    /// How long the poll may sleep: until the next keymap change is due or counts as failed,
    /// else for good (`-1`).
    fn timeout(&self) -> i32 {
        let next = match &self.cycle {
            Some(c) => c
                .ask
                .as_ref()
                .filter(|_| c.taken.is_none())
                .map(|(_, at)| *at)
                .or(c.deadline),
            None => self.standing.then_some(self.last_key + self.idle),
        };
        let next = match (next, self.gap_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        next.map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            i32::try_from(left.as_millis())
                .unwrap_or(i32::MAX)
                .saturating_add(1)
        })
    }

    fn signal(ready: &Ready, result: Result<(), String>) {
        let (lock, cvar) = &**ready;
        *lock.lock().unwrap() = Some(result);
        cvar.notify_all();
    }

    fn has(&self, f: impl Fn(&Device) -> bool) -> bool {
        self.devices.iter().any(f)
    }

    /// Block until the socket or the wake pipe is readable (or `timeout` ms elapses, `-1` for no
    /// limit); `false` on a poll error that should end the session. A keymap thread that ended
    /// takes its link with it: its pipe would read as hung up on every poll after.
    fn poll(&mut self, wake_fd: i32, timeout: i32) -> bool {
        let answers = self.link.as_ref().map_or(-1, |l| l.wake.as_raw_fd());
        let mut fds = [
            libc::pollfd {
                fd: self.context.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: answers,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) };
        if n < 0 {
            return std::io::Error::last_os_error().kind() == ErrorKind::Interrupted;
        }
        let broken = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        // The wake pipe's write end lives in the injector handle: its hang-up is the session
        // being torn down, and a broken socket ends the session too.
        if (fds[0].revents | fds[1].revents) & broken != 0 {
            return false;
        }
        if fds[2].revents & broken != 0 {
            self.link = None;
            self.give_up("the keymap thread has ended", false);
            // Nobody is left to give the user's keymap back, and a change never asked for would
            // hold all input behind it.
            self.standing = false;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 64];
            while unsafe { libc::read(wake_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) }
                == buf.len() as isize
            {}
        }
        true
    }

    /// Read and dispatch whatever the server sent; `Err` on a closed or broken socket.
    fn pump_socket(&mut self) -> Result<(), ()> {
        match self.context.read() {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(_) => return Err(()),
        }
        while let Some(result) = self.context.pending_event() {
            match result {
                PendingRequestResult::Request(event) => {
                    if self.converter.handle_event(event).is_err() {
                        return Err(());
                    }
                }
                PendingRequestResult::ParseError(_) => return Err(()),
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        while let Some(event) = self.converter.next_event() {
            self.handle(event);
        }
        Ok(())
    }

    fn handle(&mut self, event: EiEvent) {
        match event {
            EiEvent::SeatAdded(evt) => {
                evt.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Touch,
                );
                let _ = self.context.flush();
            }
            EiEvent::DeviceAdded(evt) => {
                let device = evt.device;
                let keyboard = device.interface::<ei::Keyboard>().is_some();
                let text = device.keymap().and_then(keymap_text).filter(|_| keyboard);
                let ours = text.clone().is_some_and(|text| self.keyboard_added(text));
                self.devices.push(Device {
                    pointer: device.interface(),
                    pointer_abs: device.interface(),
                    button: device.interface(),
                    scroll: device.interface(),
                    keyboard: device.interface(),
                    keymap: text,
                    regions: device
                        .regions()
                        .iter()
                        .map(|r| (r.x, r.y, r.width, r.height))
                        .collect(),
                    device: device.device().clone(),
                    resumed: false,
                    emulating: false,
                    sequence: 0,
                    ours,
                    taken_held: false,
                });
            }
            EiEvent::DeviceRemoved(evt) => {
                self.devices.retain(|d| d.device != *evt.device.device());
                if !self.has(|d| d.keyboard.is_some()) && !self.changing_keymap() {
                    withdraw_keymap(&self.keymap);
                }
                self.publish_keymap();
            }
            EiEvent::DevicePaused(evt) => {
                if let Some(d) = self.find_mut(&evt.device) {
                    d.resumed = false;
                    d.emulating = false;
                }
                self.publish_keymap();
            }
            EiEvent::DeviceResumed(evt) => {
                self.last_serial = evt.serial;
                let Some(i) = self
                    .devices
                    .iter()
                    .position(|d| d.device == *evt.device.device())
                else {
                    return;
                };
                let d = &mut self.devices[i];
                d.resumed = true;
                d.emulating = false;
                let first = !std::mem::replace(&mut d.taken_held, true);
                let keyboard = d.keyboard.is_some();
                if d.ours {
                    d.ours = false;
                    self.keyboard_resumed();
                }
                self.publish_keymap();
                if keyboard {
                    self.release_owed(i);
                }
                if first && keyboard {
                    self.press_held(i);
                }
            }
            EiEvent::KeyboardModifiers(evt) => {
                self.last_serial = evt.serial;
                self.publish_layout(evt.group);
                self.layout = evt.group;
                self.reported = (evt.depressed, evt.latched, evt.locked, evt.group);
                if let Some(state) = self.mirror.as_mut() {
                    state.update_mask(evt.depressed, evt.latched, evt.locked, 0, 0, evt.group);
                }
            }
            EiEvent::Disconnected(_) => {
                self.devices.clear();
            }
            _ => {}
        }
    }

    fn find_mut(&mut self, device: &reis::event::Device) -> Option<&mut Device> {
        self.devices
            .iter_mut()
            .find(|d| d.device == *device.device())
    }

    fn drain(&mut self, queue: &Arc<Mutex<Vec<Cmd>>>) {
        let taken = std::mem::take(&mut *queue.lock().unwrap());
        if taken
            .iter()
            .any(|c| matches!(c, Cmd::Key { .. } | Cmd::Text(_)))
        {
            self.last_key = Instant::now();
        }
        self.pending.extend(taken);
        self.gap_until = None;
        while self.cycle.is_none()
            && let Some(cmd) = self.pending.front()
        {
            if let Some(at) = self.due(cmd).filter(|at| Instant::now() < *at) {
                self.gap_until = Some(at);
                self.move_past_keys();
                break;
            }
            let cmd = self.pending.pop_front().expect("the head just seen");
            self.emit(cmd);
        }
        let _ = self.context.flush();
    }

    /// When `cmd` may go: a dead key, the key it composes with, and the one after that each a
    /// [`DEAD_KEY_GAP`] after the key before, any other at once. A modifier around them neither
    /// waits nor counts.
    fn due(&self, cmd: &Cmd) -> Option<Instant> {
        let waits = match cmd {
            Cmd::Key {
                xkb_keycode,
                pressed: true,
            } => {
                let sym = self.keysym(*xkb_keycode);
                !is_modifier(sym) && (self.composing > 0 || is_dead(sym))
            }
            Cmd::Text(_) => self.composing > 0,
            _ => false,
        };
        self.last_tap.filter(|_| waits).map(|at| at + DEAD_KEY_GAP)
    }

    /// Move the pointer as asked behind keys that wait out a gap, up to the next button or
    /// scroll, which belong where the pointer is by then: typing never holds up a game's aim.
    fn move_past_keys(&mut self) {
        let mut at = 0;
        while let Some(cmd) = self.pending.get(at) {
            match cmd {
                Cmd::MotionAbsolute { .. } | Cmd::MotionRelative { .. } => {
                    let motion = self.pending.remove(at).expect("the command just seen");
                    self.emit(motion);
                }
                Cmd::Key { .. } | Cmd::Text(_) => at += 1,
                Cmd::Button { .. } | Cmd::Scroll { .. } | Cmd::ScrollDiscrete { .. } => break,
            }
        }
    }

    /// The keysym the host's keyboard gives xkb keycode `code` in its present state, 0 without
    /// a keymap.
    fn keysym(&self, code: u32) -> u32 {
        self.mirror.as_ref().map_or(0, |state| {
            state.key_get_one_sym(xkb::Keycode::new(code)).raw()
        })
    }

    /// Whether a keymap change of ours is asked for and not yet answered: the compositor
    /// removes the keyboard it replaces before it adds the new one, and the keymap it carries
    /// stays the user's, binds of ours only adding to it, so that gap withdraws nothing.
    fn changing_keymap(&self) -> bool {
        self.cycle.as_ref().is_some_and(|c| c.deadline.is_some())
    }

    /// Publish the keymap of the keyboard keys go to ([`EiInjector::keymap`]). One carrying binds
    /// of ours only adds to the user's own, so that stays where it is known; where a session that
    /// died left its binds and the user's own has yet to come, it is what the keys are read
    /// through all the same.
    fn publish_keymap(&self) {
        let Some(text) = self
            .ready_index(|d| d.keyboard.is_some())
            .and_then(|i| self.devices[i].keymap.as_deref())
        else {
            return;
        };
        let mut keymap = self.keymap.lock().unwrap();
        if keymap.is_some() && crate::wayland::eikeymap::marked(text) {
            return;
        }
        if keymap.as_ref().is_some_and(|(old, _)| old == text) {
            return;
        }
        *keymap = Some((text.to_string(), self.layout));
        drop(keymap);
        host_keymap_changed();
    }

    /// Publish `layout` as the compositor's active one, once it has a keymap.
    fn publish_layout(&self, layout: u32) {
        let mut keymap = self.keymap.lock().unwrap();
        match keymap.as_mut() {
            Some((_, active)) if *active != layout => *active = layout,
            _ => return,
        }
        drop(keymap);
        host_keymap_changed();
    }

    /// A keyboard with keymap `text` was added; whether it is the one the keymap change waited
    /// for asked for, told by what it carries rather than by when it came: the user's own
    /// keymap for a give-back, our marker and the characters bound for a bind, since a layout
    /// the user switched to may have those characters on keys of its own. Any other keymap carrying our marker,
    /// one a change given up on brought late, means binds of ours stand and are given back in
    /// time; at start, before the user's own keymap is known, it is given back at once. Any
    /// other is the user's own, a layout switch among them, and the binds are made again over
    /// it.
    fn keyboard_added(&mut self, text: String) -> bool {
        self.mirror = compile_keymap(&text).map(|keymap| {
            let mut state = xkb::State::new(&keymap);
            let (dep, lat, lock, group) = self.reported;
            state.update_mask(dep, lat, lock, 0, 0, group);
            state
        });
        if self.link.is_none() {
            return false;
        }
        let marked = crate::wayland::eikeymap::marked(&text);
        if let Some(cycle) = self.cycle.as_ref().filter(|c| c.deadline.is_some()) {
            if cycle.want.is_empty() && !marked {
                self.text = TextKeymap::new(text);
                self.applied = self.text.clone();
                return true;
            }
            if !cycle.want.is_empty()
                && marked
                && crate::wayland::eikeymap::carries(&text, &cycle.want)
            {
                return true;
            }
        }
        if marked {
            if self.text.is_none() {
                if self.cycle.is_none() {
                    self.give_back_later();
                }
            } else {
                self.standing = true;
            }
            return false;
        }
        self.text = TextKeymap::new(text);
        self.applied = self.text.clone();
        self.standing = false;
        match self.cycle.as_mut() {
            Some(cycle) if cycle.deadline.is_some() => cycle.stale = true,
            Some(_) => self.cycle = None,
            None => {}
        }
        false
    }

    /// The keyboard the keymap change waited for asked for was resumed: the change is done.
    /// One the user's layout switch overtook is followed by the user's own keymap, and the
    /// text waiting binds again over it.
    fn keyboard_resumed(&mut self) {
        let Some(cycle) = self.cycle.take_if(|c| c.deadline.is_some()) else {
            return;
        };
        self.standing = !cycle.want.is_empty();
        if self.standing {
            self.applied = self.text.clone();
        }
        if cycle.stale {
            self.give_back_later();
        }
    }

    /// Release on the keyboard every key the user holds, before a keymap change replaces it.
    /// Mutter starts the new keymap with no modifier in effect but goes on counting the old
    /// keyboard's keys as down on the seat, so the same key pressed or released on the new
    /// keyboard would be dropped as a repeat and stay dead for the rest of the session
    /// (measured on 50.1). The modifiers stay held in our books and are pressed again on the new
    /// keyboard ([`Worker::press_held`]); a held letter is let go, so its release sends nothing.
    fn lift_held(&mut self) {
        let Some(i) = self.ready_index(|d| d.keyboard.is_some()) else {
            return;
        };
        let mut keys: Vec<u32> = self.pressed.iter().copied().collect();
        keys.sort_unstable();
        if keys.is_empty() {
            return;
        }
        self.start(i);
        self.lifted = Some(self.devices[i].device.clone());
        let kbd = self.devices[i].keyboard.clone().unwrap();
        for &key in &keys {
            kbd.key(key, key_state(false));
        }
        self.frame(i);
        let _ = self.context.flush();
        let modifier = |evdev: u32| {
            self.mirror.as_ref().is_some_and(|state| {
                acts_while_held(
                    state
                        .key_get_one_sym(xkb::Keycode::new(evdev + EVDEV_OFFSET))
                        .raw(),
                )
            })
        };
        let dropped: Vec<u32> = keys.into_iter().filter(|&evdev| !modifier(evdev)).collect();
        for evdev in dropped {
            self.pressed.remove(&evdev);
        }
    }

    /// Ask the server for a sync round trip; the returned flag is set once it comes back.
    ///
    /// The keys go over the EIS socket and a keymap change over D-Bus, and Mutter's main loop may
    /// take the call ahead of keys already sent, which then reach a removed keyboard and are lost.
    /// The server answers a sync only after taking every request before it, so a change asked for
    /// once the flag is set comes after them.
    fn round_trip(&mut self) -> Rc<Cell<bool>> {
        let taken = Rc::new(Cell::new(false));
        let done = taken.clone();
        let callback = self.converter.connection().connection().sync(1);
        self.converter
            .add_callback_handler(callback, move |_| done.set(true));
        let _ = self.context.flush();
        taken
    }

    /// Press on keyboard `index`, just resumed, the modifiers the user holds: they were released
    /// on the keyboard it replaces ([`Worker::lift_held`]), or went with it on a switch of the
    /// user's, and their releases come later. Only keys that act while held (Shift, Control,
    /// Alt, Super, AltGr) are pressed again; a letter would be typed twice, and a lock key
    /// toggled.
    fn press_held(&mut self, index: usize) {
        self.lifted = None;
        let keys = self.held_modifiers();
        if keys.is_empty() {
            return;
        }
        self.start(index);
        let kbd = self.devices[index].keyboard.clone().unwrap();
        for key in keys {
            kbd.key(key, key_state(true));
            self.mirror_key(key, true);
        }
        self.frame(index);
    }

    /// Release on keyboard `index`, just resumed, the keys the user let go while none was there.
    fn release_owed(&mut self, index: usize) {
        if self.owed.is_empty() {
            return;
        }
        let keys = std::mem::take(&mut self.owed);
        self.start(index);
        let kbd = self.devices[index].keyboard.clone().unwrap();
        for key in keys {
            kbd.key(key, key_state(false));
            self.mirror_key(key, false);
        }
        self.frame(index);
    }

    /// The evdev keys the user holds that act while held, Shift, Control, Alt, Super, and
    /// AltGr, read through the mirror's keymap; none without one.
    fn held_modifiers(&self) -> Vec<u32> {
        let Some(state) = self.mirror.as_ref() else {
            return Vec::new();
        };
        let mut keys: Vec<u32> = self
            .pressed
            .iter()
            .copied()
            .filter(|&evdev| {
                acts_while_held(
                    state
                        .key_get_one_sym(xkb::Keycode::new(evdev + EVDEV_OFFSET))
                        .raw(),
                )
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Whether the host's keyboard has no modifier but Num Lock in effect, so a character
    /// typed on its layout's own key comes out as that key's level says. A modifier the user
    /// holds counts whatever the mirror says: a new keyboard's first report of its modifiers
    /// may come after [`Worker::press_held`] pressed it again, and say it is up.
    fn neutral(&self) -> bool {
        self.mirror.as_ref().is_none_or(|state| {
            let num = state.get_keymap().mod_get_index(xkb::MOD_NAME_NUM);
            let num = if num < 32 { 1u32 << num } else { 0 };
            state.serialize_mods(xkb::STATE_MODS_EFFECTIVE) & !num == 0
                && self.held_modifiers().is_empty()
        })
    }

    /// Move the mirror of the host's modifiers by an evdev key sent to it.
    fn mirror_key(&mut self, evdev: u32, pressed: bool) {
        if let Some(state) = self.mirror.as_mut() {
            let direction = if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            };
            state.update_key(xkb::Keycode::new(evdev + EVDEV_OFFSET), direction);
        }
    }

    /// Ask for the user's own keymap next, everything after it waiting for it.
    fn give_back_later(&mut self) {
        self.cycle = Some(Cycle {
            want: Vec::new(),
            ask: Some((None, Instant::now())),
            deadline: None,
            stale: false,
            taken: None,
            call: None,
        });
    }

    /// Give the user's keymap back as the worker ends, where one with binds stands or may.
    fn give_back(&self) {
        let asked = self
            .cycle
            .as_ref()
            .is_some_and(|c| c.deadline.is_some() && !c.want.is_empty());
        if let Some(link) = &self.link
            && (self.standing || asked)
        {
            link.give_back(self.layout, self.cycle_limit);
        }
    }

    /// Ask for the keymap change that is due, and give up on one Mutter has not carried out
    /// in time.
    fn tick(&mut self) {
        let now = Instant::now();
        if self.standing
            && self.cycle.is_none()
            && self.pending.is_empty()
            && now >= self.last_key + self.idle
        {
            self.give_back_later();
        }
        if self.link.is_some()
            && self.cycle.as_ref().is_some_and(|c| {
                c.taken.is_none() && c.ask.as_ref().is_some_and(|(_, at)| now >= *at)
            })
        {
            self.lift_held();
            let taken = self.round_trip();
            if let Some(cycle) = self.cycle.as_mut() {
                cycle.taken = Some(taken);
                cycle.deadline = Some(now + self.cycle_limit);
            }
        }
        let Some(cycle) = self.cycle.as_mut() else {
            return;
        };
        if cycle.taken.as_ref().is_some_and(|t| t.get())
            && let Some((keymap, _)) = cycle.ask.take()
        {
            cycle.deadline = Some(now + self.cycle_limit);
            cycle.call = self
                .link
                .as_mut()
                .and_then(|link| link.ask(keymap, self.layout));
            if cycle.call.is_none() {
                self.give_up("the keymap thread has ended", true);
            }
            return;
        }
        if cycle.deadline.is_some_and(|at| now >= at) {
            self.give_up(
                "the desktop's keyboard did not come back after a keymap change",
                false,
            );
        }
    }

    /// Take the setter's answers: a refused change is given up on, and the answer to a call
    /// given up on before is left alone.
    fn answers(&mut self) {
        while let Some((call, answer)) = self.link.as_ref().and_then(KeymapLink::answer) {
            if let Err(e) = answer
                && self.cycle.as_ref().is_some_and(|c| c.call == Some(call))
            {
                self.give_up(&e, true);
            }
        }
    }

    /// Stop waiting for the keymap change: the characters it was to bind are not typed. Where it
    /// is `settled` that the desktop keeps its keymap (the change was refused, or never asked
    /// for), the keys held are pressed again on the keyboard they were released on, and the binds
    /// it holds stay in use. Otherwise Mutter may still carry the change out: the held keys are
    /// pressed again on the keyboard it brings, pressed on both they would stay down on the seat,
    /// and which binds stand is learned from the keyboard that comes, so none counts until then.
    fn give_up(&mut self, why: &str, settled: bool) {
        let Some(cycle) = self.cycle.take() else {
            return;
        };
        crate::log::debug!("[HostCapture] keymap change given up: {why}");
        if !settled {
            self.lifted = None;
        }
        if let Some(lifted) = self.lifted.take()
            && let Some(i) = self
                .devices
                .iter()
                .position(|d| d.resumed && d.device == lifted)
        {
            self.press_held(i);
        }
        self.retry_at = Some(Instant::now() + self.retry);
        if cycle.want.is_empty() {
            self.last_key = Instant::now();
            return;
        }
        self.text = if settled {
            self.applied.clone()
        } else {
            let base = self.text.as_ref().map(TextKeymap::base).map(str::to_string);
            base.and_then(TextKeymap::new)
        };
        if let Some(Cmd::Text(text)) = self.pending.front_mut() {
            let left: String = text
                .chars()
                .filter(|&c| !cycle.want.contains(&keysym_for_char(c)))
                .collect();
            let lost = text.chars().count() - left.chars().count();
            *text = left;
            note_untyped(&self.warned, lost, why);
        }
    }

    /// Type `text` as keys from its start; where a character has no key, bind it and the ones
    /// after it that have none, as many as the spare keys hold, and return the text from it on
    /// to type once the keymap carrying them is in place. With no keymap thread left nothing is
    /// bound: a change nobody asks for would hold all input behind it.
    fn emit_text(&mut self, text: &str) -> Option<String> {
        let mut untyped = 0;
        for (at, ch) in text.char_indices() {
            let sym = keysym_for_char(ch);
            let neutral = self.neutral();
            let key = self
                .text
                .as_ref()
                .filter(|_| sym != 0)
                .and_then(|t| Self::key_for(t, sym, self.layout, neutral));
            if let Some((code, mods)) = key {
                self.tap(code, &mods);
                continue;
            }
            let layout = self.layout;
            let now = Instant::now();
            let Some(keymap) = self
                .text
                .as_mut()
                .filter(|t| sym != 0 && t.capacity() > 0)
                .filter(|_| self.link.is_some())
                .filter(|_| self.retry_at.is_none_or(|at| now >= at))
            else {
                untyped += 1;
                continue;
            };
            let mut want = Vec::new();
            for sym in text[at..].chars().map(keysym_for_char) {
                if sym != 0
                    && Self::key_for(keymap, sym, layout, neutral).is_none()
                    && !want.contains(&sym)
                {
                    want.push(sym);
                    if want.len() == keymap.capacity() {
                        break;
                    }
                }
            }
            let taken = keymap.bind(&want);
            let due = taken
                .iter()
                .filter_map(|code| self.sent.get(code))
                .map(|at| *at + SPARE_QUARANTINE)
                .fold(now, Instant::max);
            self.cycle = Some(Cycle {
                want,
                ask: Some((Some(keymap.text()), due)),
                deadline: None,
                stale: false,
                taken: None,
                call: None,
            });
            note_untyped(
                &self.warned,
                untyped,
                "no key of the desktop's keymap types them",
            );
            return Some(text[at..].to_string());
        }
        let why = if self.link.is_some() {
            "no key of the desktop's keymap types them"
        } else {
            "the desktop's keymap cannot be set"
        };
        note_untyped(&self.warned, untyped, why);
        None
    }

    /// The key that types `sym` on `layout`: its own key while the keyboard is `neutral`, else
    /// only a spare key bound to it, which no modifier changes.
    fn key_for(
        keymap: &TextKeymap,
        sym: u32,
        layout: u32,
        neutral: bool,
    ) -> Option<(u32, Vec<u32>)> {
        if neutral {
            keymap.key(sym, layout)
        } else {
            keymap.spare(sym).map(|code| (code, Vec::new()))
        }
    }

    /// Press and release xkb keycode `code` with the modifier keys `mods` held around it, each
    /// in a frame of its own, as a keyboard sends them.
    fn tap(&mut self, code: u32, mods: &[u32]) {
        let Some(i) = self.ready_index(|d| d.keyboard.is_some()) else {
            return;
        };
        self.start(i);
        let Some(kbd) = self.devices[i].keyboard.clone() else {
            return;
        };
        let added: Vec<u32> = mods
            .iter()
            .map(|m| m.saturating_sub(EVDEV_OFFSET))
            .collect();
        let evdev = code.saturating_sub(EVDEV_OFFSET);
        let steps = added
            .iter()
            .map(|&m| (m, true))
            .chain([(evdev, true), (evdev, false)])
            .chain(added.iter().rev().map(|&m| (m, false)));
        for (key, pressed) in steps {
            kbd.key(key, key_state(pressed));
            self.mirror_key(key, pressed);
            self.frame(i);
        }
        self.sent.insert(code, Instant::now());
    }

    fn emit(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Text(text) => {
                self.composing = 0;
                if let Some(rest) = self.emit_text(&text) {
                    self.pending.push_front(Cmd::Text(rest));
                }
            }
            Cmd::MotionAbsolute {
                x,
                y,
                output_fraction,
            } => {
                let devices = self
                    .devices
                    .iter()
                    .map(|d| (d.resumed && d.pointer_abs.is_some(), d.regions.as_slice()));
                if let Some(i) = abs_target(devices, x, y) {
                    let (x, y) = match (output_fraction, self.devices[i].regions.as_slice()) {
                        (Some(fraction), [region]) => {
                            place_in_region(region, fraction).unwrap_or((x, y))
                        }
                        _ => (x, y),
                    };
                    self.start(i);
                    self.devices[i]
                        .pointer_abs
                        .as_ref()
                        .unwrap()
                        .motion_absolute(x, y);
                    self.frame(i);
                }
            }
            Cmd::MotionRelative { dx, dy } => {
                if let Some(i) = self.ready_index(|d| d.pointer.is_some()) {
                    self.start(i);
                    self.devices[i]
                        .pointer
                        .as_ref()
                        .unwrap()
                        .motion_relative(dx, dy);
                    self.frame(i);
                }
            }
            Cmd::Button { button, pressed } => {
                if let Some(i) = self.ready_index(|d| d.button.is_some()) {
                    self.start(i);
                    self.devices[i]
                        .button
                        .as_ref()
                        .unwrap()
                        .button(button, button_state(pressed));
                    self.frame(i);
                }
            }
            Cmd::Scroll { dx, dy, finish } => {
                if let Some(i) = self.ready_index(|d| d.scroll.is_some()) {
                    self.start(i);
                    let scroll = self.devices[i].scroll.as_ref().unwrap();
                    if dx != 0.0 || dy != 0.0 {
                        scroll.scroll(dx, dy);
                    }
                    if finish {
                        scroll.scroll_stop(1, 1, 0);
                    }
                    self.frame(i);
                }
            }
            Cmd::ScrollDiscrete { x, y } => {
                if let Some(i) = self.ready_index(|d| d.scroll.is_some()) {
                    self.start(i);
                    self.devices[i]
                        .scroll
                        .as_ref()
                        .unwrap()
                        .scroll_discrete(x, y);
                    self.frame(i);
                }
            }
            Cmd::Key {
                xkb_keycode,
                pressed,
            } => self.emit_key(xkb_keycode, pressed),
        }
    }

    /// Send a key as it is, a release only for a key pressed through here: one
    /// [`Worker::lift_held`] released already stays released. With no keyboard to send it on a
    /// press is lost, and a release is owed to the next.
    fn emit_key(&mut self, xkb_keycode: u32, pressed: bool) {
        let evdev = xkb_keycode.saturating_sub(EVDEV_OFFSET);
        let Some(i) = self.ready_index(|d| d.keyboard.is_some()) else {
            if !pressed && self.pressed.remove(&evdev) {
                self.owed.insert(evdev);
            }
            return;
        };
        if pressed {
            self.pressed.insert(evdev);
        } else if !self.pressed.remove(&evdev) {
            return;
        }
        let sym = self.keysym(xkb_keycode);
        if !is_modifier(sym) {
            self.last_tap = Some(Instant::now());
            if pressed {
                self.composing = if is_dead(sym) {
                    2
                } else {
                    self.composing.saturating_sub(1)
                };
            }
        }
        self.start(i);
        let kbd = self.devices[i].keyboard.clone().unwrap();
        kbd.key(evdev, key_state(pressed));
        self.mirror_key(evdev, pressed);
        self.frame(i);
    }

    /// The lowest-indexed resumed device matching `want`.
    fn ready_index(&self, want: impl Fn(&Device) -> bool) -> Option<usize> {
        self.devices.iter().position(|d| d.resumed && want(d))
    }

    fn start(&mut self, index: usize) {
        let d = &mut self.devices[index];
        if !d.emulating {
            d.device.start_emulating(self.last_serial, d.sequence);
            d.sequence = d.sequence.wrapping_add(1);
            d.emulating = true;
        }
    }

    fn frame(&mut self, index: usize) {
        self.devices[index]
            .device
            .frame(self.last_serial, now_micros());
    }
}

/// The compositor's keymap as text. The mmap is read once, and the text ends at its first NUL
/// or at the size EIS gives, whichever comes first: a server may count a terminating NUL in that
/// size or send none, as Mutter does.
fn keymap_text(keymap: &reis::event::Keymap) -> Option<String> {
    let map = unsafe {
        memmap2::MmapOptions::new()
            .len(keymap.size as usize)
            .map(keymap.fd.as_raw_fd())
            .ok()?
    };
    let end = map.iter().position(|&b| b == 0).unwrap_or(map.len());
    std::str::from_utf8(&map[..end]).ok().map(str::to_string)
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn button_state(pressed: bool) -> ei::button::ButtonState {
    if pressed {
        ei::button::ButtonState::Press
    } else {
        ei::button::ButtonState::Released
    }
}

/// Whether keysym `sym` is a modifier that acts only while its key is down: Shift, Control,
/// Meta, Alt, Super, Hyper, AltGr (ISO Level 3 and 5 Shift), and Mode_switch; not the lock and
/// latch keys, which a second press would toggle.
fn acts_while_held(sym: u32) -> bool {
    matches!(sym, 0xffe1..=0xffe4 | 0xffe7..=0xffee | 0xfe03 | 0xfe11 | 0xff7e)
}

/// Whether keysym `sym` is a modifier key, a lock or latch one among them.
fn is_modifier(sym: u32) -> bool {
    acts_while_held(sym) || matches!(sym, 0xffe5 | 0xffe6 | 0xff7f | 0xfe01..=0xfe13)
}

/// Whether keysym `sym` is a dead key, which types with the key after it.
fn is_dead(sym: u32) -> bool {
    matches!(sym, 0xfe50..=0xfe93)
}

fn key_state(pressed: bool) -> ei::keyboard::KeyState {
    if pressed {
        ei::keyboard::KeyState::Press
    } else {
        ei::keyboard::KeyState::Released
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::keymap::{compile_keymap, compile_rmlvo};
    use reis::eis;
    use reis::handshake::EisHandshaker;
    use reis::request::{EisRequest, EisRequestConverter};
    use smithay::input::keyboard::xkb;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// Mutter gives each screencast stream its own absolute device, and drops motion
    /// outside a device's regions: a point goes to the device whose region holds it.
    #[test]
    fn absolute_motion_goes_to_the_device_whose_region_holds_it() {
        let top: &[Rect] = &[(0, 0, 2544, 1318)];
        let bottom: &[Rect] = &[(0, 1318, 2556, 1302)];
        let devices = [(true, top), (true, bottom), (false, bottom)];
        assert_eq!(abs_target(devices, 100.0, 1400.0), Some(1));
        assert_eq!(abs_target(devices, 100.0, 100.0), Some(0));
        assert_eq!(abs_target(devices, 9000.0, 9000.0), Some(0));
        assert_eq!(abs_target([(true, &[][..])], 5.0, 5.0), Some(0));
        assert_eq!(abs_target([(false, &[][..])], 5.0, 5.0), None);
    }

    /// A device without regions takes a point anywhere, so a point no region holds goes to it
    /// rather than to a device that would drop it; a device whose region holds the point still
    /// comes first.
    #[test]
    fn a_device_without_regions_takes_a_point_no_region_holds() {
        let left: &[Rect] = &[(0, 0, 100, 100)];
        let anywhere: &[Rect] = &[];
        assert_eq!(
            abs_target([(true, left), (true, anywhere)], 500.0, 500.0),
            Some(1)
        );
        assert_eq!(
            abs_target([(true, anywhere), (true, left)], 50.0, 50.0),
            Some(1)
        );
    }

    /// A region reaching past `u32::MAX` holds its points instead of overflowing its edge.
    #[test]
    fn a_region_at_the_end_of_the_space_holds_its_points() {
        let far = (u32::MAX - 10, u32::MAX - 10, 100, 100);
        assert!(holds(&far, u32::MAX as f32, u32::MAX as f32));
        assert!(!holds(&far, 0.0, 0.0));
    }

    /// The keymap as EIS hands it over: a fd and a size. Mutter 50.1 sends exactly the keymap
    /// text, with no terminating NUL in `size` bytes, and a server may also count one in. Both
    /// must give the keymap.
    #[test]
    fn the_eis_keymap_is_read_with_or_without_a_nul() {
        let text = compile_rmlvo("", "", "us", "", "").expect("us keymap");
        let mut terminated = text.clone().into_bytes();
        terminated.push(0);
        for bytes in [text.as_bytes(), &terminated[..]] {
            let keymap = reis::event::Keymap {
                fd: crate::wayland::wlclient::memfd_with(bytes).expect("memfd"),
                size: bytes.len() as u32,
                type_: ei::keyboard::KeymapType::Xkb,
            };
            let nul = bytes.last() == Some(&0);
            assert_eq!(
                keymap_text(&keymap).as_deref(),
                Some(text.as_str()),
                "NUL = {nul}"
            );
        }
    }

    /// A minimal in-process EIS server on `sock`: it completes the handshake, offers one seat,
    /// and on the client's bind adds one resumed device per entry of `regions`, with those
    /// regions, in one flush. Every request it then receives is recorded in `seen`, motion
    /// naming the device (by its entry) it arrived on.
    fn eis_server(
        sock: UnixStream,
        regions: Vec<Vec<Rect>>,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> JoinHandle<()> {
        std::thread::spawn(move || {
            let ctx = eis::Context::new(sock).unwrap();
            let mut handshaker = EisHandshaker::new(&ctx, 1);
            let resp = 'hs: loop {
                if ctx.read().is_err() {
                    return;
                }
                while let Some(pr) = ctx.pending_request() {
                    if let PendingRequestResult::Request(req) = pr
                        && let Ok(Some(resp)) = handshaker.handle_request(req)
                    {
                        break 'hs resp;
                    }
                }
            };
            let mut converter = EisRequestConverter::new(&ctx, resp, 1);
            let handle = converter.handle().clone();
            let seat = handle.add_seat(
                Some("test"),
                DeviceCapability::Pointer
                    | DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll
                    | DeviceCapability::Keyboard,
            );
            let _ = handle.flush();
            let mut devices = Vec::new();
            loop {
                if ctx.read().is_err() {
                    return;
                }
                while let Some(pr) = ctx.pending_request() {
                    if let PendingRequestResult::Request(req) = pr {
                        let _ = converter.handle_request(req);
                    }
                }
                while let Some(req) = converter.next_request() {
                    let mut log = seen.lock().unwrap();
                    match req {
                        EisRequest::Bind(b) if devices.is_empty() => {
                            for rects in &regions {
                                let dev = seat.add_device(
                                    Some("virt"),
                                    eis::device::DeviceType::Virtual,
                                    b.capabilities,
                                    |device| {
                                        for r in rects {
                                            device.device().region(r.0, r.1, r.2, r.3, 1.0);
                                        }
                                    },
                                );
                                dev.resumed();
                                devices.push(dev);
                            }
                            let _ = handle.flush();
                        }
                        EisRequest::DeviceStartEmulating(_) => log.push("start".into()),
                        EisRequest::PointerMotionAbsolute(m) => {
                            let on = devices.iter().position(|d| *d == m.device);
                            log.push(format!(
                                "abs {} {} {}",
                                on.map_or(-1, |i| i as i32),
                                m.dx_absolute as i32,
                                m.dy_absolute as i32
                            ));
                        }
                        EisRequest::Button(b) => log.push(format!(
                            "button {} {}",
                            b.button,
                            matches!(b.state, eis::button::ButtonState::Press)
                        )),
                        EisRequest::KeyboardKey(k) => log.push(format!(
                            "key {} {}",
                            k.key,
                            matches!(k.state, eis::keyboard::KeyState::Press)
                        )),
                        EisRequest::ScrollDiscrete(s) => {
                            log.push(format!("scroll {} {}", s.discrete_dx, s.discrete_dy));
                        }
                        _ => {}
                    }
                }
            }
        })
    }

    /// How long a test waits for what it expects, and how long its injector holds input for a
    /// keymap change unless the test is about giving up on one: a loaded machine can starve the
    /// fake's thread past [`KEYMAP_CYCLE_LIMIT`] (seen at a load of 350), and a wait ends as
    /// soon as what it waits for comes.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// How long the late refusal test holds input for each keymap change: past what a loaded
    /// machine starves the fake's thread for, and well inside [`PATIENCE`].
    const LATE_REFUSAL_LIMIT: Duration = Duration::from_secs(2);

    /// What a fake Mutter was asked: each `SetKeymap`, its keymap (none for a reset) and
    /// layout index, and what its keyboards typed, read as a client reads keys: through the
    /// keymap of the keyboard each key arrived on, at its layout.
    #[derive(Default)]
    struct Mutter {
        typed: String,
        /// The keysym of each key pressed, as the keyboard's keymap reads it at its layout: a
        /// dead key types no text, so only this shows it.
        syms: Vec<u32>,
        /// When each of those was sent, by the frame it was in, in microseconds.
        at: Vec<u64>,
        /// Each pointer event, how far right it moved or 0 for a button, and how many keys had
        /// been pressed by then.
        pointer: Vec<(f32, usize)>,
        sets: Vec<(Option<String>, u32)>,
        /// How many keymap changes have been carried out, the keyboard asked for added.
        carried: usize,
        lost: usize,
        refused: usize,
        /// How long the next keymap change waits before it is carried out.
        delay_ms: u64,
        /// A layout switch of the user's that lands just ahead of the next keymap change.
        switch_on_set: Option<String>,
    }

    /// A request to the fake Mutter's thread: a `SetKeymap` and where to answer it, or the
    /// user switching to another keymap and layout.
    enum Ctl {
        Set(Option<String>, u32, mpsc::Sender<Result<(), String>>),
        Switch(String, u32, mpsc::Sender<()>),
        /// The keyboard removed, and none in its place until a switch.
        Unplug(mpsc::Sender<()>),
        /// Another keyboard beside the one there is.
        Beside(String, mpsc::Sender<()>),
        /// The EIS connection closed, as when the session ends.
        Close,
    }

    /// The fake Mutter's `SetKeymap`, as an injector calls it.
    struct FakeSetter {
        ctl: mpsc::Sender<Ctl>,
        refuse: Arc<AtomicBool>,
        hold: Arc<AtomicBool>,
        let_go: Arc<AtomicBool>,
        die: Arc<AtomicBool>,
        seen: Arc<Mutex<Mutter>>,
    }

    impl KeymapSetter for FakeSetter {
        /// The call: refused at once while `refuse` is set; the next one after `hold` is set
        /// refused once `let_go` is set, Mutter never asked; the next one after `die` is set
        /// ends the thread making it.
        fn set(&self, keymap: Option<&str>, layout: u32) -> Result<(), String> {
            assert!(
                !self.die.swap(false, Ordering::Relaxed),
                "the keymap thread ends"
            );
            if self.hold.swap(false, Ordering::Relaxed) {
                let deadline = std::time::Instant::now() + PATIENCE;
                while !self.let_go.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err("timed out".into());
            }
            if self.refuse.load(Ordering::Relaxed) {
                self.seen.lock().unwrap().refused += 1;
                return Err("refused".into());
            }
            let (tx, rx) = mpsc::channel();
            self.ctl
                .send(Ctl::Set(keymap.map(str::to_string), layout, tx))
                .map_err(|e| e.to_string())?;
            rx.recv_timeout(PATIENCE).map_err(|e| e.to_string())?
        }
    }

    /// Mutter's EIS side as 50.1 behaves (measured): one keyboard carrying its keymap as
    /// `strlen` bytes with no NUL, and on every keymap change that keyboard removed and a new
    /// one added with the keymap compiled and written back, started on the layout asked for,
    /// resumed some milliseconds later, the call answered after. A key sent to the keyboard
    /// in between reaches nothing. The new keymap starts with no modifier in effect, while the
    /// seat goes on counting the keys each keyboard holds down, a removed one's included: a
    /// press of a key the seat already counts is dropped, and so is a release that leaves it
    /// counted. A keymap change is taken before whatever the socket holds, as the real one's main
    /// loop may take its D-Bus call ahead of keys sent before it on the EIS connection.
    struct FakeMutter {
        seen: Arc<Mutex<Mutter>>,
        ctl: mpsc::Sender<Ctl>,
        refuse: Arc<AtomicBool>,
        hold: Arc<AtomicBool>,
        let_go: Arc<AtomicBool>,
        die: Arc<AtomicBool>,
        client: Option<OwnedFd>,
    }

    impl FakeMutter {
        fn start(keymap: &str, layout: u32) -> Self {
            Self::started(keymap, layout, true)
        }

        /// Mutter 46 to 49 as 46.2 behaves (measured): no `SetKeymap`, and no modifiers or
        /// layout reported to an EIS client.
        fn start_46(keymap: &str) -> Self {
            Self::started(keymap, 0, false)
        }

        fn started(keymap: &str, layout: u32, reports: bool) -> Self {
            let (server, client) = UnixStream::pair().unwrap();
            let seen = Arc::new(Mutex::new(Mutter::default()));
            let (ctl, rx) = mpsc::channel();
            let (base, out) = (keymap.to_string(), seen.clone());
            std::thread::spawn(move || fake_mutter(server, base, layout, reports, out, rx));
            Self {
                seen,
                ctl,
                refuse: Arc::new(AtomicBool::new(false)),
                hold: Arc::new(AtomicBool::new(false)),
                let_go: Arc::new(AtomicBool::new(false)),
                die: Arc::new(AtomicBool::new(false)),
                client: Some(OwnedFd::from(client)),
            }
        }

        fn injector(&mut self) -> EiInjector {
            self.injector_idle(IDLE_RESET)
        }

        /// An injector that gives the keymap back after `idle` with no key.
        fn injector_idle(&mut self, idle: Duration) -> EiInjector {
            self.injector_tuned(idle, PATIENCE, KEYMAP_RETRY)
        }

        /// An injector that gives the keymap back after `idle` with no key, gives up on a
        /// keymap change after `cycle_limit`, and asks for none for `retry` after that.
        fn injector_tuned(
            &mut self,
            idle: Duration,
            cycle_limit: Duration,
            retry: Duration,
        ) -> EiInjector {
            let setter = FakeSetter {
                ctl: self.ctl.clone(),
                refuse: self.refuse.clone(),
                hold: self.hold.clone(),
                let_go: self.let_go.clone(),
                die: self.die.clone(),
                seen: self.seen.clone(),
            };
            let (fd, setter) = (self.client.take().unwrap(), Some(Box::new(setter) as _));
            EiInjector::spawn_tuned(fd, setter, idle, cycle_limit, retry)
                .expect("injector binds the keyboard")
        }

        /// An injector with no `SetKeymap` to call, as on Mutter 46 to 49.
        fn injector_without_setter(&mut self) -> EiInjector {
            let fd = self.client.take().unwrap();
            EiInjector::spawn_tuned(fd, None, IDLE_RESET, PATIENCE, KEYMAP_RETRY)
                .expect("injector binds the keyboard")
        }

        /// Switch the keyboard to `keymap` on `layout`, as a user switching layouts does, and
        /// return once the new keyboard is on the socket: the worker reads it before whatever
        /// it is sent next.
        fn switch(&self, keymap: &str, layout: u32) {
            let (done, added) = mpsc::channel();
            self.ctl
                .send(Ctl::Switch(keymap.to_string(), layout, done))
                .unwrap();
            added
                .recv_timeout(PATIENCE)
                .expect("the fake adds the keyboard");
        }

        /// Wait for the last keymap change to be a reset.
        fn wait_reset(&self) -> Vec<(Option<String>, u32)> {
            let deadline = std::time::Instant::now() + PATIENCE;
            while self.sets().last().is_none_or(|s| s.0.is_some())
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.sets()
        }

        fn typed(&self) -> String {
            self.seen.lock().unwrap().typed.clone()
        }

        /// Wait for the keyboards to have pressed `want`, keysym by keysym; what they pressed.
        fn wait_syms(&self, want: &[u32]) -> Vec<u32> {
            let deadline = std::time::Instant::now() + PATIENCE;
            let syms = || self.seen.lock().unwrap().syms.clone();
            while syms() != want && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            syms()
        }

        fn sets(&self) -> Vec<(Option<String>, u32)> {
            self.seen.lock().unwrap().sets.clone()
        }

        /// Wait for the keyboards to have typed `want`; what they typed.
        fn wait_typed(&self, want: &str) -> String {
            let deadline = std::time::Instant::now() + PATIENCE;
            while self.typed() != want && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.typed()
        }
    }

    /// The thread of [`FakeMutter`].
    fn fake_mutter(
        sock: UnixStream,
        mut base: String,
        mut layout: u32,
        reports: bool,
        seen: Arc<Mutex<Mutter>>,
        ctl: mpsc::Receiver<Ctl>,
    ) {
        let ctx = eis::Context::new(sock).unwrap();
        let mut handshaker = EisHandshaker::new(&ctx, 1);
        let resp = 'hs: loop {
            if ctx.read().is_err() {
                return;
            }
            while let Some(pr) = ctx.pending_request() {
                if let PendingRequestResult::Request(req) = pr
                    && let Ok(Some(resp)) = handshaker.handle_request(req)
                {
                    break 'hs resp;
                }
            }
        };
        let mut converter = EisRequestConverter::new(&ctx, resp, 1);
        let handle = converter.handle().clone();
        let seat = handle.add_seat(
            Some("test"),
            DeviceCapability::Keyboard | DeviceCapability::Pointer | DeviceCapability::Button,
        );
        let _ = handle.flush();
        let add = |text: &str, layout: u32| {
            let written = compile_keymap(text)
                .expect("a keymap Mutter takes compiles")
                .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
            let fd = crate::wayland::wlclient::memfd_with(written.as_bytes()).unwrap();
            let device = seat.add_device(
                Some("virtual keyboard"),
                eis::device::DeviceType::Virtual,
                DeviceCapability::Keyboard.into(),
                |device| {
                    if let Some(kbd) = device.interface::<eis::Keyboard>() {
                        kbd.keymap(
                            eis::keyboard::KeymapType::Xkb,
                            written.len() as u32,
                            fd.as_fd(),
                        );
                    }
                },
            );
            device.resumed();
            if let Some(kbd) = device.interface::<eis::Keyboard>().filter(|_| reports) {
                handle.with_next_serial(|serial| kbd.modifiers(serial, 0, 0, 0, layout));
            }
            let _ = handle.flush();
            let mut state = xkb::State::new(&compile_keymap(&written).unwrap());
            state.update_mask(0, 0, 0, 0, 0, layout);
            (device, state)
        };
        let mut keyboard: Option<(reis::request::Device, xkb::State)> = None;
        let mut beside = Vec::new();
        let mut mice = Vec::new();
        let mut seat_down: HashMap<u32, u32> = HashMap::new();
        loop {
            match ctl.recv_timeout(Duration::from_millis(5)) {
                Ok(Ctl::Set(text, index, reply)) => {
                    let (delay, switch) = {
                        let mut out = seen.lock().unwrap();
                        out.sets.push((text.clone(), index));
                        (out.delay_ms, out.switch_on_set.take())
                    };
                    if let Some(switched) = switch {
                        if let Some((device, _)) = keyboard.take() {
                            device.remove();
                        }
                        base = switched;
                        layout = 0;
                        keyboard = Some(add(&base, layout));
                        std::thread::sleep(Duration::from_millis(3));
                    }
                    std::thread::sleep(Duration::from_millis(delay));
                    if let Some((device, _)) = keyboard.take() {
                        device.remove();
                        let _ = handle.flush();
                    }
                    std::thread::sleep(Duration::from_millis(12));
                    if text.is_some() {
                        layout = index;
                    }
                    keyboard = Some(add(text.as_deref().unwrap_or(&base), layout));
                    seen.lock().unwrap().carried += 1;
                    let _ = reply.send(Ok(()));
                }
                Ok(Ctl::Switch(text, index, done)) => {
                    if let Some((device, _)) = keyboard.take() {
                        device.remove();
                        let _ = handle.flush();
                    }
                    layout = index;
                    keyboard = Some(add(&text, layout));
                    base = text;
                    let _ = done.send(());
                }
                Ok(Ctl::Unplug(done)) => {
                    if let Some((device, _)) = keyboard.take() {
                        device.remove();
                        let _ = handle.flush();
                    }
                    let _ = done.send(());
                }
                Ok(Ctl::Beside(text, done)) => {
                    beside.push(add(&text, 0));
                    let _ = done.send(());
                }
                Ok(Ctl::Close) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            let mut fds = [libc::pollfd {
                fd: ctx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            if unsafe { libc::poll(fds.as_mut_ptr(), 1, 0) } > 0 {
                if ctx.read().is_err() {
                    return;
                }
                while let Some(pr) = ctx.pending_request() {
                    if let PendingRequestResult::Request(req) = pr {
                        let _ = converter.handle_request(req);
                    }
                }
                let _ = handle.flush();
            }
            while let Some(req) = converter.next_request() {
                match req {
                    EisRequest::Bind(_) if keyboard.is_none() => {
                        let mouse = seat.add_device(
                            Some("virtual pointer"),
                            eis::device::DeviceType::Virtual,
                            DeviceCapability::Pointer | DeviceCapability::Button,
                            |_| {},
                        );
                        mouse.resumed();
                        mice.push(mouse);
                        keyboard = Some(add(&base, layout));
                    }
                    EisRequest::PointerMotion(m) => {
                        let mut out = seen.lock().unwrap();
                        let keys = out.syms.len();
                        out.pointer.push((m.dx, keys));
                    }
                    EisRequest::Button(_) => {
                        let mut out = seen.lock().unwrap();
                        let keys = out.syms.len();
                        out.pointer.push((0.0, keys));
                    }
                    EisRequest::KeyboardKey(k) => {
                        let mut out = seen.lock().unwrap();
                        let Some((device, state)) =
                            keyboard.as_mut().filter(|(d, _)| *d == k.device)
                        else {
                            out.lost += 1;
                            continue;
                        };
                        let code = xkb::Keycode::new(k.key + EVDEV_OFFSET);
                        let press = matches!(k.state, eis::keyboard::KeyState::Press);
                        let down = seat_down.entry(k.key).or_insert(0);
                        let counted = *down;
                        *down = if press {
                            counted + 1
                        } else {
                            counted.saturating_sub(1)
                        };
                        if (press && counted > 0) || (!press && counted != 1) {
                            continue;
                        }
                        let changed = if press {
                            out.syms.push(state.key_get_one_sym(code).raw());
                            out.at.push(k.time);
                            let text = state.key_get_utf8(code);
                            if !text.chars().any(char::is_control) {
                                out.typed.push_str(&text);
                            }
                            state.update_key(code, xkb::KeyDirection::Down)
                        } else {
                            state.update_key(code, xkb::KeyDirection::Up)
                        };
                        if changed != 0
                            && reports
                            && let Some(kbd) = device.interface::<eis::Keyboard>()
                        {
                            let mods = |c| state.serialize_mods(c);
                            let (dep, lat, lock) = (
                                mods(xkb::STATE_MODS_DEPRESSED),
                                mods(xkb::STATE_MODS_LATCHED),
                                mods(xkb::STATE_MODS_LOCKED),
                            );
                            let group = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
                            handle.with_next_serial(|serial| {
                                kbd.modifiers(serial, dep, lat, lock, group)
                            });
                            let _ = handle.flush();
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn rmlvo(layouts: &str) -> String {
        compile_rmlvo("", "pc105", layouts, "", "").expect("the xkb data files are in the sandbox")
    }

    /// Text the layout lacks is typed on spare keys the injector binds through `SetKeymap`,
    /// with the keys around it in their order: none goes to the keyboard Mutter is about to
    /// replace, nor is lost while it has no keyboard, and a joined emoji arrives whole, one
    /// code point a key.
    #[test]
    fn text_the_layout_lacks_is_typed_on_spare_keys_mutter_was_given() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        assert!(injector.types_text());
        injector.key(53, true);
        injector.key(53, false);
        injector.type_text("aé🤷\u{200d}♂\u{fe0f}b");
        injector.key(29, true);
        injector.key(29, false);
        assert_eq!(
            mutter.wait_typed("xaé🤷\u{200d}♂\u{fe0f}by"),
            "xaé🤷\u{200d}♂\u{fe0f}by"
        );
        let sets = mutter.sets();
        assert_eq!(sets.len(), 1, "one keymap change for the text");
        assert_eq!(sets[0].1, 0);
        assert_eq!(mutter.seen.lock().unwrap().lost, 0);
    }

    /// A text with more new characters than there are spare keys is typed whole, in order,
    /// over several keymap changes that each take the keys of the oldest binds.
    #[test]
    fn a_long_text_is_typed_over_several_keymap_changes() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        let text: String = (0..40u32)
            .filter_map(|i| char::from_u32(0x4e00 + i))
            .collect();
        injector.type_text(&text);
        assert_eq!(mutter.wait_typed(&text), text);
        assert!(
            mutter.sets().len() >= 3,
            "{} keymap changes",
            mutter.sets().len()
        );
    }

    /// On the second of two layouts, text is typed with the keys of that layout, and the
    /// keymap with binds starts on it: without the index Mutter starts it on the first and
    /// switches the user back.
    #[test]
    fn text_is_typed_on_the_layout_the_user_is_on() {
        let mut mutter = FakeMutter::start(&rmlvo("de,us"), 1);
        let injector = mutter.injector();
        injector.type_text("zé");
        assert_eq!(mutter.wait_typed("zé"), "zé");
        assert_eq!(mutter.sets().first().map(|s| s.1), Some(1));
    }

    /// A layout switch of the user's replaces the keymap with binds: a character bound
    /// before is bound again in the new layout's keymap rather than sent to a spare key the
    /// new one leaves empty, and the layout's own characters go on its keys.
    #[test]
    fn after_the_user_switches_layout_text_is_bound_again_on_the_new_one() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("é"), "é");
        mutter.switch(&rmlvo("de"), 0);
        injector.type_text("éz");
        assert_eq!(mutter.wait_typed("ééz"), "ééz");
        let sets = mutter.sets();
        assert_eq!(sets.len(), 2, "bound again once");
        assert!(sets[1].0.as_deref().is_some_and(|k| k.contains("de")));
    }

    /// Once no key has been sent for the idle time, the user's own keymap is given back, and
    /// the keys typed after it are read against it.
    #[test]
    fn the_users_keymap_is_given_back_after_a_quiet_spell() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector_idle(Duration::from_millis(150));
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("é"), "é");
        let sets = mutter.wait_reset();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[1], (None, 0));
        injector.key(53, true);
        injector.key(53, false);
        assert_eq!(mutter.wait_typed("éx"), "éx");
    }

    /// An injector that ends gives the user's keymap back while the session still stands.
    #[test]
    fn the_users_keymap_is_given_back_when_the_injector_ends() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("é"), "é");
        drop(injector);
        assert_eq!(mutter.wait_reset().last(), Some(&(None, 0)));
    }

    /// A keymap with binds left behind by an injector that never ended, its process killed,
    /// is given back as the next one starts.
    #[test]
    fn a_keymap_with_binds_left_behind_is_given_back_at_start() {
        let mut leftover = TextKeymap::new(rmlvo("us")).unwrap();
        leftover.bind(&[0xe9]);
        let mut mutter = FakeMutter::start(&leftover.text(), 0);
        let _injector = mutter.injector();
        assert_eq!(mutter.wait_reset(), vec![(None, 0)]);
    }

    /// A refused keymap change leaves the characters it was to bind untyped and the rest of
    /// the text typed in order, and no change is asked for again for a while.
    #[test]
    fn a_refused_keymap_change_types_the_rest_and_is_not_asked_again_soon() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.refuse.store(true, Ordering::Relaxed);
        let injector = mutter.injector();
        injector.type_text("aéb");
        injector.key(53, true);
        injector.key(53, false);
        assert_eq!(mutter.wait_typed("abx"), "abx");
        injector.type_text("éc");
        assert_eq!(mutter.wait_typed("abxc"), "abxc");
        assert_eq!(mutter.seen.lock().unwrap().refused, 1);
    }

    /// A keymap change Mutter carries out after the injector gave up on it still leaves a
    /// keymap with binds on the desktop, and it is given back like any other.
    #[test]
    fn a_keymap_change_carried_out_late_is_still_given_back() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.seen.lock().unwrap().delay_ms = 700;
        let injector = mutter.injector_tuned(IDLE_RESET, KEYMAP_CYCLE_LIMIT, KEYMAP_RETRY);
        injector.type_text("é");
        let deadline = std::time::Instant::now() + PATIENCE;
        while mutter.seen.lock().unwrap().carried == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        mutter.seen.lock().unwrap().delay_ms = 0;
        // The worker reads the socket before it sends a key: once the key is typed, it has
        // seen the keyboard the late change added.
        injector.key(53, true);
        injector.key(53, false);
        assert!(mutter.wait_typed("x").ends_with('x'));
        drop(injector);
        assert_eq!(mutter.wait_reset().last(), Some(&(None, 0)));
    }

    /// A layout switch of the user's that lands between the call and the keyboard it asked for
    /// does not end the hold: the text goes out once a keymap over the new layout stands, the
    /// layout's own characters on its own keys.
    #[test]
    fn a_layout_switch_racing_a_bind_types_on_the_new_layout() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.seen.lock().unwrap().switch_on_set = Some(rmlvo("de"));
        let injector = mutter.injector();
        injector.type_text("éz");
        assert_eq!(mutter.wait_typed("éz"), "éz");
        assert_eq!(mutter.seen.lock().unwrap().lost, 0);
    }

    /// On a layout that defines no space, Return or Tab of its own, those keys are the first
    /// layout's, as xkb wraps them, and are typed as they are rather than bound.
    #[test]
    fn on_a_second_layout_space_is_typed_on_its_own_key() {
        let mut mutter = FakeMutter::start(&rmlvo("de,us"), 1);
        mutter.refuse.store(true, Ordering::Relaxed);
        let injector = mutter.injector();
        injector.type_text("a b");
        assert_eq!(mutter.wait_typed("a b"), "a b");
    }

    /// The keycodes that spell é on a German keyboard, its acute and its e, tapped `times`
    /// times.
    fn german_e_acute(injector: &EiInjector, times: usize) {
        for _ in 0..times {
            for code in [21, 26] {
                injector.key(code, true);
                injector.key(code, false);
            }
        }
    }

    /// A dead key, the letter it composes with, and the key after them go out each a gap after
    /// the key before, whoever placed them, and with no modifier reported by the desktop: some
    /// clients put a pair sent back to back before the key typed ahead of it. Other keys go at
    /// once.
    #[test]
    fn a_dead_key_and_its_letter_keep_a_gap_and_other_keys_do_not() {
        let mut mutter = FakeMutter::start_46(&rmlvo("de"));
        let injector = mutter.injector_without_setter();
        let tap = |code| {
            injector.key(code, true);
            injector.key(code, false);
        };
        tap(33);
        german_e_acute(&injector, 1);
        injector.key(50, true);
        tap(33);
        injector.key(50, false);
        const PLAIN: u32 = 40;
        for _ in 0..PLAIN {
            tap(33);
        }
        let mut want = vec![0x70, 0xfe51, 0x65, 0xffe1, 0x50];
        want.extend([0x70; PLAIN as usize]);
        assert_eq!(mutter.wait_syms(&want), want);
        let at = mutter.seen.lock().unwrap().at.clone();
        let gap = |a: usize, b: usize| Duration::from_micros(at[b] - at[a]);
        for (a, b) in [(0, 1), (1, 2), (2, 4)] {
            assert!(
                gap(a, b) >= DEAD_KEY_GAP - Duration::from_millis(1),
                "{a} to {b}: {:?}",
                gap(a, b)
            );
        }
        let plain = gap(4, want.len() - 1);
        assert!(plain < DEAD_KEY_GAP * PLAIN, "{plain:?}");
    }

    /// The gaps of a long run of accented letters hold the keys behind, not the pointer: motion
    /// sent after it arrives while it is still being typed, and the click after the run comes
    /// after its last key.
    #[test]
    fn typing_dead_keys_does_not_hold_up_the_pointer() {
        let mut mutter = FakeMutter::start_46(&rmlvo("de"));
        let injector = mutter.injector_without_setter();
        german_e_acute(&injector, 30);
        injector.pointer_motion(3.0, 0.0);
        injector.pointer_button(0x110, true);
        injector.pointer_motion(4.0, 0.0);
        let seen = || mutter.seen.lock().unwrap().pointer.clone();
        until(|| seen().len() == 3);
        let seen = seen();
        let [(moved, by_then), (clicked, keys), (after, _)] = seen.as_slice() else {
            panic!("{seen:?}");
        };
        assert_eq!((*moved, *clicked, *after), (3.0, 0.0, 4.0));
        assert!(*by_then < 10, "moved after {by_then} of the keys");
        assert_eq!(*keys, 60, "the click after the keys before it");
    }

    /// The gaps hold the keys, not the worker: a session that ends in the middle of a long run
    /// of dead pairs has its worker finished by the time the injector is dropped, well inside
    /// the second the drop waits for it.
    #[test]
    fn a_session_ends_in_the_middle_of_dead_pairs() {
        let mut mutter = FakeMutter::start_46(&rmlvo("de"));
        let injector = mutter.injector_without_setter();
        german_e_acute(&injector, 60);
        until(|| mutter.seen.lock().unwrap().syms.len() >= 2);
        assert_eq!(mutter.seen.lock().unwrap().syms[..2], [0xfe51, 0x65]);
        let finished = injector.finished.clone();
        drop(injector);
        assert!(
            *finished.0.lock().unwrap(),
            "the worker was still typing when the session ended"
        );
    }

    /// Text comes out as sent whatever the user has locked or holds: Caps Lock does not raise
    /// it, and a held Shift does not either.
    #[test]
    fn locked_and_held_modifiers_leave_text_as_sent() {
        let mut mutter = FakeMutter::start(&rmlvo("de"), 0);
        let injector = mutter.injector();
        injector.key(66, true);
        injector.key(66, false);
        injector.type_text("äÖ");
        injector.key(66, true);
        injector.key(66, false);
        injector.key(50, true);
        injector.type_text("äÖ");
        injector.key(50, false);
        assert_eq!(mutter.wait_typed("äÖäÖ"), "äÖäÖ");
    }

    /// A key goes to the compositor as it is sent, read through the compositor's own keymap with
    /// no modifier added: AE09 is ç on a French keyboard, and with AltGr held ^.
    #[test]
    fn a_key_reaches_the_compositor_on_its_own_keycode_with_nothing_added() {
        let mut mutter = FakeMutter::start(&rmlvo("fr"), 0);
        let injector = mutter.injector();
        injector.key(18, true);
        injector.key(18, false);
        injector.key(108, true);
        injector.key(18, true);
        injector.key(18, false);
        injector.key(108, false);
        assert_eq!(mutter.wait_typed("ç^"), "ç^");
    }

    /// Wait, five seconds at most, for `done` to hold.
    fn until(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The compositor's keymap and layout are published for whoever places keys, and each
    /// change of either moves the generation: a keymap carrying binds of ours is not the
    /// user's and is never published.
    #[test]
    fn the_users_keymap_and_layout_are_published_and_binds_of_ours_are_not() {
        let mut mutter = FakeMutter::start(&rmlvo("fr"), 0);
        let injector = mutter.injector();
        let (text, layout) = injector.keymap().expect("the keymap of the first keyboard");
        assert_eq!(layout, 0);
        assert!(!crate::wayland::eikeymap::marked(&text));
        let before = crate::wayland::keymap::host_keymap_generation();
        injector.type_text("€日");
        assert_eq!(mutter.wait_typed("€日"), "€日");
        assert_eq!(injector.keymap().map(|(t, _)| t), Some(text.clone()));
        mutter.switch(&rmlvo("us,fr"), 1);
        until(|| injector.keymap().is_some_and(|(t, l)| t != text && l == 1));
        let (switched, layout) = injector.keymap().expect("the switched keymap");
        assert_eq!(layout, 1);
        assert_ne!(switched, text);
        assert!(crate::wayland::keymap::host_keymap_generation() > before);
    }

    /// The keymap published is the one of the keyboard the keys go to, whichever others come.
    #[test]
    fn a_second_keyboard_does_not_change_where_keys_are_placed() {
        let mut mutter = FakeMutter::start(&rmlvo("fr"), 0);
        let injector = mutter.injector();
        let first = injector.keymap().expect("the keymap of the first keyboard");
        let (done, added) = mpsc::channel();
        mutter.ctl.send(Ctl::Beside(rmlvo("us"), done)).unwrap();
        added.recv_timeout(PATIENCE).unwrap();
        injector.key(18, true);
        injector.key(18, false);
        assert_eq!(mutter.wait_typed("ç"), "ç");
        assert_eq!(injector.keymap(), Some(first));
    }

    /// A session that starts on the binds of one that died places its first keys through them,
    /// and in the user's own keymap once that is back.
    #[test]
    fn binds_left_by_a_session_that_died_are_what_keys_are_read_through_until_they_go() {
        let mut left = TextKeymap::new(rmlvo("fr")).unwrap();
        left.bind(&[0x0100_65e5]);
        let mut mutter = FakeMutter::start(&left.text(), 0);
        let injector = mutter.injector();
        assert!(injector.keymap().is_some());
        mutter.switch(&rmlvo("fr"), 0);
        let own = || {
            injector
                .keymap()
                .is_some_and(|(text, _)| !crate::wayland::eikeymap::marked(&text))
        };
        until(own);
        assert!(own());
    }

    /// A key let go while the desktop has no keyboard of ours is let go on the next one, where
    /// Mutter still counts it as down, and is not pressed there again.
    #[test]
    fn a_shift_let_go_while_no_keyboard_is_there_does_not_stay_down() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        let tap = |code| {
            injector.key(code, true);
            injector.key(code, false);
        };
        injector.key(50, true);
        tap(53);
        assert_eq!(mutter.wait_typed("X"), "X");
        let (done, gone) = mpsc::channel();
        mutter.ctl.send(Ctl::Unplug(done)).unwrap();
        gone.recv_timeout(PATIENCE).unwrap();
        until(|| injector.keymap().is_none());
        injector.key(50, false);
        std::thread::sleep(Duration::from_millis(50));
        mutter.switch(&rmlvo("us"), 0);
        until(|| injector.keymap().is_some());
        tap(53);
        injector.key(50, true);
        tap(29);
        injector.key(50, false);
        assert_eq!(mutter.wait_typed("XxY"), "XxY");
    }

    /// Once the session that took keys ends, its keymap is withdrawn and the generation moves,
    /// so keys are placed in the seat's keymap again.
    #[test]
    fn the_keymap_is_withdrawn_once_the_session_ends() {
        let mut mutter = FakeMutter::start(&rmlvo("fr"), 0);
        let injector = mutter.injector();
        let keymap = injector.keymap.clone();
        assert!(keymap.lock().unwrap().is_some());
        let before = crate::wayland::keymap::host_keymap_generation();
        mutter.ctl.send(Ctl::Close).unwrap();
        until(|| keymap.lock().unwrap().is_none());
        assert!(keymap.lock().unwrap().is_none(), "the keymap is withdrawn");
        assert!(crate::wayland::keymap::host_keymap_generation() > before);
    }

    /// A key the user holds when a keymap change replaces the keyboard is still held on the new
    /// one: a Shift held over a text still raises the letter typed after it, and raises letters
    /// once it is pressed again later.
    #[test]
    fn a_key_held_across_a_keymap_change_stays_held() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        let tap = |code| {
            injector.key(code, true);
            injector.key(code, false);
        };
        injector.key(50, true);
        injector.type_text("é");
        tap(53);
        injector.key(50, false);
        tap(29);
        injector.key(50, true);
        tap(53);
        injector.key(50, false);
        assert_eq!(mutter.wait_typed("éXyX"), "éXyX");
    }

    /// A letter held across a keymap change is not pressed again on the new keyboard: it is
    /// typed once.
    #[test]
    fn a_letter_held_across_a_keymap_change_is_typed_once() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        injector.key(38, true);
        injector.type_text("é");
        injector.key(38, false);
        injector.key(29, true);
        injector.key(29, false);
        assert_eq!(mutter.wait_typed("aéy"), "aéy");
    }

    /// A layout switch of the user's to one that has the character waited for, landing ahead
    /// of the keyboard that binds it, does not end the hold: the character goes on that layout's
    /// own key once the user's keymap is back.
    #[test]
    fn a_switch_to_a_layout_with_the_character_does_not_end_the_wait() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.seen.lock().unwrap().switch_on_set = Some(rmlvo("fr"));
        let injector = mutter.injector();
        injector.type_text("éz");
        assert_eq!(mutter.wait_typed("éz"), "éz");
        assert_eq!(mutter.seen.lock().unwrap().lost, 0);
    }

    /// A Shift held over a keymap change that is refused still raises the letters typed while
    /// it is held.
    #[test]
    fn a_shift_held_over_a_refused_keymap_change_still_raises_letters() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.refuse.store(true, Ordering::Relaxed);
        let injector = mutter.injector();
        injector.key(50, true);
        injector.type_text("é");
        injector.key(53, true);
        injector.key(53, false);
        injector.key(50, false);
        injector.key(29, true);
        injector.key(29, false);
        assert_eq!(mutter.wait_typed("Xy"), "Xy");
    }

    /// Text typed while a Shift held over a keymap change is pressed again comes out as sent,
    /// whatever the new keyboard's first report of its modifiers says.
    #[test]
    fn text_after_a_shift_is_pressed_again_comes_out_as_sent() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        injector.key(50, true);
        injector.type_text("é");
        injector.type_text("ab");
        injector.key(50, false);
        assert_eq!(mutter.wait_typed("éab"), "éab");
    }

    /// A refused keymap change leaves the binds of the one before it standing, and the
    /// characters they bind are typed on them.
    #[test]
    fn a_refused_keymap_change_leaves_the_binds_before_it_in_use() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("é"), "é");
        mutter.refuse.store(true, Ordering::Relaxed);
        injector.type_text("ü");
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("éé"), "éé");
    }

    /// The refusal of a keymap change given up on, coming late, does not end the wait for the
    /// change asked for after it. The first call is held until the worker has taken the second
    /// text from its queue, which opens the second change, so the refusal lands while that change
    /// waits, and each change gets [`LATE_REFUSAL_LIMIT`]: a loaded machine can starve the fake's
    /// thread for longer than [`KEYMAP_CYCLE_LIMIT`] once the setter is free.
    #[test]
    fn a_late_refusal_of_a_change_given_up_on_leaves_the_next_one_alone() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.hold.store(true, Ordering::Relaxed);
        let injector = mutter.injector_tuned(IDLE_RESET, LATE_REFUSAL_LIMIT, Duration::ZERO);
        injector.type_text("é");
        let deadline = std::time::Instant::now() + PATIENCE;
        while !injector.warned.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            injector.warned.load(Ordering::Relaxed),
            "the first change is given up"
        );
        injector.type_text("é");
        let taken = || injector.queue.lock().unwrap().is_empty();
        let deadline = std::time::Instant::now() + PATIENCE;
        while !taken() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(taken(), "the worker takes the second text");
        mutter.let_go.store(true, Ordering::Relaxed);
        assert_eq!(mutter.wait_typed("é"), "é");
    }

    /// Once the thread that sets the keymap has ended, keys and the text a layout carries go
    /// on being typed, and what it lacks is not.
    #[test]
    fn input_goes_on_after_the_keymap_thread_ends() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        mutter.die.store(true, Ordering::Relaxed);
        let injector = mutter.injector_tuned(IDLE_RESET, PATIENCE, Duration::from_millis(10));
        injector.type_text("é");
        std::thread::sleep(Duration::from_millis(200));
        injector.type_text("éa");
        injector.key(53, true);
        injector.key(53, false);
        assert_eq!(mutter.wait_typed("ax"), "ax");
    }

    /// Binds left in place by a keymap thread that has ended are not given back after the idle
    /// time, and input goes on past it.
    #[test]
    fn input_goes_on_past_the_idle_time_after_the_keymap_thread_ends() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let idle = Duration::from_millis(150);
        let injector = mutter.injector_tuned(idle, PATIENCE, Duration::from_millis(10));
        injector.type_text("é");
        assert_eq!(mutter.wait_typed("é"), "é");
        mutter.die.store(true, Ordering::Relaxed);
        injector.type_text("ñ");
        std::thread::sleep(3 * idle);
        injector.type_text("a");
        assert_eq!(mutter.wait_typed("éa"), "éa");
    }

    /// Text handed over once the EIS session has ended is not taken, so the caller types it
    /// another way.
    #[test]
    fn text_handed_over_after_the_session_ended_is_not_taken() {
        let mut mutter = FakeMutter::start(&rmlvo("us"), 0);
        let injector = mutter.injector();
        assert!(injector.type_text("é"));
        mutter.ctl.send(Ctl::Close).unwrap();
        let deadline = std::time::Instant::now() + PATIENCE;
        while injector.alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!injector.type_text("é"));
    }

    /// A peer that never begins its handshake cannot keep session setup waiting forever.
    #[test]
    fn a_silent_eis_socket_does_not_hold_up_the_portal_session() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = EiInjector::spawn(OwnedFd::from(client), None);
            tx.send(result.is_err()).unwrap();
        });
        let result = rx.recv_timeout(HANDSHAKE_TIMEOUT + Duration::from_secs(3));
        if result == Ok(true) {
            use std::io::Read;
            let mut fd = libc::pollfd {
                fd: server.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` points to one initialized pollfd for the duration of the call.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 1000) }, 1);
            assert_eq!(server.read(&mut [0; 1]).unwrap(), 0);
        }
        drop(server);
        thread.join().unwrap();
        assert_eq!(result, Ok(true));
    }

    /// A server that closes before the handshake is reported as unavailable.
    #[test]
    fn a_closed_eis_socket_fails_the_handshake() {
        let (server, client) = UnixStream::pair().unwrap();
        drop(server);
        assert!(EiInjector::spawn(OwnedFd::from(client), None).is_err());
    }

    /// A server that begins the handshake but never completes it is bounded too.
    #[test]
    fn a_partial_eis_handshake_does_not_hold_up_the_portal_session() {
        let (server, client) = UnixStream::pair().unwrap();
        let context = eis::Context::new(server).unwrap();
        let _handshaker = EisHandshaker::new(&context, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = EiInjector::spawn(OwnedFd::from(client), None);
            tx.send(result.is_err()).unwrap();
        });
        let result = rx.recv_timeout(HANDSHAKE_TIMEOUT + Duration::from_secs(3));
        drop(context);
        thread.join().unwrap();
        assert_eq!(result, Ok(true));
    }

    /// The injector, run against a minimal in-process EIS server, emits the protocol a
    /// compositor expects: it binds the seat, starts emulating before the first event, and
    /// sends absolute motion, buttons, keys, and discrete scroll with the values handed to it,
    /// each committed by a frame. A move carrying its fraction of the output is placed in the
    /// device's region, whose size and origin differ from the logical point's.
    #[test]
    fn injector_emits_the_expected_eis_protocol() {
        let (server_sock, client_sock) = UnixStream::pair().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let server = eis_server(server_sock, vec![vec![(12, 24, 2176, 2160)]], seen.clone());

        let injector =
            EiInjector::spawn(OwnedFd::from(client_sock), None).expect("injector binds a device");
        injector.pointer_motion_abs(400.0, 300.0, None);
        injector.pointer_motion_abs(1440.0, 672.0, Some((0.75, 0.75)));
        injector.pointer_button(0x110, true);
        injector.pointer_button(0x110, false);
        injector.key(38, true);
        injector.key(38, false);
        injector.pointer_axis_discrete(0, 1);
        std::thread::sleep(Duration::from_millis(400));
        drop(injector);
        server.join().unwrap();

        let got = seen.lock().unwrap().clone();
        assert!(
            got.contains(&"start".to_string()),
            "start_emulating: {got:?}"
        );
        assert!(
            got.contains(&"abs 0 400 300".to_string()),
            "absolute motion: {got:?}"
        );
        assert!(
            got.contains(&"abs 0 1644 1644".to_string()),
            "absolute motion placed in the device region: {got:?}"
        );
        assert!(
            got.contains(&"button 272 true".to_string()),
            "left press: {got:?}"
        );
        assert!(
            got.contains(&"button 272 false".to_string()),
            "left release: {got:?}"
        );
        assert!(
            got.contains(&"key 30 true".to_string()),
            "key press: {got:?}"
        );
        assert!(
            got.contains(&"key 30 false".to_string()),
            "key release: {got:?}"
        );
        assert!(
            got.contains(&"scroll 0 120".to_string()),
            "discrete scroll: {got:?}"
        );
    }

    /// With one absolute device per monitor, as Mutter gives each screencast stream, the
    /// injector sends each point on the device whose region holds it, so the second monitor's
    /// motion is not dropped on the first one's device, and a fraction is placed in the region
    /// of the device the point went to.
    #[test]
    fn injector_sends_each_point_on_the_device_of_its_monitor() {
        let (server_sock, client_sock) = UnixStream::pair().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let regions = vec![vec![(0, 0, 2544, 1318)], vec![(0, 1318, 2556, 1302)]];
        let server = eis_server(server_sock, regions, seen.clone());

        let injector =
            EiInjector::spawn(OwnedFd::from(client_sock), None).expect("injector binds a device");
        injector.pointer_motion_abs(100.0, 1400.0, None);
        injector.pointer_motion_abs(100.0, 100.0, None);
        injector.pointer_motion_abs(100.0, 1400.0, Some((0.5, 0.5)));
        std::thread::sleep(Duration::from_millis(400));
        drop(injector);
        server.join().unwrap();

        let got = seen.lock().unwrap().clone();
        assert!(
            got.contains(&"abs 1 100 1400".to_string()),
            "bottom monitor's device: {got:?}"
        );
        assert!(
            got.contains(&"abs 0 100 100".to_string()),
            "top monitor's device: {got:?}"
        );
        assert!(
            got.contains(&"abs 1 1278 1969".to_string()),
            "fraction placed in the bottom monitor's region: {got:?}"
        );
    }
}
