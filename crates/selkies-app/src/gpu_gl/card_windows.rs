/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A picture of Windows' decoder as a texture of OpenGL's, without leaving the graphics card.
//!
//! The card's own video processor turns the decoder's texture into one of red, green, and blue,
//! which the driver lends to OpenGL (`WGL_NV_DX_interop2`, in the drivers of NVIDIA, AMD, and
//! Intel). Where the driver has no such thing, or OpenGL runs on another card than the decoder, the
//! picture goes through memory instead.

use std::ffi::{CStr, c_void};
use std::mem::ManuallyDrop;

use glow::HasContext;
use selkies_client_core::decode::color::Colors;
use selkies_client_core::decode::hardware::windows::{Card, CardPicture};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::core::{BOOL, Interface};

use super::video::Target;

type Handle = *mut c_void;

type Open = unsafe extern "system" fn(*mut c_void) -> Handle;
type Close = unsafe extern "system" fn(Handle) -> BOOL;
type Register = unsafe extern "system" fn(Handle, *mut c_void, u32, u32, u32) -> Handle;
type Unregister = unsafe extern "system" fn(Handle, Handle) -> BOOL;
type Lock = unsafe extern "system" fn(Handle, i32, *mut Handle) -> BOOL;

/// The driver's functions that lend a texture of Direct3D's to OpenGL.
struct Lending {
    open: Open,
    close: Close,
    register: Register,
    unregister: Unregister,
    lock: Lock,
    unlock: Lock,
}

/// `WGL_ACCESS_READ_ONLY_NV`
const READ_ONLY: u32 = 0;

impl Lending {
    fn load(find: &dyn Fn(&CStr) -> *const c_void) -> Option<Self> {
        macro_rules! function {
            ($name:literal, $kind:ty) => {{
                let found = find($name);
                if found.is_null() {
                    return None;
                }
                // SAFETY: the field it is kept in is of the signature the extension declares.
                unsafe { std::mem::transmute::<*const c_void, $kind>(found) }
            }};
        }
        Some(Self {
            open: function!(c"wglDXOpenDeviceNV", Open),
            close: function!(c"wglDXCloseDeviceNV", Close),
            register: function!(c"wglDXRegisterObjectNV", Register),
            unregister: function!(c"wglDXUnregisterObjectNV", Unregister),
            lock: function!(c"wglDXLockObjectsNV", Lock),
            unlock: function!(c"wglDXUnlockObjectsNV", Lock),
        })
    }
}

/// How pictures of one size get from a decoder's device to OpenGL.
struct Way {
    card: std::sync::Arc<Card>,
    /// The size of the decoder's texture, which is larger than the picture.
    coded: (u32, u32),
    size: (u32, u32),
    colors: Option<Colors>,
    context: ID3D11VideoContext,
    device: ID3D11VideoDevice,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    view: ID3D11VideoProcessorOutputView,
    _drawn: ID3D11Texture2D,
    lender: Handle,
    lent: Handle,
    texture: glow::Texture,
    framebuffer: glow::Framebuffer,
}

/// Takes pictures of Windows' decoder to OpenGL.
pub(super) struct Cards {
    lending: Option<Lending>,
    way: Option<Way>,
}

fn words(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |err| format!("{what}: {err}")
}

impl Cards {
    pub(super) fn new(find: &dyn Fn(&CStr) -> *const c_void) -> Self {
        Self {
            lending: Lending::load(find),
            way: None,
        }
    }

    /// Draws a picture into the target.
    ///
    /// # Errors
    ///
    /// Says why the driver does not bring it there; it is then to go through memory.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn draw(
        &mut self,
        gl: &glow::Context,
        picture: &CardPicture,
        colors: Colors,
        target: &Target,
    ) -> Result<(), String> {
        let mut shape = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the call writes the description.
        unsafe { picture.texture.GetDesc(&raw mut shape) };
        let coded = (shape.Width, shape.Height);
        let fits = |way: &Way| {
            std::sync::Arc::ptr_eq(&way.card, &picture.card)
                && way.coded == coded
                && way.size == picture.size
        };
        if !self.way.as_ref().is_some_and(fits) {
            // SAFETY: the caller has the context current.
            unsafe {
                self.leave(gl);
                let lending = self.lending.as_ref();
                let lending = lending.ok_or("the driver lends no texture to OpenGL")?;
                self.way = Some(Way::open(gl, lending, picture, coded)?);
            }
        }
        let (Some(lending), Some(way)) = (&self.lending, &mut self.way) else {
            return Err("no way to OpenGL".to_owned());
        };
        way.convert(picture, colors)?;
        let (width, height) = (picture.size.0 as i32, picture.size.1 as i32);
        // SAFETY: the texture is lent between the two calls alone, and the caller has the context
        // current.
        unsafe {
            if !(lending.lock)(way.lender, 1, &raw mut way.lent).as_bool() {
                return Err("the driver does not lend the picture".to_owned());
            }
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(way.framebuffer));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(target.framebuffer));
            gl.disable(glow::SCISSOR_TEST);
            gl.blit_framebuffer(
                0,
                0,
                width,
                height,
                0,
                0,
                width,
                height,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            let _ = (lending.unlock)(way.lender, 1, &raw mut way.lent);
        }
        Ok(())
    }

    /// Lets go of what the last size of picture took.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn leave(&mut self, gl: &glow::Context) {
        let (Some(lending), Some(way)) = (&self.lending, self.way.take()) else {
            return;
        };
        // SAFETY: each is let go of once, the texture before its lender.
        unsafe {
            let _ = (lending.unregister)(way.lender, way.lent);
            let _ = (lending.close)(way.lender);
            gl.delete_framebuffer(way.framebuffer);
            gl.delete_texture(way.texture);
        }
    }
}

