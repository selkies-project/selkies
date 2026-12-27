/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The newest picture of a camera that calls with each: it is put into a [`Latest`], over the one
//! nobody took, and whoever reads the camera waits there.

use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use selkies_client_core::camera::{Matrix, RawFormat, RawPicture};

use super::CameraError;

/// The most bytes a picture is copied with: the largest that is sent, at four bytes a pixel.
#[cfg(not(target_os = "android"))]
pub const MOST_BYTES: usize = selkies_client_core::camera::MAX_LONG_SIDE as usize
    * selkies_client_core::camera::MAX_SHORT_SIDE as usize
    * 4;

/// A picture that has left the camera's memory.
#[derive(Debug)]
pub struct Taken {
    pub format: RawFormat,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub matrix: Matrix,
    pub full_range: bool,
    pub data: Vec<u8>,
}

impl Taken {
    /// The picture as the encoder takes it.
    pub fn raw(&self) -> RawPicture<'_> {
        RawPicture {
            format: self.format,
            width: self.width,
            height: self.height,
            stride: self.stride,
            matrix: self.matrix,
            full_range: self.full_range,
            data: &self.data,
        }
    }
}

#[derive(Default)]
struct State {
    picture: Option<Taken>,
    ended: Option<CameraError>,
    /// The memory of a picture that was read, for the next.
    spare: Vec<u8>,
}

/// Where a camera leaves its newest picture.
#[derive(Default)]
pub struct Latest {
    state: Mutex<State>,
    came: Condvar,
}

impl Latest {
    /// Memory for a picture's samples.
    pub fn spare(&self) -> Vec<u8> {
        let mut state = self.state.lock();
        let unread = state.picture.take().map(|picture| picture.data);
        unread.unwrap_or_else(|| std::mem::take(&mut state.spare))
    }

    /// Leaves a picture.
    pub fn put(&self, picture: Taken) {
        self.state.lock().picture = Some(picture);
        self.came.notify_one();
    }

    /// Says that no more will come.
    #[cfg(any(windows, target_os = "android"))]
    pub fn end(&self, why: CameraError) {
        self.state.lock().ended.get_or_insert(why);
        self.came.notify_one();
    }

    /// Takes the newest picture, which is waited for up to `wait`; `read` is one that was taken
    /// before, whose memory is used again.
    pub fn take(&self, read: Option<Taken>, wait: Duration) -> Result<Option<Taken>, CameraError> {
        let mut state = self.state.lock();
        if let Some(read) = read {
            state.spare = read.data;
        }
        if state.picture.is_none() && state.ended.is_none() {
            self.came.wait_for(&mut state, wait);
        }
        match (state.picture.take(), &state.ended) {
            (Some(picture), _) => Ok(Some(picture)),
            (None, Some(why)) => Err(why.clone()),
            (None, None) => Ok(None),
        }
    }
}
