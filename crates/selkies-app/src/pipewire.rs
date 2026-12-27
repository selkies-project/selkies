/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Plays sound by PipeWire's own interface, which takes it as the device is about to play it,
//! where `PulseAudio`'s holds some 20 ms of it first.
//!
//! The library is looked for as the program runs, and is never a requirement: without one, or with
//! an older one than [`OLDEST`], the sound goes the other way. So it does where the thread that is
//! asked for sound has no realtime priority, since the whole of the device's sound then waits for
//! a thread that may come late, other programs' too. The thread itself says whether it has it, as
//! it begins and twice a second from then on.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use libloading::Library;

/// The oldest library that is used, by its major and minor number.
const OLDEST: (u32, u32) = (1, 0);
const LIBRARY: &str = "libpipewire-0.3.so.0";
/// Where the versions that have one keep the setup of clients with a realtime thread. In later
/// ones every client has it.
const REALTIME_SETUP: &str = "/usr/share/pipewire/client-rt.conf";
/// How long the first turn is waited for, and its thread's priority from then on: a desktop's own
/// service may have to be asked for that.
const PATIENCE: Duration = Duration::from_millis(700);
const PATIENCE_PRIORITY: Duration = Duration::from_millis(250);
const RATE: u32 = 48_000;
/// How many samples are played between two looks at the priority.
const LOOK: usize = RATE as usize / 2;

/// `PW_DIRECTION_OUTPUT` and `PW_ID_ANY`.
const OUTPUT: c_int = 1;
const ANY: u32 = u32::MAX;
/// `PW_STREAM_FLAG_AUTOCONNECT`, `_MAP_BUFFERS` and `_RT_PROCESS`.
const FLAGS: c_int = 1 | 1 << 2 | 1 << 4;
/// `PW_STREAM_STATE_ERROR` and `_UNCONNECTED`; those above are of a stream that is there.
const UNCONNECTED: c_int = 0;

type Handle = *mut c_void;

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $out:ty)?;)*) => {
        /// The functions that are taken from the library.
        #[derive(Clone, Copy)]
        struct Functions { $($name: unsafe extern "C" fn($($arg),*) $(-> $out)?,)* }

        impl Functions {
            /// # Safety
            /// `library` is `PipeWire`'s, whose functions have these arguments.
            unsafe fn of(library: &Library) -> Result<Self, String> {
                // SAFETY: the caller's, for each of them.
                Ok(Self { $($name: *unsafe { library.get(concat!(stringify!($name), "\0")) }
                    .map_err(|err| err.to_string())?,)* })
            }
        }
    };
}

functions! {
    pw_init: fn(*mut c_int, *mut *mut *mut c_char);
    pw_get_library_version: fn() -> *const c_char;
    pw_properties_new_string: fn(*const c_char) -> Handle;
    pw_thread_loop_new: fn(*const c_char, *const c_void) -> Handle;
    pw_thread_loop_get_loop: fn(Handle) -> Handle;
    pw_thread_loop_start: fn(Handle) -> c_int;
    pw_thread_loop_stop: fn(Handle);
    pw_thread_loop_destroy: fn(Handle);
    pw_context_new: fn(Handle, Handle, usize) -> Handle;
    pw_context_connect: fn(Handle, Handle, usize) -> Handle;
    pw_context_destroy: fn(Handle);
    pw_stream_new: fn(Handle, *const c_char, Handle) -> Handle;
    pw_stream_add_listener: fn(Handle, *mut Hook, *const Events, *mut c_void);
    pw_stream_connect: fn(Handle, c_int, u32, c_int, *mut *const c_void, u32) -> c_int;
    pw_stream_dequeue_buffer: fn(Handle) -> *mut Buffer;
    pw_stream_queue_buffer: fn(Handle, *mut Buffer) -> c_int;
    pw_stream_destroy: fn(Handle);
}

/// `struct spa_hook`, which the library writes.
#[repr(C)]
struct Hook([*mut c_void; 6]);

/// `struct pw_stream_events`, of its first version.
#[repr(C)]
struct Events {
    version: u32,
    destroy: Option<extern "C" fn()>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<extern "C" fn()>,
    io_changed: Option<extern "C" fn()>,
    param_changed: Option<extern "C" fn()>,
    add_buffer: Option<extern "C" fn()>,
    remove_buffer: Option<extern "C" fn()>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<extern "C" fn()>,
}

