/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The media source the Camera Frame Server loads.
//!
//! COM makes an [`Activate`], on which the Frame Server sets what the server set on the camera, and
//! which then makes the [`Source`]: one stream of pictures ([`stream`]). Making it costs nothing
//! and reaches nobody, since Windows does so to learn the formats alone; only `Start` begins a
//! thread, which connects to the server.
//!
//! A panic would take the Frame Server down, and every camera of the machine with it, so nothing
//! here indexes, unwraps, or divides by what comes from outside.

/// Tell a debugger, or a program that listens for what others tell one, what became of a source. The
/// service has no log of ours, and its account may write none. A line names no pipe, no account,
/// and no link, and there are a few for each start of a camera, none for each picture.
macro_rules! trace {
    ($($what:tt)*) => {
        $crate::source::tell(format_args!($($what)*))
    };
}

mod activate;
mod media;
mod stream;

pub use activate::Activate;
pub use media::Source;

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::core::{GUID, HSTRING, Result};

use crate::picture::Size;
use crate::wire;

/// An object of Media Foundation, which any thread may call.
#[derive(Clone)]
struct Free<T>(T);

// SAFETY: this module puts nothing but Media Foundation's own event queues, attributes, descriptors,
// and tokens in it, which are free-threaded by their documentation.
unsafe impl<T> Send for Free<T> {}

/// [`trace`]'s end, never called with a lock held that a caller of the source waits for.
fn tell(what: fmt::Arguments) {
    // SAFETY: the call reads the text, which ends with a zero.
    unsafe { OutputDebugStringW(&HSTRING::from(format!("selkies-camera: {what}\n"))) };
}

/// What a call came to, for [`trace`].
fn end<T>(result: &Result<T>) -> String {
    match result {
        Ok(_) => "done".to_string(),
        Err(error) => format!("{:#010x}", error.code().0),
    }
}

/// `mutex`, whatever became of who held it last.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where the pictures come from: the paths of the server's pipes, the account that serves them, and
/// what the library of this camera says there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Server {
    pipes: Vec<String>,
    owner: String,
    hello: Vec<u8>,
}

/// What the server set on the camera.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    size: Size,
    /// `None` where the attributes name none that is believed: the camera is black.
    server: Option<Server>,
}

impl Settings {
    /// Read `attributes`, each believed only in the form [`wire`] gives it.
    fn read(attributes: &IMFAttributes) -> Settings {
        // SAFETY: the calls read a constant key each.
        let (version, size) = unsafe {
            (
                attributes.GetUINT32(&GUID::from_u128(wire::VERSION_KEY)),
                attributes.GetUINT64(&GUID::from_u128(wire::SIZE_KEY)),
            )
        };
        // Windows sets the link before it asks for the source. In a process that makes a camera the
        // class is made once without one, and reaches nobody.
        let server = || {
            let name = text(attributes, &GUID::from_u128(wire::PIPE_KEY))?;
            let pipes = (0..wire::PIPES).map(|number| wire::pipe_path(&name, number));
            let owner = text(attributes, &GUID::from_u128(wire::OWNER_KEY))?;
            Some(Server {
                pipes: pipes.collect::<Option<_>>()?,
                owner: wire::is_sid(&owner).then_some(owner)?,
                hello: wire::hello(&link(attributes)?)?,
            })
        };
        Settings {
            size: size.ok().and_then(wire::unpack).unwrap_or(Size::DEFAULT),
            server: server().filter(|_| version == Ok(wire::VERSION)),
        }
    }
}

/// The symbolic link Windows gave the camera of `attributes`.
pub(crate) fn link(attributes: &IMFAttributes) -> Option<String> {
    text(
        attributes,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    )
}

/// The text under `key`, up to the length of a link.
fn text(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut buffer = [0u16; wire::LINK + 1];
    let mut length = 0;
    // SAFETY: the call writes into the buffer, whose length it is told, and the length.
    unsafe {
        attributes
            .GetString(key, &mut buffer, Some(&mut length))
            .ok()?;
    }
    String::from_utf16(buffer.get(..length as usize)?).ok()
}

/// Write `value` where a caller asked for it.
///
/// # Safety
/// `out` is null or a place for a `T`.
unsafe fn hand<T>(out: *mut T, value: T) -> Result<()> {
    if out.is_null() {
        return Err(E_POINTER.into());
    }
    // SAFETY: the caller's.
    unsafe { out.write(value) };
    Ok(())
}
