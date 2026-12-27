/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The contract between a system's screen capture and the encoders, the same on every system.
//!
//! A [`Capturer`] says when the screen changed, whether its source still stands ([`Lost`]), and
//! what its pictures are ([`Facts`]), and keeps the newest picture to read as often as it is
//! asked. A picture's pixels are a [`Payload`], one variant for each kind of memory a capture
//! hands out, which `FrameEncoder::encode` matches on: nothing is copied to fit a common
//! format, and a kind an encoder cannot read is an error of that one call.
//!
//! What a capture decides without asking its system sits beside the contract, so that every
//! system tests it: when a frame is due and when a lost source is opened again (`cadence`), which
//! adapter captures and which encodes (`adapters`), which monitor is shown (`follow`) and at what
//! size (`fit`), how an HDR picture is shown at 8 bits (`tone`), how a duplicated desktop becomes
//! the picture its user sees (`duplicate`), and the pointer's own picture (`pointer`).

use std::time::Duration;

use crate::geometry::{Physical, Rectangle};

pub mod adapters;
pub mod cadence;
pub mod duplicate;
pub mod fit;
pub mod follow;
pub mod pointer;
pub mod tone;

/// The pixels of one picture, where its capture has them.
#[derive(Clone, Copy)]
pub enum Payload<'a> {
    /// Packed rows of `stride` bytes in memory the CPU reads, B,G,R,A or, with `rgba`, R,G,B,A.
    Rows {
        data: &'a [u8],
        stride: usize,
        rgba: bool,
    },
    /// A buffer of the GPU's, described for import.
    #[cfg(target_os = "linux")]
    Dmabuf(&'a smithay::backend::allocator::dmabuf::Dmabuf),
    /// A texture on the Direct3D 11 device the encoder's session was opened on.
    #[cfg(windows)]
    Texture(&'a ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D),
}

impl<'a> Payload<'a> {
    /// B,G,R,A rows.
    pub fn bgra(data: &'a [u8], stride: usize) -> Self {
        Payload::Rows {
            data,
            stride,
            rgba: false,
        }
    }

    /// The rows and their stride, both empty for a picture the CPU does not read.
    pub fn rows(self) -> (&'a [u8], usize) {
        match self {
            Payload::Rows { data, stride, .. } => (data, stride),
            #[cfg(any(target_os = "linux", windows))]
            _ => (&[], 0),
        }
    }
}

/// Where a picture differs from the last one coded.
#[derive(Clone, Copy, Debug)]
pub enum Changed<'a> {
    /// Nowhere: the screen stands still.
    Nothing,
    /// The capture knows that it changed and not where.
    Somewhere,
    /// In these rectangles, in the picture's pixels.
    At(&'a [Rectangle<i32, Physical>]),
}

/// The newest picture a capture holds.
#[derive(Clone, Copy)]
pub struct Picture<'a> {
    pub payload: Payload<'a>,
    pub changed: Changed<'a>,
    /// When the screen showed it, on the crate's clock (`clock`).
    pub captured_ns: i64,
}

/// Where the pictures since the last one coded changed, gathered until the next is.
#[derive(Debug, Default)]
pub struct Area {
    rects: Vec<Rectangle<i32, Physical>>,
    unknown: bool,
}

impl Area {
    /// Rectangles past which a picture's changes are not told apart.
    const MOST: usize = 256;

    /// A `width` x `height` rectangle at `x`, `y` changed.
    pub fn add(&mut self, x: i32, y: i32, width: i32, height: i32) {
        if width <= 0 || height <= 0 || self.unknown {
            return;
        }
        if self.rects.len() == Self::MOST {
            self.add_unknown();
            return;
        }
        self.rects
            .push(Rectangle::new((x, y).into(), (width, height).into()));
    }

    /// Something changed, and nothing says where.
    pub fn add_unknown(&mut self) {
        self.unknown = true;
        self.rects.clear();
    }

    pub fn changed(&self) -> Changed<'_> {
        if self.unknown {
            Changed::Somewhere
        } else if self.rects.is_empty() {
            Changed::Nothing
        } else {
            Changed::At(&self.rects)
        }
    }

    /// The picture was coded.
    pub fn clear(&mut self) {
        self.rects.clear();
        self.unknown = false;
    }
}

/// What a capture's pictures are.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// The capture's name, for the report.
    pub path: &'static str,
    pub width: u32,
    pub height: u32,
    /// The luminance the desktop shows SDR white at, where its pictures are linear scRGB floats
    /// (`tone`), as a multiple of scRGB's 80 nits; `None` for 8-bit sRGB.
    pub hdr_white: Option<f32>,
}

/// Why a capture has no more pictures to give until it is opened again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    /// The device is gone with it, and with the device everything made on it.
    pub device: bool,
    pub reason: String,
}

impl Lost {
    /// The source alone went: another opens on the same device.
    pub fn source(reason: impl Into<String>) -> Self {
        Self {
            device: false,
            reason: reason.into(),
        }
    }
}

/// One capture of one screen.
pub trait Capturer {
    fn facts(&self) -> &Facts;

    /// Wait up to `wait` for the screen to change and take what it shows as the newest picture;
    /// false where nothing changed.
    ///
    /// # Errors
    /// The source is gone and stays so.
    fn poll(&mut self, wait: Duration) -> Result<bool, Lost>;

    /// The newest picture, which lies where it is until the next [`Self::poll`]; `None` before
    /// the first.
    fn picture(&self) -> Option<Picture<'_>>;

    /// The newest picture was coded: what changes from now on differs from it.
    fn coded(&mut self);

    /// Have the pointer in the picture or not, from the next picture on.
    fn show_cursor(&mut self, shown: bool);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The areas of the pictures between two coded ones add up, and one whose place is unknown,
    /// or too many to tell apart, stands for the whole.
    #[test]
    fn changes_add_up_until_a_picture_is_coded() {
        let mut area = Area::default();
        assert!(matches!(area.changed(), Changed::Nothing));
        area.add(1, 2, 3, 4);
        area.add(5, 6, 0, 4);
        area.add(5, 6, 7, 8);
        assert!(matches!(area.changed(), Changed::At(r) if r.len() == 2 && r[1].loc.x == 5));
        area.add_unknown();
        area.add(1, 2, 3, 4);
        assert!(matches!(area.changed(), Changed::Somewhere));
        area.clear();
        assert!(matches!(area.changed(), Changed::Nothing));
        for _ in 0..=Area::MOST {
            area.add(0, 0, 1, 1);
        }
        assert!(matches!(area.changed(), Changed::Somewhere));
    }
}