static EVENTS: Events = Events {
    version: 0,
    destroy: None,
    state_changed: Some(state_changed),
    control_info: None,
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(process),
    drained: None,
};

/// `struct pw_buffer`, up to what is read of it.
#[repr(C)]
struct Buffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut Data,
}

#[repr(C)]
struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut Chunk,
}

#[repr(C)]
struct Chunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

/// Which way a session's sound goes, for all who have to do with it: by this interface, until
/// something is in the way of that, and by the usual one from then on. A copy is the same one.
#[derive(Clone, Default)]
pub struct Route(Arc<Way>);

#[derive(Default)]
struct Way {
    is_left: AtomicBool,
    is_taken: AtomicBool,
}

impl Route {
    /// Whether the sound may still go by this interface.
    pub fn is_open(&self) -> bool {
        !self.0.is_left.load(Ordering::Relaxed)
    }

    /// Whether anything was tried or said of it.
    pub fn is_new(&self) -> bool {
        self.is_open() && !self.0.is_taken.load(Ordering::Relaxed)
    }

    /// It does, which is said once.
    pub fn take(&self) {
        if !self.0.is_taken.swap(true, Ordering::Relaxed) {
            log::info!(
                target: "audio",
                "the sound goes by PipeWire's own interface: its thread has realtime priority"
            );
        }
    }

    /// It goes the usual way for the rest of the session, which is said once.
    pub fn leave(&self, why: &str) {
        if !self.0.is_left.swap(true, Ordering::Relaxed) {
            log::info!(
                target: "audio",
                "the sound goes by the usual interface and not by PipeWire's own: {why}"
            );
        }
    }
}

/// Whether the sound server that answers for `PulseAudio` is `PipeWire`'s. It may be there beside
/// a real one, for the screen's sake alone, and would then play into nothing. The answer is kept,
/// as each time it is asked for leaves a connection behind.
pub fn is_the_server() -> bool {
    static IS: AtomicBool = AtomicBool::new(false);
    if !IS.load(Ordering::Relaxed) {
        let asked = pulseaudio::Client::from_env(c"Selkies")
            .ok()
            .and_then(|client| {
                let runtime = tokio::runtime::Builder::new_current_thread().build().ok()?;
                runtime.block_on(client.server_info()).ok()?.server_name
            });
        let is = asked.is_some_and(|name| name.to_string_lossy().contains("PipeWire"));
        IS.store(is, Ordering::Relaxed);
    }
    IS.load(Ordering::Relaxed)
}

/// The library, once it was found, or why it is not used.
fn functions() -> Result<Functions, String> {
    static FOUND: OnceLock<Result<Functions, String>> = OnceLock::new();
    FOUND.get_or_init(find).clone()
}

fn find() -> Result<Functions, String> {
    // SAFETY: what the library runs as it is loaded needs nothing of us. It is never let go of,
    // as the threads it begins may outlive what began them.
    let library = unsafe { Library::new(LIBRARY) }.map_err(|_| "it is not installed".to_owned())?;
    let library: &'static Library = Box::leak(Box::new(library));
    // SAFETY: the library has this name for this interface alone.
    let functions = unsafe { Functions::of(library) }?;
    // SAFETY: it returns a string that is always there.
    let version = unsafe { CStr::from_ptr((functions.pw_get_library_version)()) };
    let version = version.to_string_lossy();
    if version_of(&version).is_none_or(|version| version < OLDEST) {
        return Err(format!("its version {version} is too old"));
    }
    // SAFETY: it may be given no arguments of the program.
    unsafe { (functions.pw_init)(ptr::null_mut(), ptr::null_mut()) };
    Ok(functions)
}

fn version_of(text: &str) -> Option<(u32, u32)> {
    let mut numbers = text.split('.').map(str::parse);
    Some((numbers.next()?.ok()?, numbers.next()?.ok()?))
}

/// What the sound's thread says of itself.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stand {
    /// It had no turn yet.
    Waiting,
    /// It had one, without the priority.
    Common,
    /// It has the priority, and is not given sound yet.
    Ready,
    /// It plays.
    Playing,
    /// The priority was taken from it.
    Demoted,
    /// The server is gone, or gave the stream up.
    Gone,
}

struct Shared {
    stand: AtomicU8,
}

impl Shared {
    fn is(&self, stand: Stand) -> bool {
        self.stand.load(Ordering::Acquire) == stand as u8
    }

    fn set(&self, stand: Stand) {
        self.stand.store(stand as u8, Ordering::Release);
    }
}

