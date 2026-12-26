/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A picture of the graphics card's decoder as textures of OpenGL's, without leaving the card.
//!
//! NVIDIA's driver copies the planes into textures it is lent. The planes of a surface of VA-API's
//! become textures themselves, by the descriptors of their memory, for which OpenGL has to run on
//! EGL. Where OpenGL runs on another card than the decoder, that fails, and the picture goes
//! through memory.

use std::ffi::{CStr, c_void};
use std::path::PathBuf;

use glow::HasContext;
use selkies_client_core::decode::color::{Depth, PlaneLayout, Planes};
use selkies_client_core::decode::ffmpeg_dl::vaapi;
use selkies_client_core::decode::hardware::{self, CardPicture, Drawing, nvidia};

use super::create_linear_rgba_texture;
use super::video::Find;

/// Textures of the size and layout of a stream's planes, lent to the decoder's driver.
struct Lent {
    size: (u32, u32),
    layout: PlaneLayout,
    planes: [glow::Texture; 3],
    textures: nvidia::Textures,
}

type Image = *mut c_void;
type CreateImage = unsafe extern "system" fn(Image, Image, u32, *mut c_void, *const i32) -> Image;
type DestroyImage = unsafe extern "system" fn(Image, Image) -> u32;
type LastError = unsafe extern "system" fn() -> u32;
type TargetTexture = unsafe extern "system" fn(u32, Image);
type QueryDisplay = unsafe extern "system" fn(Image, i32, *mut isize) -> u32;
type QueryDevice = unsafe extern "system" fn(*mut c_void, i32) -> *const std::ffi::c_char;

const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_NONE: i32 = 0x3038;
const EGL_LINUX_DMA_BUF: u32 = 0x3270;
const EGL_FORMAT: i32 = 0x3271;
const EGL_DESCRIPTOR: i32 = 0x3272;
const EGL_OFFSET: i32 = 0x3273;
const EGL_PITCH: i32 = 0x3274;
const EGL_MODIFIER_LOW: i32 = 0x3443;
const EGL_MODIFIER_HIGH: i32 = 0x3444;
const EGL_DEVICE: i32 = 0x322c;
const EGL_RENDER_NODE: i32 = 0x3377;

/// What EGL makes textures from memory with.
struct Egl {
    display: Image,
    create: CreateImage,
    destroy: DestroyImage,
    target: TargetTexture,
    last_error: LastError,
    planes: Option<[glow::Texture; 2]>,
}

/// Finds a function of the driver's and says of what kind it is.
macro_rules! function {
    ($find:expr, $name:literal, $kind:ty) => {{
        let found = $find($name);
        // SAFETY: a function of this name is of the signature its extension declares.
        (!found.is_null()).then(|| unsafe { std::mem::transmute::<*const c_void, $kind>(found) })
    }};
}

impl Egl {
    fn load(display: Image, find: Find<'_>) -> Option<Self> {
        Some(Self {
            display,
            create: function!(find, c"eglCreateImageKHR", CreateImage)?,
            destroy: function!(find, c"eglDestroyImageKHR", DestroyImage)?,
            target: function!(find, c"glEGLImageTargetTexture2DOES", TargetTexture)?,
            last_error: function!(find, c"eglGetError", LastError)?,
            planes: None,
        })
    }

    /// A plane's memory as an image of EGL's, or null where the card does not take it.
    fn image(&self, layer: &vaapi::Layer, format: u32) -> Image {
        let mut words = vec![
            EGL_WIDTH,
            layer.size.0 as i32,
            EGL_HEIGHT,
            layer.size.1 as i32,
            EGL_FORMAT,
            format as i32,
            EGL_DESCRIPTOR,
            layer.descriptor,
            EGL_OFFSET,
            layer.offset as i32,
            EGL_PITCH,
            layer.pitch as i32,
        ];
        if let Some(modifier) = layer.modifier {
            words.extend([EGL_MODIFIER_LOW, modifier as i32]);
            words.extend([EGL_MODIFIER_HIGH, (modifier >> 32) as i32]);
        }
        words.push(EGL_NONE);
        let nothing = std::ptr::null_mut();
        // SAFETY: the list ends as it is to, and the display is the context's.
        unsafe {
            (self.create)(
                self.display,
                nothing,
                EGL_LINUX_DMA_BUF,
                nothing,
                words.as_ptr(),
            )
        }
    }

