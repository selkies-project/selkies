/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pointer's image as it changes, for the consumer's cursor sink: the pointer stays out of
//! the captured pictures, so that moving it codes nothing.
//!
//! One thread serves every capture of the process, as the pointer is the desktop's. The system
//! tells it of each new shape through an accessibility event; the shape is looked at now and then
//! as well, since a program may show another without one.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, DispatchMessageW, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, GetCursorInfo,
    GetIconInfo, GetSystemMetrics, HCURSOR, ICONINFO, IDC_ARROW, LoadCursorW, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, OBJID_CURSOR, PM_REMOVE, PeekMessageW,
    QS_ALLINPUT, SM_MOUSEPRESENT, WINEVENT_OUTOFCONTEXT,
};

use super::secure::secure;
use crate::capturer::pointer;
use crate::sink::{CursorImage, CursorSink};
use crate::{SHUTDOWN, join_within};

/// How often the shape is looked at without an event, in milliseconds.
const LOOK_EVERY: u32 = 50;

/// The longest edge handed over, larger pictures being scaled down; none where 0 or less.
static SIZE_CAP: AtomicI32 = AtomicI32::new(128);
/// An event told of a new shape, which may have an old one's handle.
static TOLD: AtomicBool = AtomicBool::new(false);

struct Watch {
    /// The consumers, each under its capture's number. The latest is served, and as it leaves the
    /// one before it again.
    sinks: Vec<(u64, Arc<dyn CursorSink>)>,
    /// The latest consumer has not been handed the image yet.
    unserved: bool,
    captures: usize,
    thread: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch {
    sinks: Vec::new(),
    unserved: false,
    captures: 0,
    thread: None,
});

/// Register `sink` for the capture `id`, or withdraw it with `None`.
pub(super) fn set_sink(id: u64, sink: Option<Arc<dyn CursorSink>>) {
    let mut watch = WATCH.lock().unwrap();
    watch.sinks.retain(|(owner, _)| *owner != id);
    watch.sinks.extend(sink.map(|sink| (id, sink)));
    watch.unserved = true;
}

/// Take the longest edge a consumer wants.
pub(super) fn set_size_cap(cap: i32) {
    SIZE_CAP.store(cap, Ordering::Relaxed);
}

/// Counts one capture until it drops: the pointer is watched while there is any.
pub(super) struct Watched(());

impl Watched {
    pub fn new() -> Self {
        let mut watch = WATCH.lock().unwrap();
        watch.captures += 1;
        if watch.thread.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            match thread::Builder::new()
                .name("pxf-cursor".into())
                .spawn(move || follow(&stopped))
            {
                Ok(handle) => watch.thread = Some((stop, handle)),
                Err(e) => eprintln!("[Windows] The pointer is not watched: {e}"),
            }
        }
        Self(())
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let mut watch = WATCH.lock().unwrap();
        watch.captures -= 1;
        if watch.captures > 0 {
            return;
        }
        let Some((stop, handle)) = watch.thread.take() else {
            return;
        };
        drop(watch);
        stop.store(true, Ordering::Relaxed);
        // A stop from inside the sink runs on the thread itself.
        if handle.thread().id() != thread::current().id() {
            join_within(handle, "Windows", "pointer");
        }
    }
}

/// Let every consumer go, ahead of the process's end.
pub(super) fn shutdown() {
    let mut watch = WATCH.lock().unwrap();
    watch.sinks.clear();
    if let Some((stop, _)) = &watch.thread {
        stop.store(true, Ordering::Relaxed);
    }
}

/// The accessibility event: the pointer's is told from a window's by its object.
unsafe extern "system" fn told(
    _: HWINEVENTHOOK,
    _: u32,
    _: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if object == OBJID_CURSOR.0 {
        TOLD.store(true, Ordering::Relaxed);
    }
}

/// Watch the pointer until `stop`.
fn follow(stop: &AtomicBool) {
    // SAFETY: the callback is a function of this program, called on this thread as it takes its
    // messages.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(told),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    let mut seen: Option<Shape> = None;
    let mut image: Option<CursorImage> = None;
    while !stop.load(Ordering::Relaxed) {
        let told = TOLD.swap(false, Ordering::Relaxed);
        let mut fresh = false;
        if let Some(shape) = Shape::now()
            && (told || seen != Some(shape))
        {
            // A shape that cannot be read is read again, the arrow standing in where there is no
            // earlier one.
            let cap = SIZE_CAP.load(Ordering::Relaxed);
            let read = shape.image(cap);
            seen = read.is_some().then_some(shape);
            let read = read.or_else(|| match &image {
                Some(_) => None,
                None => Shape::arrow().image(cap),
            });
            if read.is_some() && read != image {
                image = read;
                fresh = true;
            }
        }
        let sink = {
            let mut watch = WATCH.lock().unwrap();
            let unserved = image.is_some() && std::mem::take(&mut watch.unserved);
            (fresh || unserved)
                .then(|| watch.sinks.last().map(|(_, sink)| sink.clone()))
                .flatten()
        };
        if let (Some(sink), Some(image)) = (sink, &image)
            && !SHUTDOWN.load(Ordering::Relaxed)
        {
            sink.cursor(image.clone());
        }
        // SAFETY: the waits and the messages are this thread's own.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, LOOK_EVERY, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
    }
    if !hook.is_invalid() {
        // SAFETY: hooked on this thread above.
        let _ = unsafe { UnhookWinEvent(hook) };
    }
}

/// The shape the pointer has: none where a program hides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape(Option<HCURSOR>);

impl Shape {
    /// The system's arrow.
    fn arrow() -> Self {
        // SAFETY: a cursor of the system's, which is not released.
        Self(unsafe { LoadCursorW(None, IDC_ARROW) }.ok())
    }

