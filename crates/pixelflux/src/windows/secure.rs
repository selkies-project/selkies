/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pictures of the desktop Windows keeps for itself, handed from a process that may capture it
//! to the one that streams.
//!
//! The lock screen and the prompt for administrator rights are on a desktop only SYSTEM captures. A
//! [`Painter`] does so in a process of SYSTEM's, at the size the stream has, and writes the pixels
//! into memory it shares; [`Handed`] is that memory in the streaming process, one more
//! [`Capturer`]. While [`SecureDesktop::up`] says so, every capture's source is one
//! (`source`), so the stream goes on with a key frame at each switch.
//!
//! The memory has room for two pictures, and an event goes each way. The reader sets `wanted` once
//! it is done with a picture, and the painter then writes the newest one where the reader is not,
//! says which that is, and sets `ready`: a picture is never written while it is read, none is
//! written that nobody waits for, and the one read is the newest. The reader's handles let it read
//! the memory, set the one event, and wait for the other. The memory's list lets in SYSTEM alone,
//! so they are not to be widened.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, GetCurrentThreadId,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::core::{BOOL, PCWSTR};

use super::source::Source;
use super::stage::Reads;
use super::{Apartment, Physical, monitors};
use crate::capturer::fit::Size;
use crate::capturer::{Capturer, Changed, Facts, Lost, Payload, Picture};

/// How long the painter waits for a change, or for the reader, before it looks at the other.
const TURN: Duration = Duration::from_millis(16);
/// How long it waits before it opens a lost source again.
const AGAIN: Duration = Duration::from_millis(50);
/// How often it asks whether the source still stands.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// How long a source may take to give its first picture before the next way in is tried.
const FIRST_PICTURE: Duration = Duration::from_secs(2);

/// A monitor to be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Order {
    /// Its place on the desktop, in its own pixels.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The size its pictures are to have.
    pub output_width: u32,
    pub output_height: u32,
    /// Whether they are to show the pointer.
    pub pointer: bool,
}

impl Order {
    fn output(&self) -> Size {
        Size {
            width: self.output_width,
            height: self.output_height,
        }
    }

    /// The display whose monitor stands there now.
    fn device(&self) -> Option<String> {
        let there = (self.x, self.y, self.width, self.height);
        monitors::list()
            .into_iter()
            .find(|m| (m.bounds.left, m.bounds.top, m.width(), m.height()) == there)
            .map(|m| m.device)
    }

    /// How long one picture is.
    fn picture(&self) -> usize {
        self.output_width as usize * 4 * self.output_height as usize
    }

    /// How long the shared memory is.
    fn length(&self) -> usize {
        HEAD + 2 * self.picture()
    }
}

/// Where the first picture starts.
const HEAD: usize = 64;
/// [`Head::newest`] once no more pictures come.
const OVER: u32 = 3;

/// What precedes the pictures.
#[repr(C)]
struct Head {
    /// 0 before the first picture, 1 or 2 for the place of the newest, or [`OVER`].
    newest: AtomicU32,
    /// When the screen showed each, on the crate's clock, which every process shares.
    captured_ns: [AtomicI64; 2],
}

/// Shared memory in this process.
struct View {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    order: Order,
}

// SAFETY: the memory is the process's, and what is written to it is ordered by `Head::newest`.
unsafe impl Send for View {}
// SAFETY: as above.
unsafe impl Sync for View {}

