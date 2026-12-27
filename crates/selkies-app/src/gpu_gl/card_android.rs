/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A picture of Android's decoder as a texture of OpenGL's, without a copy.
//!
//! The picture's memory becomes a texture of the kind whose colors the driver converts as it reads
//! them, by what the decoder said they stand for. One pass draws it into the texture everything
//! else is drawn from.

use std::ffi::c_void;

use glow::HasContext;
use selkies_client_core::decode::color::Colors;
use selkies_client_core::decode::hardware::CardPicture;

use super::compile_program;
use super::video::{Find, Target, VERTEX};

type Image = *mut c_void;
type ClientBuffer = unsafe extern "system" fn(*const c_void) -> Image;
type CreateImage = unsafe extern "system" fn(Image, Image, u32, Image, *const i32) -> Image;
type DestroyImage = unsafe extern "system" fn(Image, Image) -> u32;
type TargetTexture = unsafe extern "system" fn(u32, Image);

const EGL_NATIVE_BUFFER: u32 = 0x3140;
const EGL_IMAGE_PRESERVED: i32 = 0x30d2;
const EGL_NONE: i32 = 0x3038;
const TEXTURE_EXTERNAL: u32 = 0x8d65;

const PREAMBLE: &str = "#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : require\n\
                        precision highp float;\nprecision highp int;\n";
const FRAGMENT: &str = r"
uniform samplerExternalOES u_picture;
uniform vec4 u_part;

in vec2 v_uv;
out vec4 frag_color;

void main() {
    frag_color = vec4(texture(u_picture, u_part.xy + v_uv * u_part.zw).rgb, 1.0);
}
";

/// What makes textures of pictures.
struct Way {
    display: Image,
    buffer: ClientBuffer,
    create: CreateImage,
    destroy: DestroyImage,
    target: TargetTexture,
}

/// Takes pictures of Android's decoder to OpenGL.
pub(super) struct Cards {
    way: Option<Way>,
    drawing: Option<(glow::Program, glow::VertexArray, glow::Texture)>,
}

/// Finds a function of the driver's and says of what kind it is.
macro_rules! function {
    ($find:expr, $name:literal, $kind:ty) => {{
        let found = $find($name);
        // SAFETY: a function of this name is of the signature its extension declares.
        (!found.is_null()).then(|| unsafe { std::mem::transmute::<*const c_void, $kind>(found) })
    }};
}

impl Way {
    fn load(display: Image, find: Find<'_>) -> Option<Self> {
        Some(Self {
            display,
            buffer: function!(find, c"eglGetNativeClientBufferANDROID", ClientBuffer)?,
            create: function!(find, c"eglCreateImageKHR", CreateImage)?,
            destroy: function!(find, c"eglDestroyImageKHR", DestroyImage)?,
            target: function!(find, c"glEGLImageTargetTexture2DOES", TargetTexture)?,
        })
    }
}

impl Cards {
    /// `display` is EGL's.
    pub(super) fn new(display: Option<*const c_void>, find: Find<'_>) -> Self {
        Self {
            way: display.and_then(|display| Way::load(display.cast_mut(), find)),
            drawing: None,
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
        _colors: Colors,
        target: &Target,
    ) -> Result<(), String> {
        let way = self
            .way
            .as_ref()
            .ok_or("the driver makes no such texture")?;
        let memory = picture.memory().map_err(|err| err.to_string())?;
        // SAFETY: the caller has the context current, the picture's memory is there as long as the
        // caller holds the picture, and the image is let go of once.
        unsafe {
            let (program, vao, texture) = match self.drawing {
                Some(drawing) => drawing,
                None => {
                    let program = compile_program(gl, PREAMBLE, VERTEX, FRAGMENT)?;
                    let drawing = (program, gl.create_vertex_array()?, gl.create_texture()?);
                    *self.drawing.insert(drawing)
                }
            };
            let buffer = (way.buffer)(memory.as_ptr().cast());
            let wishes = [EGL_IMAGE_PRESERVED, 1, EGL_NONE];
            let nothing = std::ptr::null_mut();
            let image = (way.create)(
                way.display,
                nothing,
                EGL_NATIVE_BUFFER,
                buffer,
                wishes.as_ptr(),
            );
            if image.is_null() {
                return Err("the driver does not take the decoder's memory".to_owned());
            }
            while gl.get_error() != glow::NO_ERROR {}
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(TEXTURE_EXTERNAL, Some(texture));
            for (name, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(TEXTURE_EXTERNAL, name, value as i32);
            }
            (way.target)(TEXTURE_EXTERNAL, image);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.framebuffer));
            gl.viewport(0, 0, target.size.0 as i32, target.size.1 as i32);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.use_program(Some(program));
            let place = |name| gl.get_uniform_location(program, name);
            gl.uniform_1_i32(place("u_picture").as_ref(), 0);
            gl.uniform_4_f32_slice(place("u_part").as_ref(), &picture.part());
            gl.bind_vertex_array(Some(vao));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(TEXTURE_EXTERNAL, None);
            (way.destroy)(way.display, image);
            match gl.get_error() {
                glow::NO_ERROR => Ok(()),
                err => Err(format!("the decoder's memory is no texture: {err:#x}")),
            }
        }
    }

    /// Lets go of what drawing took.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn leave(&mut self, gl: &glow::Context) {
        if let Some((program, vao, texture)) = self.drawing.take() {
            // SAFETY: the caller has the context current, and nothing uses them any more.
            unsafe {
                gl.delete_program(program);
                gl.delete_vertex_array(vao);
                gl.delete_texture(texture);
            }
        }
    }
}
