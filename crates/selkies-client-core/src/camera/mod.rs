/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A camera's pictures on their way to the session: what a camera hands over ([`RawPicture`]), the
//! one form it is brought into ([`I420Picture`]), and the frames that are sent
//! ([`CameraEncoder`], [`Coded`]).
//!
//! The server gives the desktop's programs a camera of limited-range BT.601 samples, and hands on
//! the samples it decodes without looking at the matrix they were made with. So whatever the camera
//! says of its own is brought to BT.601 here, where it is still known.

mod encoder;
mod picture;

pub use crate::room::START as START_BITRATE;
pub use encoder::{CameraEncoder, Coded, DEFAULT_BITRATE};
pub use picture::{I420Picture, MAX_LONG_SIDE, MAX_SHORT_SIDE, Matrix, RawFormat, RawPicture};