impl View {
    /// Map the memory behind `memory`, which holds the pictures of `order`.
    fn map(memory: HANDLE, access: FILE_MAP, order: Order) -> Result<Self, String> {
        // SAFETY: a new view of the whole section, which `Drop` ends.
        let at = unsafe { MapViewOfFile(memory, access, 0, 0, 0) };
        if at.Value.is_null() {
            let error = windows::core::Error::from_thread();
            return Err(format!("the pictures cannot be mapped: {error}"));
        }
        let view = Self { at, order };
        let mut mapped = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: the call fills the structure whose size it is told.
        unsafe {
            VirtualQuery(
                Some(at.Value),
                &mut mapped,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if mapped.RegionSize < order.length() {
            return Err("the pictures are shorter than their monitor".into());
        }
        Ok(view)
    }

    fn head(&self) -> &Head {
        // SAFETY: the memory is longer than a head, starts on a page, and holds nothing there but
        // atomics, for which every value is one.
        unsafe { &*self.at.Value.cast() }
    }

    /// Where the picture at `place`, 0 or 1, starts.
    fn picture(&self, place: usize) -> *mut u8 {
        // SAFETY: within the memory, whose length `map` asked for.
        unsafe {
            self.at
                .Value
                .cast::<u8>()
                .add(HEAD + place * self.order.picture())
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: mapped by `map`, and no slice of it outlives the view.
        let _ = unsafe { UnmapViewOfFile(self.at) };
    }
}

/// Wait for `event` up to `length`; whether it was set, which the wait takes back.
fn wait(event: &OwnedHandle, length: Duration) -> bool {
    // SAFETY: the handle is open for as long as it is borrowed.
    let waited =
        unsafe { WaitForSingleObject(HANDLE(event.as_raw_handle()), length.as_millis() as u32) };
    waited == WAIT_OBJECT_0
}

fn set(event: &OwnedHandle) {
    // SAFETY: as above.
    let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
}

/// Take `made` as this process's to close.
fn owned(what: &str, made: windows::core::Result<HANDLE>) -> Result<OwnedHandle, String> {
    made.map(|handle| {
        // SAFETY: a handle just made, which nothing else closes.
        unsafe { OwnedHandle::from_raw_handle(handle.0) }
    })
    .map_err(|error| format!("{what}: {error}"))
}

/// What the painter's thread and its owner share.
struct Easel {
    view: View,
    memory: OwnedHandle,
    wanted: OwnedHandle,
    ready: OwnedHandle,
    stop: AtomicBool,
}

/// The handles of a [`Painter`]'s pictures as another process has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handles {
    pub memory: isize,
    pub wanted: isize,
    pub ready: isize,
}

/// The capture of one monitor for another process, until it drops.
pub struct Painter(Arc<Easel>);

impl Painter {
    /// Paint the monitor `order` names on a thread of its own, into memory made with `list`.
    ///
    /// `follow` attaches the calling thread to the desktop that has the input, and tells whether
    /// that is still one to be shown; the painter ends where it is not. `say` takes why nothing is
    /// painted, once for each reason.
    ///
    /// # Errors
    /// `Ok(None)` where no monitor stands there; an error where the system refused.
    pub fn start(
        order: Order,
        list: &SECURITY_ATTRIBUTES,
        follow: fn() -> bool,
        say: fn(&str),
    ) -> Result<Option<Self>, String> {
        if order.device().is_none() {
            return Ok(None);
        }
        let length = order.length() as u64;
        // SAFETY: the calls make objects without a name, and `list` outlives them.
        let (memory, wanted, ready) = unsafe {
            (
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    Some(list),
                    PAGE_READWRITE,
                    (length >> 32) as u32,
                    length as u32,
                    PCWSTR::null(),
                ),
                CreateEventW(Some(list), false, false, None),
                CreateEventW(Some(list), false, false, None),
            )
        };
        let memory = owned("no shared memory", memory)?;
        let (wanted, ready) = (owned("no event", wanted)?, owned("no event", ready)?);
        let view = View::map(
            HANDLE(memory.as_raw_handle()),
            FILE_MAP_READ | FILE_MAP_WRITE,
            order,
        )?;
        let easel = Arc::new(Easel {
            view,
            memory,
            wanted,
            ready,
            stop: AtomicBool::new(false),
        });
        let painted = easel.clone();
        std::thread::Builder::new()
            .name("secure-desktop".into())
            .spawn(move || painted.paint(follow, say))
            .map_err(|error| format!("no thread: {error}"))?;
        Ok(Some(Self(easel)))
    }

    /// The pictures' handles in `process`, with no more rights than reading takes.
    ///
    /// # Errors
    /// The process has ended, or is not this one's to give a handle to.
    pub fn hand_to(&self, process: HANDLE) -> Result<Handles, String> {
        let give = |handle: &OwnedHandle, rights: u32| {
            let mut given = HANDLE::default();
            // SAFETY: the handles are open, and the new one is the other process's.
            unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    HANDLE(handle.as_raw_handle()),
                    process,
                    &mut given,
                    rights,
                    false,
                    DUPLICATE_HANDLE_OPTIONS(0),
                )
            }
            .map(|()| given.0 as isize)
            .map_err(|error| format!("the pictures cannot be handed over: {error}"))
        };
        Ok(Handles {
            memory: give(&self.0.memory, FILE_MAP_READ.0)?,
            wanted: give(&self.0.wanted, EVENT_MODIFY_STATE.0)?,
            ready: give(&self.0.ready, SYNCHRONIZATION_SYNCHRONIZE.0)?,
        })
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        // The thread ends by itself, at the latest a turn from now.
        self.0.stop.store(true, Ordering::Release);
    }
}

