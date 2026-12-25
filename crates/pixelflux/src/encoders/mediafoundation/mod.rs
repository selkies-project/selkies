/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The hardware encoders of Windows' Media Foundation, which every vendor's driver brings: H.264,
//! H.265, and AV1 on AMD, Intel, and Qualcomm adapters, and on an NVIDIA one whose NVENC cannot be
//! reached.
//!
//! The encoder runs on the capture's own Direct3D 11 device. The captured texture is drawn to NV12
//! by the adapter's video processor (`nv12`) and read there by the encode engine (`transform`): no
//! pixel passes through memory. Host frames, which an adapter gets that captures nothing, are
//! uploaded into a texture and go the same way.
//!
//! One picture is in the encoder at a time and [`MediaFoundationEncoder::encode`] returns its unit.
//! Whether an encoder works so is not something it can be asked, so each session codes a blank
//! picture twice before it is handed out: one that holds a picture back until the next, or that
//! codes no key frame when asked, is refused there, and the caller's ladder goes on to software.
//! One that stops answering later fails the session, never the capture.
//!
//! The encoder keeps its own references and says nothing of them, so a picture a client lost is
//! answered with a key frame.

mod headers;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod nv12;
mod rate;
#[cfg(windows)]
mod session;
#[cfg(all(windows, test))]
mod stand_in;
#[cfg(windows)]
mod transform;

#[cfg(windows)]
pub use session::MediaFoundationEncoder;
#[cfg(windows)]
pub(crate) use session::{offered, probe_codecs};