/// What fills the sound, and what hears why it plays no longer.
type Play = Box<dyn FnMut(&mut [f32]) + Send>;
type Lost = Box<dyn Fn(&'static str) + Send>;

/// What the library's threads are given.
struct Side {
    functions: Functions,
    stream: Handle,
    channels: usize,
    since_look: usize,
    shared: Arc<Shared>,
    play: Play,
    lost: Lost,
}

/// Whether this thread is served before all common ones.
fn has_priority() -> bool {
    // SAFETY: it asks for the calling thread and writes nothing.
    let policy = unsafe { libc::sched_getscheduler(0) };
    let policy = policy & !libc::SCHED_RESET_ON_FORK;
    policy == libc::SCHED_FIFO || policy == libc::SCHED_RR
}

impl Side {
    /// Fills what the device is about to play.
    fn fill(&mut self, out: &mut [f32]) {
        let shared = &self.shared;
        if shared.is(Stand::Waiting) || shared.is(Stand::Common) {
            shared.set(if has_priority() {
                Stand::Ready
            } else {
                Stand::Common
            });
        }
        if !shared.is(Stand::Playing) {
            out.fill(0.0);
            return;
        }
        (self.play)(out);
        self.since_look += out.len() / self.channels;
        if self.since_look >= LOOK {
            self.since_look = 0;
            if !has_priority() {
                shared.set(Stand::Demoted);
                (self.lost)("its realtime priority was taken away");
            }
        }
    }
}

unsafe extern "C" fn process(data: *mut c_void) {
    // SAFETY: `data` is the `Side` that was given with the events, which outlives the stream. The
    // sound's thread is the only one that is given it mutably, one turn after the other.
    let side = unsafe { &mut *data.cast::<Side>() };
    // SAFETY: the stream is there as long as its events come, and this is its own thread.
    let buffer = unsafe { (side.functions.pw_stream_dequeue_buffer)(side.stream) };
    if buffer.is_null() {
        return;
    }
    // SAFETY: a buffer that was handed out is whole, and nobody else's until it is given back.
    // `MAP_BUFFERS` has its memory in place, of `maxsize` bytes, and the format has it in floats.
    unsafe {
        let whole = &*(*buffer).buffer;
        if whole.n_datas > 0 && !(*whole.datas).data.is_null() {
            let data = &*whole.datas;
            let stride = side.channels * size_of::<f32>();
            let room = data.maxsize as usize / stride;
            let wanted = usize::try_from((*buffer).requested).unwrap_or(0);
            let frames = if wanted == 0 { room } else { wanted.min(room) };
            let samples = frames * side.channels;
            side.fill(std::slice::from_raw_parts_mut(data.data.cast(), samples));
            let chunk = &mut *data.chunk;
            chunk.offset = 0;
            chunk.stride = i32::try_from(stride).unwrap_or(0);
            chunk.size = u32::try_from(frames * stride).unwrap_or(0);
        }
        (side.functions.pw_stream_queue_buffer)(side.stream, buffer);
    }
}

unsafe extern "C" fn state_changed(data: *mut c_void, old: c_int, new: c_int, _why: *const c_char) {
    if new > UNCONNECTED || old <= UNCONNECTED {
        return;
    }
    // SAFETY: as for `process`. This is another thread than the sound's, so no more than what may
    // be shared is taken: the state, and the listener, which only this and a demoted one call.
    let (shared, lost) = unsafe {
        let side = data.cast::<Side>();
        (&(*side).shared, &(*side).lost)
    };
    let played = shared.is(Stand::Playing);
    shared.set(Stand::Gone);
    if played {
        lost("the sound server let go of it");
    }
}

/// A sound that plays, until this is dropped.
pub struct Playing {
    functions: Functions,
    main: Handle,
    context: Handle,
    stream: Handle,
    side: *mut Side,
    shared: Arc<Shared>,
    _hook: Box<Hook>,
}

// SAFETY: the handles may be used on any thread that has the loop stopped, which it is as they are
// let go of, and nothing else is done with them.
unsafe impl Send for Playing {}

impl Drop for Playing {
    fn drop(&mut self) {
        let functions = self.functions;
        // What the server says from here on is no news.
        self.shared.set(Stand::Gone);
        // SAFETY: the loop's thread is over once it is stopped, so nobody else uses these, and each
        // is destroyed once, before what it belongs to. A context takes its connection and its
        // sound's thread along, after which nothing has the `Side`.
        unsafe {
            (functions.pw_thread_loop_stop)(self.main);
            if !self.stream.is_null() {
                (functions.pw_stream_destroy)(self.stream);
            }
            if !self.context.is_null() {
                (functions.pw_context_destroy)(self.context);
            }
            (functions.pw_thread_loop_destroy)(self.main);
            drop(Box::from_raw(self.side));
        }
    }
}

/// Where each of a device's channels stands, in the order of
/// [`selkies_client_core::audio::Order::Wave`], by the numbers of `enum spa_audio_channel`.
fn places(channels: usize) -> Option<&'static [u32]> {
    const ALL: [u32; 8] = [3, 4, 5, 6, 12, 13, 7, 8];
    match channels {
        1 => Some(&[2]),
        4 => Some(&[3, 4, 12, 13]),
        2 | 6 | 8 => Some(&ALL[..channels]),
        _ => None,
    }
}