impl Easel {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Paint until stopped, or until `follow` finds the input on a desktop that is not to be shown.
    fn paint(&self, follow: fn() -> bool, say: fn(&str)) {
        let _com = Apartment::enter();
        let _pixels = Physical::enter();
        let order = &self.view.order;
        let (mut said, mut skipped) = (String::new(), 0);
        while !self.stopped() && follow() {
            let outcome = order
                .device()
                .ok_or_else(|| "the monitor is gone".to_string())
                .and_then(|device| Source::exact(&device, order.output(), order.pointer, skipped))
                .and_then(|mut source| self.fill(&mut source));
            match outcome {
                Ok(true) => {}
                Ok(false) => skipped += 1,
                // The end of the desktop ends its source, which is nothing to say.
                Err(why) if why != said && follow() => {
                    say(&why);
                    said = why;
                }
                Err(_) => {}
            }
            if !self.stopped() {
                std::thread::sleep(AGAIN);
            }
        }
        self.view.head().newest.store(OVER, Ordering::Release);
        set(&self.ready);
    }

    /// Hand over what `source` shows until this is stopped; false where no first picture came.
    ///
    /// # Errors
    /// Why the source was lost.
    fn fill(&self, source: &mut Source) -> Result<bool, String> {
        let (opened, mut checked) = (Instant::now(), Instant::now());
        let (mut fresh, mut any) = (false, false);
        while !self.stopped() {
            let wait_for_change = if fresh { Duration::ZERO } else { TURN };
            match source.capturer.poll(wait_for_change) {
                Ok(true) => {
                    source.renew();
                    (fresh, any) = (true, true);
                }
                Ok(false) if !any && opened.elapsed() >= FIRST_PICTURE => return Ok(false),
                Ok(false) => {}
                Err(lost) => return Err(lost.reason),
            }
            if fresh && wait(&self.wanted, TURN) {
                self.hand(source)?;
                fresh = false;
            }
            if checked.elapsed() >= CHECK_EVERY {
                checked = Instant::now();
                source.check().map_err(|lost| lost.reason)?;
            }
        }
        Ok(true)
    }

    /// Write the newest picture where the reader is not, and say so.
    fn hand(&self, source: &mut Source) -> Result<(), String> {
        let Some(captured_ns) = source.capturer.picture().map(|picture| picture.captured_ns) else {
            return Ok(());
        };
        let Some(Payload::Rows { data, stride, .. }) = source.picture(Reads::Memory)? else {
            return Ok(());
        };
        let (order, head) = (&self.view.order, self.view.head());
        let row = order.output_width as usize * 4;
        let place = usize::from(head.newest.load(Ordering::Relaxed) == 1);
        // SAFETY: the memory is this process's to write, and the reader has the other picture.
        let to =
            unsafe { std::slice::from_raw_parts_mut(self.view.picture(place), order.picture()) };
        for (to, from) in to.chunks_exact_mut(row).zip(data.chunks(stride)) {
            to.copy_from_slice(from.get(..row).ok_or("the picture is too narrow")?);
        }
        head.captured_ns[place].store(captured_ns, Ordering::Relaxed);
        head.newest.store(place as u32 + 1, Ordering::Release);
        set(&self.ready);
        source.capturer.coded();
        Ok(())
    }
}

/// Who shows the desktop Windows keeps for itself, where the host has someone.
pub trait SecureDesktop: Send + Sync {
    /// Whether that desktop has the input, and so the screen, now. Asked for every frame.
    fn up(&self) -> bool;
    /// Have the monitor `order` names shown.
    ///
    /// # Errors
    /// It cannot be, and why.
    fn show(&self, order: Order) -> Result<Handed, String>;
}

static SECURE: OnceLock<Arc<dyn SecureDesktop>> = OnceLock::new();

/// Have every capture of this process turn to `shown` while that desktop is up. The first call
/// counts.
pub fn install_secure_desktop(shown: Arc<dyn SecureDesktop>) {
    let _ = SECURE.set(shown);
}

/// Who shows it, while it is up.
pub(super) fn secure() -> Option<&'static Arc<dyn SecureDesktop>> {
    SECURE.get().filter(|secure| secure.up())
}