    /// Makes textures of a surface's planes.
    unsafe fn bring(
        &mut self,
        gl: &glow::Context,
        surface: &vaapi::Surface,
    ) -> Result<[glow::Texture; 3], String> {
        // SAFETY: the caller has the context current. An image is let go of once its texture has
        // it, and the memory it is of is the picture's, which the caller holds.
        unsafe {
            let planes = match self.planes {
                Some(planes) => planes,
                None => [
                    create_linear_rgba_texture(gl)?,
                    create_linear_rgba_texture(gl)?,
                ],
            };
            self.planes = Some(planes);
            for (plane, layer) in planes.into_iter().zip(surface.layers()) {
                let mut image = self.image(layer, layer.format);
                if image.is_null() {
                    image = self.image(layer, other_order(layer.format));
                }
                if image.is_null() {
                    let answer = (self.last_error)();
                    log::debug!(target: "decode", "not taken with {answer:#x}: {layer:x?}");
                    return Err("the card that draws does not take the decoder's memory".into());
                }
                while gl.get_error() != glow::NO_ERROR {}
                gl.bind_texture(glow::TEXTURE_2D, Some(plane));
                (self.target)(glow::TEXTURE_2D, image);
                let answer = gl.get_error();
                (self.destroy)(self.display, image);
                gl.bind_texture(glow::TEXTURE_2D, None);
                if answer != glow::NO_ERROR {
                    return Err(format!("the decoder's memory is no texture: {answer:#x}"));
                }
            }
            Ok([planes[0], planes[1], planes[1]])
        }
    }
}

/// The format of two channels with them the other way around, which some drivers call the same
/// bytes; any other stays as it is.
const fn other_order(format: u32) -> u32 {
    match &format.to_le_bytes() {
        b"RG88" => u32::from_le_bytes(*b"GR88"),
        b"GR88" => u32::from_le_bytes(*b"RG88"),
        b"RG32" => u32::from_le_bytes(*b"GR32"),
        b"GR32" => u32::from_le_bytes(*b"RG32"),
        _ => format,
    }
}

/// The file of the card an EGL display is on, where its driver says.
fn node_of(display: Image, find: Find<'_>) -> Option<PathBuf> {
    let of_display = function!(find, c"eglQueryDisplayAttribEXT", QueryDisplay)?;
    let of_device = function!(find, c"eglQueryDeviceStringEXT", QueryDevice)?;
    let mut device = 0;
    // SAFETY: the display is the context's, the first call writes the device, and the second gives
    // a string that lasts as long as the driver, or nothing.
    unsafe {
        if of_display(display, EGL_DEVICE, &raw mut device) == 0 || device == 0 {
            return None;
        }
        let name = of_device(device as *mut c_void, EGL_RENDER_NODE);
        (!name.is_null()).then(|| PathBuf::from(CStr::from_ptr(name).to_string_lossy().as_ref()))
    }
}

/// Says which card draws, whose decoder is then the first to be asked.
pub(super) fn tell_card(vendor: &str, display: Option<*const c_void>, find: Find<'_>) {
    let node = display.and_then(|display| node_of(display.cast_mut(), find));
    let nvidia = vendor.to_ascii_lowercase().contains("nvidia");
    log::debug!(target: "decode", "{vendor} draws, on {node:?}");
    hardware::draws(Drawing {
        nvidia: Some(nvidia),
        node,
    });
}

/// Takes pictures of the card's decoder to OpenGL.
pub(super) struct Cards {
    lent: Option<Lent>,
    egl: Option<Egl>,
}