    /// The pointer's shape now; `None` where the desktop does not say. On the desktop Windows keeps
    /// for itself, whose pictures come from another process (`secure`), it is the arrow: nothing
    /// here reads the shape there, and the one before the switch is of a desktop out of sight.
    fn now() -> Option<Self> {
        if secure().is_some() {
            return Some(Self::arrow());
        }
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the call fills the structure whose size it is told; the metric is a read.
        let mouse = unsafe {
            GetCursorInfo(&mut info).ok()?;
            GetSystemMetrics(SM_MOUSEPRESENT) != 0
        };
        // The system shows no pointer on a machine without a mouse, or after a touch, and still
        // has the shape the remote one is to have.
        let shown = info.flags.0 != 0 || !mouse;
        Some(Self(
            Some(info.hCursor).filter(|cursor| shown && !cursor.is_invalid()),
        ))
    }

    /// Its picture, no edge longer than `cap`; `None` where the shape is gone already.
    fn image(self, cap: i32) -> Option<CursorImage> {
        let Some(cursor) = self.0 else {
            return Some(CursorImage {
                kind: "hide",
                png: Vec::new(),
                hot_x: 0,
                hot_y: 0,
            });
        };
        let mut icon = ICONINFO::default();
        // SAFETY: the call makes two bitmaps, deleted below.
        unsafe { GetIconInfo(cursor.into(), &mut icon) }.ok()?;
        let read = shape_pixels(&icon);
        // SAFETY: as above; the color one is null for a black and white pointer.
        unsafe {
            let _ = DeleteObject(icon.hbmMask.into());
            let _ = DeleteObject(icon.hbmColor.into());
        }
        let (argb, size) = read?;
        let hot = (icon.xHotspot as i32, icon.yHotspot as i32);
        let (kind, png, hot_x, hot_y) = pointer::to_png(&argb, size, hot, cap);
        (kind != "error").then_some(CursorImage {
            kind,
            png,
            hot_x,
            hot_y,
        })
    }
}

/// The premultiplied ARGB of an icon's bitmaps, and its size.
fn shape_pixels(icon: &ICONINFO) -> Option<(Vec<u32>, (usize, usize))> {
    let (mask, width, mask_rows) = bitmap(icon.hbmMask)?;
    let set: Vec<bool> = mask.iter().map(|p| p[0] != 0).collect();
    if icon.hbmColor.is_invalid() {
        // The two masks lie in one bitmap, one below the other.
        let (and, xor) = set.split_at(width * (mask_rows / 2));
        return Some((pointer::from_masks(and, xor, width), (width, mask_rows / 2)));
    }
    let (color, width, height) = bitmap(icon.hbmColor)?;
    (set.len() >= width * height)
        .then(|| (pointer::from_color(&color, &set, width), (width, height)))
}

/// A bitmap's pixels as B,G,R,A rows from the top, and its width and height.
fn bitmap(handle: HBITMAP) -> Option<(Vec<[u8; 4]>, usize, usize)> {
    let mut about = BITMAP::default();
    // SAFETY: the call fills the structure whose size it is told.
    let told = unsafe {
        GetObjectW(
            handle.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut about).cast()),
        )
    };
    if told == 0 || about.bmWidth <= 0 || about.bmHeight <= 0 {
        return None;
    }
    let mut layout = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: about.bmWidth,
            biHeight: -about.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let (width, height) = (about.bmWidth as usize, about.bmHeight as usize);
    let mut pixels = vec![[0u8; 4]; width * height];
    // SAFETY: the rows span the buffer, and the bitmap is selected into no context.
    let rows = unsafe {
        let screen = GetDC(None);
        let rows = GetDIBits(
            screen,
            handle,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut layout,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        rows
    };
    (rows == about.bmHeight).then_some((pixels, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::IDC_IBEAM;

    /// The system's own arrow and text beam come out as pictures with a hotspot inside them.
    #[test]
    fn the_systems_pointers_have_pictures() {
        for name in [IDC_ARROW, IDC_IBEAM] {
            // SAFETY: the system's shared cursors, which are not released.
            let cursor = unsafe { LoadCursorW(None, name) }.unwrap();
            let image = Shape(Some(cursor)).image(128).expect("a picture");
            assert_eq!(image.kind, "png");
            let picture = image::load_from_memory(&image.png).unwrap().to_rgba8();
            assert!(picture.pixels().any(|p| p.0[3] == 255));
            assert!((0..picture.width() as i32).contains(&image.hot_x));
            assert!((0..picture.height() as i32).contains(&image.hot_y));
        }
        assert_eq!(Shape(None).image(128).unwrap().kind, "hide");
    }

    /// A consumer registered while a capture runs is handed the image at once, and the one before
    /// it is served again when it leaves.
    #[test]
    fn a_consumer_is_handed_the_image_as_it_registers() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let _watched = Watched::new();
        let (first, firsts) = channel();
        let (second, seconds) = channel();
        let wait = Duration::from_secs(5);
        set_sink(
            u64::MAX,
            Some(Arc::new(move |i: CursorImage| {
                let _ = first.send(i);
            })),
        );
        firsts.recv_timeout(wait).expect("the first is served");
        set_sink(
            u64::MAX - 1,
            Some(Arc::new(move |i: CursorImage| {
                let _ = second.send(i);
            })),
        );
        seconds.recv_timeout(wait).expect("the second is served");
        set_sink(u64::MAX - 1, None);
        firsts
            .recv_timeout(wait)
            .expect("the first is served again");
        set_sink(u64::MAX, None);
    }
}