/// Whether another desktop than the calling thread's is on the screen, as Windows' own is while the
/// computer is locked or asks for administrator rights. False where the system does not say.
pub(super) fn away() -> bool {
    let mut shown = BOOL::from(true);
    // SAFETY: the thread's desktop is not to be closed, and the call fills the value whose size it
    // is told.
    unsafe {
        GetThreadDesktop(GetCurrentThreadId())
            .and_then(|desktop| {
                GetUserObjectInformationW(
                    HANDLE(desktop.0),
                    UOI_IO,
                    Some((&raw mut shown).cast()),
                    size_of::<BOOL>() as u32,
                    None,
                )
            })
            .is_ok()
            && !shown.as_bool()
    }
}

/// The pictures a [`Painter`] of another process hands over.
pub struct Handed {
    facts: Facts,
    view: View,
    wanted: OwnedHandle,
    ready: OwnedHandle,
    /// The place of the picture that is read, once one came.
    reading: Option<usize>,
    changed: bool,
    /// A picture was asked for that has not come.
    asked: bool,
    /// The pointer is to be shown where it was not, or no more where it was.
    turned: bool,
    _end: End,
}

/// Runs what it holds as it drops.
struct End(Option<Box<dyn FnOnce() + Send>>);

impl Drop for End {
    fn drop(&mut self) {
        if let Some(end) = self.0.take() {
            end();
        }
    }
}

impl Handed {
    /// The pictures of `order` behind `handles`, with `end` called once they are read no more.
    ///
    /// # Errors
    /// The memory is not the pictures of `order`.
    ///
    /// # Safety
    /// `handles` are this process's own, from [`Painter::hand_to`], and nothing else closes them.
    pub unsafe fn open(
        order: Order,
        handles: Handles,
        end: Box<dyn FnOnce() + Send>,
    ) -> Result<Self, String> {
        let end = End(Some(end));
        // SAFETY: the caller's.
        let [memory, wanted, ready] = [handles.memory, handles.wanted, handles.ready]
            .map(|handle| unsafe { OwnedHandle::from_raw_handle(handle as *mut _) });
        let view = View::map(HANDLE(memory.as_raw_handle()), FILE_MAP_READ, order)?;
        Ok(Self {
            facts: Facts {
                path: "the secure-desktop helper",
                width: order.width,
                height: order.height,
                hdr_white: None,
            },
            view,
            wanted,
            ready,
            reading: None,
            changed: false,
            asked: false,
            turned: false,
            _end: end,
        })
    }
}

impl Capturer for Handed {
    fn facts(&self) -> &Facts {
        &self.facts
    }

    fn poll(&mut self, wait_for: Duration) -> Result<bool, Lost> {
        if self.turned {
            return Err(Lost::source("the pointer is to be drawn another way"));
        }
        if !self.asked {
            set(&self.wanted);
            self.asked = true;
        }
        if !wait(&self.ready, wait_for) {
            return Ok(false);
        }
        match self.view.head().newest.load(Ordering::Acquire) {
            place @ (1 | 2) => {
                self.reading = Some(place as usize - 1);
                self.asked = false;
                self.changed = true;
                Ok(true)
            }
            OVER => Err(Lost::source("Windows' own desktop is gone")),
            _ => Ok(false),
        }
    }