/// The format as the library reads it (`SPA_PARAM_EnumFormat`): floats of this processor, at
/// [`RATE`].
fn format(places: &[u32]) -> Vec<u64> {
    let channels = u32::try_from(places.len()).unwrap_or(0);
    let float = if cfg!(target_endian = "little") {
        0x11b
    } else {
        0x11c
    };
    let mut words: Vec<u32> = vec![0, 15, 0x4_0003, 3];
    // The media's type and its kind, the samples' format, their rate, and the channels.
    for (key, kind, value) in [
        (1, 3, 1),
        (2, 3, 1),
        (0x1_0001, 3, float),
        (0x1_0003, 4, RATE),
        (0x1_0004, 4, channels),
    ] {
        words.extend([key, 0, 4, kind, value, 0]);
    }
    words.extend([0x1_0005, 0, 8 + 4 * channels, 13, 4, 3]);
    words.extend(places);
    if words.len() % 2 == 1 {
        words.push(0);
    }
    words[0] = u32::try_from(4 * (words.len() - 2)).unwrap_or(0);
    let pair = |[a, b]: &[u32; 2]| {
        let [a, b] = [a.to_ne_bytes(), b.to_ne_bytes()];
        u64::from_ne_bytes([a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]])
    };
    words.as_chunks().0.iter().map(pair).collect()
}