impl Cards {
    /// `display` is EGL's, where OpenGL runs on it.
    pub(super) fn new(display: Option<*const c_void>, find: Find<'_>) -> Self {
        Self {
            lent: None,
            egl: display.and_then(|display| Egl::load(display.cast_mut(), find)),
        }
    }

    /// Copies a picture into textures; returns them and the planes' layout.
    ///
    /// # Errors
    ///
    /// Says why the driver does not bring it there; it is then to go through memory.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn bring(
        &mut self,
        gl: &glow::Context,
        picture: &CardPicture,
    ) -> Result<([glow::Texture; 3], PlaneLayout), String> {
        let surface = match picture {
            CardPicture::Nvidia(surface) => surface,
            CardPicture::Vaapi(surface) => {
                let egl = self.egl.as_mut().ok_or("OpenGL does not run on EGL")?;
                // SAFETY: the caller has the context current.
                return unsafe { Ok((egl.bring(gl, surface)?, surface.layout())) };
            }
        };
        let (size, layout) = (surface.size(), surface.layout());
        let fits = |lent: &Lent| lent.size == size && lent.layout == layout;
        if !self.lent.as_ref().is_some_and(fits) {
            // SAFETY: the caller has the context current.
            unsafe {
                self.leave(gl);
                self.lent = Some(Lent::new(gl, size, layout)?);
            }
        }
        let lent = self.lent.as_mut().ok_or("no textures")?;
        let filled = lent.textures.fill(surface);
        filled.map_err(|err| err.to_string())?;
        Ok((lent.planes, layout))
    }

    /// Lets go of the textures.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn leave(&mut self, gl: &glow::Context) {
        let planes = self.egl.as_mut().and_then(|egl| egl.planes.take());
        for plane in planes.into_iter().flatten() {
            // SAFETY: as below.
            unsafe { gl.delete_texture(plane) };
        }
        if let Some(lent) = self.lent.take() {
            // The driver gives them back first.
            drop(lent.textures);
            for plane in lent.planes {
                // SAFETY: the caller has the context current, and nothing uses them any more.
                unsafe { gl.delete_texture(plane) };
            }
        }
    }
}

impl Lent {
    unsafe fn new(
        gl: &glow::Context,
        size: (u32, u32),
        layout: PlaneLayout,
    ) -> Result<Self, String> {
        let shape = Planes {
            width: size.0,
            height: size.1,
            layout,
            planes: [(&[], 0); 3],
        };
        // SAFETY: the caller has the context current; the textures are lent until `Cards::leave`
        // takes them back, and nothing gives them another size meanwhile.
        unsafe {
            let plane = || create_linear_rgba_texture(gl);
            let planes = [plane()?, plane()?, plane()?];
            let mut names = Vec::with_capacity(3);
            for (index, plane) in planes.into_iter().enumerate() {
                let (across, down) = shape.extent(index);
                if across == 0 {
                    continue;
                }
                let paired = index == 1 && layout.interleaved;
                let width = if paired { across / 2 } else { across };
                let (internal, format) = match (layout.depth, paired) {
                    (Depth::Eight, false) => (glow::R8, glow::RED),
                    (Depth::Eight, true) => (glow::RG8, glow::RG),
                    (_, false) => (glow::R16, glow::RED),
                    (_, true) => (glow::RG16, glow::RG),
                };
                gl.bind_texture(glow::TEXTURE_2D, Some(plane));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal as i32,
                    width as i32,
                    down as i32,
                    0,
                    format,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                names.push(plane.0.get());
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            match nvidia::Textures::lend(&names) {
                Ok(textures) => Ok(Self {
                    size,
                    layout,
                    planes,
                    textures,
                }),
                Err(err) => {
                    for plane in planes {
                        gl.delete_texture(plane);
                    }
                    Err(err.to_string())
                }
            }
        }
    }
}