impl Way {
    unsafe fn open(
        gl: &glow::Context,
        lending: &Lending,
        picture: &CardPicture,
        coded: (u32, u32),
    ) -> Result<Self, String> {
        let card = &picture.card;
        let (width, height) = picture.size;
        let each_second = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: each_second,
            InputWidth: coded.0,
            InputHeight: coded.1,
            OutputFrameRate: each_second,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let drawn = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let whole = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let odd = words("the card's video processor");
        // SAFETY: the calls make objects from descriptions that outlive them, and set a processor
        // nothing else uses.
        let (context, device, kinds, processor, view, target) = unsafe {
            let device: ID3D11VideoDevice = card.device.cast().map_err(&odd)?;
            let context: ID3D11VideoContext = card.context.cast().map_err(&odd)?;
            let kinds = device
                .CreateVideoProcessorEnumerator(&raw const content)
                .map_err(&odd)?;
            let processor = device.CreateVideoProcessor(&kinds, 0).map_err(&odd)?;
            let mut target = None;
            card.device
                .CreateTexture2D(&raw const drawn, None, Some(&raw mut target))
                .map_err(&odd)?;
            let target = target.ok_or("no texture to draw to")?;
            let mut view = None;
            device
                .CreateVideoProcessorOutputView(
                    &target,
                    &kinds,
                    &raw const whole,
                    Some(&raw mut view),
                )
                .map_err(&odd)?;
            let view = view.ok_or("no view to draw to")?;
            let part = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Else a driver improves the picture as it would a film.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&raw const part));
            (context, device, kinds, processor, view, target)
        };
        // SAFETY: the caller has the context current, and what is made is deleted where a later
        // step fails.
        unsafe {
            let texture = gl.create_texture()?;
            let lender = (lending.open)(card.device.as_raw());
            if lender.is_null() {
                gl.delete_texture(texture);
                return Err("OpenGL does not run on the decoder's card".to_owned());
            }
            let name = texture.0.get();
            let lent =
                (lending.register)(lender, target.as_raw(), name, glow::TEXTURE_2D, READ_ONLY);
            if lent.is_null() {
                let _ = (lending.close)(lender);
                gl.delete_texture(texture);
                return Err("the driver does not lend this texture".to_owned());
            }
            let framebuffer = gl.create_framebuffer()?;
            let mut way = Self {
                card: std::sync::Arc::clone(card),
                coded,
                size: picture.size,
                colors: None,
                context,
                device,
                kinds,
                processor,
                view,
                _drawn: target,
                lender,
                lent,
                texture,
                framebuffer,
            };
            let _ = (lending.lock)(lender, 1, &raw mut way.lent);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            let _ = (lending.unlock)(lender, 1, &raw mut way.lent);
            Ok(way)
        }
    }

    /// Says what the samples stand for.
    fn set_colors(&mut self, colors: Colors) {
        if self.colors == Some(colors) {
            return;
        }
        self.colors = Some(colors);
        let space = match (colors.full_range, colors.bt601) {
            (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            (true, false) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
            (false, true) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
            (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        };
        // The older interface's word: the matrix in one bit, and the range in the two from the
        // fifth on.
        let range = if colors.full_range { 2 } else { 1 };
        let samples = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: u32::from(!colors.bt601) << 2 | range << 4,
        };
        let shown = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        // SAFETY: settings of a processor nothing else uses.
        unsafe {
            if let Ok(newer) = self.context.cast::<ID3D11VideoContext1>() {
                let to = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
                newer.VideoProcessorSetStreamColorSpace1(&self.processor, 0, space);
                newer.VideoProcessorSetOutputColorSpace1(&self.processor, to);
            } else {
                let (context, processor) = (&self.context, &self.processor);
                context.VideoProcessorSetStreamColorSpace(processor, 0, &raw const samples);
                context.VideoProcessorSetOutputColorSpace(processor, &raw const shown);
            }
        }
    }

    /// Draws a picture into the texture that is lent.
    fn convert(&mut self, picture: &CardPicture, colors: Colors) -> Result<(), String> {
        self.set_colors(colors);
        let layer = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: picture.layer,
                },
            },
        };
        let mut view = None;
        // SAFETY: the views are of this processor's kind and live past the call that draws, and
        // the one the stream holds is let go of once.
        let done = unsafe {
            self.device
                .CreateVideoProcessorInputView(
                    &picture.texture,
                    &self.kinds,
                    &raw const layer,
                    Some(&raw mut view),
                )
                .map_err(words("the video processor does not read the picture"))?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            };
            let streams = std::slice::from_ref(&stream);
            let done = self
                .context
                .VideoProcessorBlt(&self.processor, &self.view, 0, streams);
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done
        };
        done.map_err(words("the video processor does not draw the picture"))
    }
}
