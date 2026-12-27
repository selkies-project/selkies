/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Draws a window with the processor, where no graphics card does.
//!
//! The interface comes drawn already ([`Sheet`]); the stream's picture, the still one over it, the
//! pointer and the bar at the top edge are put together here.

use std::num::NonZeroU32;
use std::sync::Arc;

use selkies_client_core::decode::StillOverlayCompositor;
use selkies_ui::batch::UiFrame;
use winit::window::Window;

use crate::canvas::Draws;
use crate::chrome::{RgbaImageRef, composite_frame};
use crate::front::draw_over;
use crate::gpu::{PresentFrame, Sheet, StillSource, VideoSource};
#[cfg(target_os = "linux")]
use crate::screen_x11::Screen;

#[cfg(target_os = "linux")]
mod x11;

/// Draws a window's frames into memory the system shows.
pub struct Processor {
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    /// The still picture that is shown.
    still: Option<Arc<StillOverlayCompositor>>,
    scratch: Vec<u8>,
    #[cfg(target_os = "linux")]
    wire: Option<x11::Wire>,
    #[cfg(target_os = "linux")]
    screen: Option<Screen>,
    /// Whether the frame is to come with the screen's turn.
    #[cfg(target_os = "linux")]
    whole: bool,
    /// Declared last, as the others use what it holds.
    window: Arc<Window>,
}

impl Processor {
    /// Meets the system's memory for `window`.
    ///
    /// # Errors
    /// Why the system has none.
    pub fn new(window: &Arc<Window>) -> Result<Self, String> {
        let said = |err: softbuffer::SoftBufferError| err.to_string();
        let context = softbuffer::Context::new(Arc::clone(window)).map_err(said)?;
        let surface = softbuffer::Surface::new(&context, Arc::clone(window)).map_err(said)?;
        Ok(Self {
            surface,
            still: None,
            scratch: Vec::new(),
            #[cfg(target_os = "linux")]
            wire: x11::Wire::of(window),
            #[cfg(target_os = "linux")]
            screen: None,
            #[cfg(target_os = "linux")]
            whole: false,
            window: Arc::clone(window),
        })
    }
}

// SAFETY: a surface may be used from any thread, which its type says. The window is asked its size and
// told of a frame only where that needs no other thread.
unsafe impl Draws for Processor {
    fn size(&self) -> Option<(u32, u32)> {
        crate::surface::known_size(&self.window)
    }

    fn take_textures(&mut self, _: &UiFrame) -> Result<(), String> {
        Ok(())
    }

    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        let (width, height) = (frame.fb_width, frame.fb_height);
        let Some((across, down)) = NonZeroU32::new(width).zip(NonZeroU32::new(height)) else {
            return Ok(());
        };
        match frame.still_overlay {
            Some(StillSource::New(still)) => self.still = Some(Arc::clone(still)),
            Some(StillSource::Kept) => {}
            None => self.still = None,
        }
        let said = |err: softbuffer::SoftBufferError| err.to_string();
        self.surface.resize(across, down).map_err(said)?;
        let mut buffer = self.surface.buffer_mut().map_err(said)?;
        let video = frame.video.map(|video| match video {
            VideoSource::Frame(picture) => RgbaImageRef {
                pixels: picture.pixels(),
                width: picture.width,
                height: picture.height,
            },
            VideoSource::Preview(small) => small,
        });
        composite_frame(
            video,
            self.still.as_deref(),
            frame.sheet.map(|sheet| RgbaImageRef {
                pixels: &sheet.interface.pixels,
                width: sheet.interface.width,
                height: sheet.interface.height,
            }),
            frame.chrome_rgba,
            width,
            height,
            &mut buffer,
            &mut self.scratch,
        );
        if let Some(Sheet {
            pointer: Some((image, place)),
            ..
        }) = frame.sheet
        {
            let scale = width as f32 / frame.logical_width.max(1) as f32;
            draw_over(
                &mut buffer,
                width as usize,
                image,
                place.map(|part| part * scale),
            );
        }
        // The main thread answers for a window there, and may be waiting for this one.
        if !cfg!(any(target_os = "macos", target_os = "ios")) {
            self.window.pre_present_notify();
        }
        #[cfg(target_os = "linux")]
        if let Some(screen) = self.screen.as_mut().filter(|_| self.whole) {
            screen.sleep_until();
        }
        buffer.present().map_err(said)?;
        #[cfg(target_os = "linux")]
        if let Some(wire) = &self.wire {
            wire.send()?;
        }
        Ok(())
    }

    fn finish(&mut self) {}

    #[cfg(target_os = "linux")]
    fn keep_whole(&mut self) {
        self.screen = Screen::of(&self.window);
    }

    #[cfg(target_os = "linux")]
    fn await_turn(&mut self, due: crate::canvas::Due) {
        // A frame takes longer than a turn to put together. It is handed over at one.
        self.whole = !due.at_once && self.screen.as_mut().is_some_and(Screen::is_bare);
    }

    fn leave_thread(&self) {}
}