/// A value of the properties, between quotes.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars().filter(|c| !c.is_control()) {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Plays what `play` fills, on the device named `target` or the system's own, and asks for
/// `period` samples at a time, which the device may have more or less of. `lost` hears why it
/// plays no longer. Returns once the sound's thread is known to have its priority.
pub fn play(
    target: Option<&str>,
    channels: usize,
    period: u32,
    play: impl FnMut(&mut [f32]) + Send + 'static,
    lost: impl Fn(&'static str) + Send + 'static,
) -> Result<Playing, String> {
    let functions = functions()?;
    let places = places(channels).ok_or("no layout for so many channels")?;
    let text = |text: String| CString::new(text).map_err(|err| err.to_string());
    // The session manager would have the stream on the device it was moved to in another session,
    // and as loud, whatever this one's user picks.
    let mut asked = format!(
        "{{ media.type = Audio media.category = Playback application.name = Selkies \
         node.name = selkies-client node.description = Selkies node.latency = {period}/{RATE} \
         state.restore-target = false state.restore-props = false"
    );
    if let Some(target) = target {
        asked.push_str(" target.object = ");
        asked.push_str(&quoted(target));
    }
    asked.push_str(" }");
    let asked = text(asked)?;
    let has_setup = std::path::Path::new(REALTIME_SETUP).exists();
    let setup = has_setup.then_some(c"{ config.name = client-rt.conf }");
    let shared = Arc::new(Shared {
        stand: AtomicU8::new(Stand::Waiting as u8),
    });
    let side = Box::new(Side {
        functions,
        stream: ptr::null_mut(),
        channels,
        since_look: 0,
        shared: Arc::clone(&shared),
        play: Box::new(play),
        lost: Box::new(lost),
    });
    // SAFETY: the name is a string, and no properties are given.
    let main = unsafe { (functions.pw_thread_loop_new)(c"selkies-sound".as_ptr(), ptr::null()) };
    if main.is_null() {
        return Err("it has no loop".to_owned());
    }
    let mut playing = Playing {
        functions,
        main,
        context: ptr::null_mut(),
        stream: ptr::null_mut(),
        side: Box::into_raw(side),
        shared: Arc::clone(&shared),
        _hook: Box::new(Hook([ptr::null_mut(); 6])),
    };
    let format = format(places);
    let mut formats = [format.as_ptr().cast::<c_void>()];
    // SAFETY: the loop's thread is begun last, so that nobody else uses any of this before. The
    // properties are the library's once they are given to it. The hook and the `Side` stay where
    // they are until `Playing` is dropped, and the events are there for good. A connection belongs
    // to its context.
    unsafe {
        let setup = setup.map_or(ptr::null_mut(), |setup| {
            (functions.pw_properties_new_string)(setup.as_ptr())
        });
        let main_loop = (functions.pw_thread_loop_get_loop)(main);
        playing.context = (functions.pw_context_new)(main_loop, setup, 0);
        if playing.context.is_null() {
            return Err("it has no setup".to_owned());
        }
        let core = (functions.pw_context_connect)(playing.context, ptr::null_mut(), 0);
        if core.is_null() {
            return Err("no server of it answers".to_owned());
        }
        let asked = (functions.pw_properties_new_string)(asked.as_ptr());
        playing.stream = (functions.pw_stream_new)(core, c"Selkies".as_ptr(), asked);
        if playing.stream.is_null() {
            return Err("it has no stream".to_owned());
        }
        (*playing.side).stream = playing.stream;
        let hook = ptr::from_mut(playing._hook.as_mut());
        let data = playing.side.cast();
        (functions.pw_stream_add_listener)(playing.stream, hook, &raw const EVENTS, data);
        let formats = formats.as_mut_ptr();
        let told = (functions.pw_stream_connect)(playing.stream, OUTPUT, ANY, FLAGS, formats, 1);
        if told < 0 || (functions.pw_thread_loop_start)(main) < 0 {
            return Err("its stream does not begin".to_owned());
        }
    }
    let begun = Instant::now();
    let mut turned = None;
    while !shared.is(Stand::Ready) {
        if shared.is(Stand::Gone) {
            return Err("its server refused the stream".to_owned());
        }
        if shared.is(Stand::Common) {
            let turned: &mut Instant = turned.get_or_insert_with(Instant::now);
            if turned.elapsed() > PATIENCE_PRIORITY {
                return Err("its thread has no realtime priority".to_owned());
            }
        } else if begun.elapsed() > PATIENCE {
            return Err("its device takes no sound".to_owned());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    shared.set(Stand::Playing);
    Ok(playing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_format_is_as_the_library_writes_it() {
        let bytes: Vec<u8> = format(places(2).expect("two"))
            .iter()
            .flat_map(|word| word.to_ne_bytes())
            .collect();
        let words: Vec<u32> = bytes
            .as_chunks()
            .0
            .iter()
            .map(|word| u32::from_ne_bytes(*word))
            .collect();
        // What spa_format_audio_raw_build() makes of two channels at 48 kHz.
        let own = [
            0xa0, 0xf, 0x4_0003, 3, 1, 0, 4, 3, 1, 0, 2, 0, 4, 3, 1, 0, 0x1_0001, 0, 4, 3, 0x11b,
            0, 0x1_0003, 0, 4, 4, 48_000, 0, 0x1_0004, 0, 4, 4, 2, 0, 0x1_0005, 0, 0x10, 13, 4, 3,
            3, 4,
        ];
        assert_eq!(words, own);
        assert_eq!(places(6), Some(&[3, 4, 5, 6, 12, 13][..]));
        assert_eq!(places(4), Some(&[3, 4, 12, 13][..]));
        assert_eq!(places(3), None);
    }

    #[test]
    fn only_a_library_that_is_new_enough_is_used() {
        assert_eq!(version_of("1.4.2"), Some((1, 4)));
        assert!(version_of("0.3.48").is_some_and(|version| version < OLDEST));
        assert_eq!(version_of("later"), None);
    }

    #[test]
    fn a_name_cannot_end_its_property() {
        assert_eq!(quoted("alsa_output.pci"), "\"alsa_output.pci\"");
        assert_eq!(quoted("a\" b\\\n"), "\"a\\\" b\\\\\"");
    }

    #[test]
    fn a_session_keeps_the_way_it_was_given_up_for() {
        let route = Route::default();
        assert!(route.is_new() && route.is_open());
        route.take();
        assert!(!route.is_new() && route.is_open());
        let same = route.clone();
        same.leave("a test");
        assert!(!route.is_open() && !route.is_new());
    }
}