    fn picture(&self) -> Option<Picture<'_>> {
        let place = self.reading?;
        // SAFETY: the memory is as long as `View::map` made sure of, and the painter writes this
        // picture only after `poll`, which takes this value whole, asked for another.
        let rows = unsafe {
            std::slice::from_raw_parts(self.view.picture(place), self.view.order.picture())
        };
        Some(Picture {
            payload: Payload::bgra(rows, self.view.order.output_width as usize * 4),
            changed: if self.changed {
                Changed::Somewhere
            } else {
                Changed::Nothing
            },
            captured_ns: self.view.head().captured_ns[place].load(Ordering::Relaxed),
        })
    }

    fn coded(&mut self) {
        self.changed = false;
    }

    fn show_cursor(&mut self, shown: bool) {
        self.turned = shown != self.view.order.pointer;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// The primary monitor at half its size.
    fn order() -> Order {
        let monitor = monitors::at(0).unwrap();
        Order {
            x: monitor.bounds.left,
            y: monitor.bounds.top,
            width: monitor.width(),
            height: monitor.height(),
            output_width: monitor.width() / 2,
            output_height: monitor.height() / 2,
            pointer: false,
        }
    }

    fn painter(order: Order) -> Option<Painter> {
        Painter::start(
            order,
            &SECURITY_ATTRIBUTES::default(),
            || true,
            |why| eprintln!("{why}"),
        )
        .unwrap()
    }

    /// The painter's pictures as this process, standing in for another, reads them.
    fn handed(painter: &Painter, order: Order, end: Box<dyn FnOnce() + Send>) -> Handed {
        // SAFETY: a pseudo-handle, and handles made for this process and handed on whole.
        unsafe {
            let handles = painter.hand_to(GetCurrentProcess()).unwrap();
            Handed::open(order, handles, end).unwrap()
        }
    }

    fn next(handed: &mut Handed) -> Result<(), Lost> {
        let by = Instant::now() + Duration::from_secs(20);
        while !handed.poll(Duration::from_millis(100))? {
            assert!(Instant::now() < by, "no picture came");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; reads the primary monitor"]
    fn a_monitors_pictures_come_at_the_size_asked_for_until_the_painter_ends() {
        static ENDS: AtomicUsize = AtomicUsize::new(0);
        let order = order();
        let painter = painter(order).unwrap();
        let end = Box::new(|| {
            ENDS.fetch_add(1, Ordering::Relaxed);
        });
        let mut handed = handed(&painter, order, end);
        assert!(handed.picture().is_none());
        let mut places = Vec::new();
        for _ in 0..3 {
            next(&mut handed).unwrap();
            let picture = handed.picture().unwrap();
            let (rows, stride) = picture.payload.rows();
            assert_eq!(stride, order.output_width as usize * 4);
            assert_eq!(rows.len(), stride * order.output_height as usize);
            assert!((0..=crate::clock::now_ns()).contains(&picture.captured_ns));
            places.push(handed.reading.unwrap());
        }
        assert!(places.windows(2).all(|two| two[0] != two[1]), "{places:?}");
        drop(painter);
        let lost = loop {
            if let Err(lost) = next(&mut handed) {
                break lost;
            }
        };
        assert_eq!(lost, Lost::source("Windows' own desktop is gone"));
        drop(handed);
        assert_eq!(ENDS.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; reads the primary monitor"]
    fn a_picture_that_is_read_is_not_written() {
        let order = order();
        let painter = painter(order).unwrap();
        let mut handed = handed(&painter, order, Box::new(|| {}));
        next(&mut handed).unwrap();
        let place = handed.reading.unwrap();
        let mark = painter.0.view.picture(place);
        // SAFETY: the painter has no picture to write here until the reader asks for one.
        unsafe { mark.write(0x5a) };
        std::thread::sleep(TURN * 10);
        assert_eq!(handed.picture().unwrap().payload.rows().0[0], 0x5a);
        // The one asked for goes to the other place, and this one stays until the next.
        next(&mut handed).unwrap();
        assert_ne!(handed.reading, Some(place));
    }

    #[test]
    fn the_readers_memory_is_not_to_be_written() {
        let order = order();
        let painter = painter(order).unwrap();
        // SAFETY: a pseudo-handle.
        let handles = unsafe { painter.hand_to(GetCurrentProcess()) }.unwrap();
        let memory = HANDLE(handles.memory as *mut _);
        assert!(View::map(memory, FILE_MAP_READ | FILE_MAP_WRITE, order).is_err());
        let longer = Order {
            output_height: order.output_height * 4,
            ..order
        };
        assert!(View::map(memory, FILE_MAP_READ, longer).is_err());
        assert!(View::map(memory, FILE_MAP_READ, order).is_ok());
    }

    #[test]
    fn a_monitor_that_is_not_there_is_not_painted() {
        let nowhere = Order {
            x: order().x + 1,
            ..order()
        };
        assert!(painter(nowhere).is_none());
    }

    #[test]
    fn the_painter_ends_where_the_desktop_is_not_to_be_shown() {
        let order = order();
        let list = SECURITY_ATTRIBUTES::default();
        let painter = Painter::start(order, &list, || false, |_| {}).unwrap();
        let mut handed = handed(&painter.unwrap(), order, Box::new(|| {}));
        assert!(next(&mut handed).is_err());
    }

    #[test]
    fn a_pointer_asked_for_later_opens_the_source_again() {
        let order = order();
        let painter = painter(order).unwrap();
        let mut handed = handed(&painter, order, Box::new(|| {}));
        handed.show_cursor(false);
        assert!(handed.poll(Duration::ZERO).is_ok());
        handed.show_cursor(true);
        assert!(handed.poll(Duration::ZERO).is_err());
    }
}
