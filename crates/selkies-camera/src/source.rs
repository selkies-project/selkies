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

mod activate;
mod media;
mod stream;

pub use activate::Activate;
pub use media::Source;

use std::sync::{Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::IMFAttributes;
use windows::core::{GUID, Result};

use crate::picture::Size;
use crate::wire;

/// An object of Media Foundation, which any thread may call.
#[derive(Clone)]
struct Free<T>(T);

// SAFETY: this module puts nothing but Media Foundation's own event queues, attributes, descriptors,
// and tokens in it, which are free-threaded by their documentation.
unsafe impl<T> Send for Free<T> {}

/// `mutex`, whatever became of who held it last.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where the pictures come from: the paths of the server's pipes, the account that serves them, and
/// what that asks to hear.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Server {
    pipes: Vec<String>,
    owner: String,
    secret: String,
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
        let server = || {
            let name = text(attributes, wire::PIPE_KEY)?;
            let pipes = (0..wire::PIPES).map(|number| wire::pipe_path(&name, number));
            let pipes = pipes.collect::<Option<_>>()?;
            let secret = text(attributes, wire::SECRET_KEY).filter(|s| wire::is_secret(s))?;
            let owner = text(attributes, wire::OWNER_KEY).filter(|owner| wire::is_sid(owner))?;
            Some(Server {
                pipes,
                owner,
                secret,
            })
        };
        Settings {
            size: size.ok().and_then(wire::unpack).unwrap_or(Size::DEFAULT),
            server: server().filter(|_| version == Ok(wire::VERSION)),
        }
    }
}

/// The text under `key`, up to the length of a SID.
fn text(attributes: &IMFAttributes, key: u128) -> Option<String> {
    let mut buffer = [0u16; 200];
    let mut length = 0;
    // SAFETY: the call writes into the buffer, whose length it is told, and the length.
    unsafe {
        attributes
            .GetString(&GUID::from_u128(key), &mut buffer, Some(&mut length))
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
