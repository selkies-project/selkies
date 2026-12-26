/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Decoding by what the system has for it, on the graphics card or on the processor.
//!
//! A system without a decoder here leaves the stream to FFmpeg's and the built-in ones
//! ([`super::ffmpeg_dl`], [`super::software`]).

#[cfg(target_os = "android")]
pub mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;
#[cfg(target_os = "linux")]
pub mod nvidia;
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android", test))]
mod packed;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "android")]
pub use android::CardPicture;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use apple::CardPicture;
#[cfg(windows)]
pub use windows::CardPicture;

#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use parking_lot::Mutex;

use crate::decode::VideoDecoder;
#[cfg(target_os = "linux")]
use crate::decode::ffmpeg_dl::vaapi;
use crate::decode::format::KeyFrame;
#[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "android")))]
use crate::decode::frame::HeldPlanes;
#[cfg(not(windows))]
use crate::types::ClientCoreError;
use crate::types::Result;

/// A way the system has to its graphics cards' decoders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// The one way there is, where there is one.
    Only,
    Vaapi,
    Nvidia,
}

/// The card the program draws with, whose decoder's pictures need no way through memory.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drawing {
    /// Whether it is NVIDIA's, once that is known.
    pub nvidia: Option<bool>,
    /// Its file, such as `/dev/dri/renderD128`.
    pub node: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
static DRAWING: Mutex<Drawing> = Mutex::new(Drawing {
    nvidia: None,
    node: None,
});

/// Says which card draws, so that a stream that begins later is decoded there.
#[cfg(target_os = "linux")]
pub fn draws(card: Drawing) {
    *DRAWING.lock() = card;
}

/// The ways to the cards' decoders, the best for the card that draws first.
#[must_use]
pub fn ways() -> &'static [Way] {
    #[cfg(target_os = "linux")]
    {
        if DRAWING.lock().nvidia.unwrap_or(true) {
            &[Way::Nvidia, Way::Vaapi]
        } else {
            &[Way::Vaapi, Way::Nvidia]
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        &[Way::Only]
    }
}

/// A picture on the graphics card, held as long as this is.
#[cfg(target_os = "linux")]
pub enum CardPicture {
    Nvidia(nvidia::Surface),
    Vaapi(vaapi::Surface),
}

/// A picture on the graphics card, held as long as this is.
#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
)))]
pub enum CardPicture {}

#[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "android")))]
impl CardPicture {
    /// Brings the picture into memory, for who does not draw with the card.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the driver does not hand it out.
    pub fn read_back(&self) -> Result<Box<dyn HeldPlanes + '_>> {
        match *self {
            #[cfg(target_os = "linux")]
            Self::Nvidia(ref surface) => Ok(Box::new(surface.read_back()?)),
            #[cfg(target_os = "linux")]
            Self::Vaapi(ref surface) => Ok(Box::new(surface.read_back()?)),
        }
    }
}

/// Opens a graphics card's decoder for the stream `key` begins.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] where the system, the card, or its driver has none for
/// the stream's format and size.
pub fn open(way: Way, key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
    match way {
        #[cfg(windows)]
        Way::Only => windows::open(key, true),
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Way::Only => apple::open(key),
        #[cfg(target_os = "android")]
        Way::Only => android::open(key),
        #[cfg(target_os = "linux")]
        Way::Vaapi => vaapi::open(key, DRAWING.lock().clone().node.as_deref()),
        #[cfg(target_os = "linux")]
        Way::Nvidia => nvidia::open(key),
        #[cfg(not(windows))]
        _ => Err(ClientCoreError::Unsupported(format!(
            "no graphics card decodes {} here",
            key.format
        ))),
        #[cfg(windows)]
        Way::Vaapi | Way::Nvidia => windows::open(key, true),
    }
}

/// Opens the decoder the system has for the processor.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] where it has none for the stream's format.
pub fn open_on_processor(key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
    #[cfg(windows)]
    {
        windows::open(key, false)
    }
    #[cfg(not(windows))]
    {
        Err(ClientCoreError::Unsupported(format!(
            "this system has no decoder of its own for {}",
            key.format
        )))
    }
}
