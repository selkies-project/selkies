/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stream's picture as a texture, from wherever its decoder left it.
//!
//! A decoder gives planes of brightness and color. They go to the graphics card as they are, which
//! is less than half of what their colors in red, green, and blue would take, and one pass there
//! turns them into the texture that everything else is drawn from. A picture is brought over and
//! converted once, however often the window is drawn.

use std::ffi::{CStr, c_void};

use glow::HasContext;
use selkies_client_core::decode::color::{Depth, PlaneLayout, Planes};
use selkies_client_core::decode::hardware::CardPicture;
use selkies_client_core::decode::{DecodedFrame, Picture};

#[cfg(target_os = "android")]
use super::card_android::Cards;
#[cfg(target_os = "linux")]
use super::card_linux::Cards;
#[cfg(windows)]
use super::card_windows::Cards;
use super::{compile_program, create_linear_rgba_texture, shader_preamble, upload_rgba_texture};
use crate::gpu::levels;

/// Covers the target with one triangle, the picture's first row at its first.
pub(super) const VERTEX: &str = r"
out vec2 v_uv;

void main() {
    v_uv = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(v_uv * 2.0 - 1.0, 0.0, 1.0);
}
";

/// Takes the samples of a pixel and gives its color.
const FRAGMENT: &str = r"
uniform sampler2D u_first;
uniform sampler2D u_second;
uniform sampler2D u_third;
uniform bool u_paired;
uniform float u_scale;
uniform vec3 u_black;
uniform vec2 u_range;
uniform vec4 u_mix;

in vec2 v_uv;
out vec4 frag_color;

void main() {
    vec3 yuv;
    yuv.x = texture(u_first, v_uv).r;
    yuv.yz = u_paired ? texture(u_second, v_uv).rg
        : vec2(texture(u_second, v_uv).r, texture(u_third, v_uv).r);
    yuv = (yuv * u_scale - u_black) * u_range.xyy;
    frag_color = vec4(
        clamp(vec3(
            yuv.x + u_mix.x * yuv.z,
            yuv.x + u_mix.y * yuv.y + u_mix.z * yuv.z,
            yuv.x + u_mix.w * yuv.y), 0.0, 1.0),
        1.0);
}
";

/// Finds a function of the driver's by its name.
pub(super) type Find<'a> = &'a dyn Fn(&CStr) -> *const c_void;

/// What a picture is drawn into: a texture with red, green, and blue of its size, and the frame
/// around it.
pub(super) struct Target {
    pub(super) framebuffer: glow::Framebuffer,
    pub(super) texture: glow::Texture,
    pub(super) size: (u32, u32),
}

impl Target {
    /// Makes the texture fit for a picture of `size` to be drawn; returns whether the card can.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    unsafe fn fit(&mut self, gl: &glow::Context, size: (u32, u32)) -> bool {
        // SAFETY: the caller has the context current, and all of these are its objects.
        unsafe {
            if self.size != size {
                gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    size.0 as i32,
                    size.1 as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                self.size = size;
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.texture),
                0,
            );
            let ready =
                gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            ready
        }
    }
}

/// A texture's size, and the bytes and channels of its samples.
type Shape = (u32, u32, usize, usize);

/// The picture's texture and what makes it.
pub(super) struct Video {
    program: glow::Program,
    vao: glow::VertexArray,
    planes: [glow::Texture; 3],
    shapes: [Option<Shape>; 3],
    /// The picture in red, green, and blue.
    pub(super) target: Target,
    /// What takes a picture from the graphics card's decoder, until it fails to.
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    cards: Option<Cards>,
    /// The picture that is in the texture.
    shown: Option<u64>,
    /// Whether samples of more than 8 bits can be textures.
    deep: bool,
}

impl Video {
    /// Makes the program and the textures. `_egl` is the display of EGL where
    /// OpenGL runs on it, and `_find` gives the driver's functions by their names.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn new(
        gl: &glow::Context,
        _egl: Option<*const c_void>,
        _find: Find<'_>,
    ) -> Result<Self, String> {
        // SAFETY: the caller has the context current.
        unsafe {
            let program = compile_program(gl, shader_preamble(gl), VERTEX, FRAGMENT)?;
            gl.use_program(Some(program));
            for (unit, name) in ["u_first", "u_second", "u_third"].into_iter().enumerate() {
                let place = gl.get_uniform_location(program, name);
                gl.uniform_1_i32(place.as_ref(), unit as i32);
            }
            gl.use_program(None);
            let plane = || create_linear_rgba_texture(gl);
            Ok(Self {
                program,
                vao: gl.create_vertex_array()?,
                planes: [plane()?, plane()?, plane()?],
                shapes: [None; 3],
                target: Target {
                    framebuffer: gl.create_framebuffer()?,
                    texture: create_linear_rgba_texture(gl)?,
                    size: (0, 0),
                },
                #[cfg(windows)]
                cards: Some(Cards::new(_find)),
                #[cfg(any(target_os = "linux", target_os = "android"))]
                cards: Some(Cards::new(_egl, _find)),
                shown: None,
                deep: !gl.version().is_embedded
                    || gl.supported_extensions().contains("GL_EXT_texture_norm16"),
            })
        }
    }

    /// Puts a picture into [`Self::target`], unless it is there.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn show(&mut self, gl: &glow::Context, frame: &DecodedFrame) {
        if self.shown == Some(frame.serial()) {
            return;
        }
        // SAFETY: the caller has the context current.
        unsafe {
            let drawn = match frame.picture() {
                Picture::Planes(held) => self.show_planes(gl, frame, &held.planes()),
                Picture::Card(card) => {
                    self.show_card(gl, frame, card)
                        || card
                            .read_back()
                            .is_ok_and(|held| self.show_planes(gl, frame, &held.planes()))
                }
                Picture::Rgba(_) => false,
            };
            if !drawn {
                self.show_rgba(gl, frame.width, frame.height, frame.pixels());
            }
        }
        self.shown = Some(frame.serial());
    }

    /// Draws a picture from memory; returns whether the card could.
    unsafe fn show_planes(
        &mut self,
        gl: &glow::Context,
        frame: &DecodedFrame,
        planes: &Planes<'_>,
    ) -> bool {
        (planes.layout.depth == Depth::Eight || self.deep)
            // SAFETY: the caller has the context current.
            && unsafe {
                self.upload(gl, planes) && self.convert(gl, frame, planes.layout, self.planes)
            }
    }

    /// Draws a picture that is on the card already; returns whether it could be without memory.
    #[cfg(any(windows, target_os = "android"))]
    unsafe fn show_card(
        &mut self,
        gl: &glow::Context,
        frame: &DecodedFrame,
        card: &CardPicture,
    ) -> bool {
        let Some(cards) = &mut self.cards else {
            return false;
        };
        // SAFETY: the caller has the context current.
        unsafe {
            if !self.target.fit(gl, (frame.width, frame.height)) {
                return false;
            }
            let Err(why) = cards.draw(gl, card, frame.colors, &self.target) else {
                return true;
            };
            log::warn!(target: "decode", "pictures go through memory to OpenGL: {why}");
            cards.leave(gl);
            self.cards = None;
        }
        false
    }

    /// Draws a picture that is on the card already; returns whether it could be without memory.
    #[cfg(target_os = "linux")]
    unsafe fn show_card(
        &mut self,
        gl: &glow::Context,
        frame: &DecodedFrame,
        card: &CardPicture,
    ) -> bool {
        let Some(mut cards) = self.cards.take() else {
            return false;
        };
        // SAFETY: the caller has the context current.
        unsafe {
            match cards.bring(gl, card) {
                Ok((planes, layout)) => {
                    let drawn = self.convert(gl, frame, layout, planes);
                    self.cards = Some(cards);
                    drawn
                }
                Err(why) => {
                    log::warn!(target: "decode", "pictures go through memory to OpenGL: {why}");
                    cards.leave(gl);
                    false
                }
            }
        }
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    #[expect(
        clippy::unused_self,
        reason = "the systems that take a card's picture need all of these"
    )]
    unsafe fn show_card(
        &self,
        _gl: &glow::Context,
        _frame: &DecodedFrame,
        card: &CardPicture,
    ) -> bool {
        match *card {}
    }

    /// Puts packed pixels into [`Self::target`].
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread.
    pub(super) unsafe fn show_rgba(
        &mut self,
        gl: &glow::Context,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) {
        self.shown = None;
        // SAFETY: the caller has the context current.
        unsafe {
            let Target { texture, size, .. } = &mut self.target;
            upload_rgba_texture(gl, *texture, size, width, height, pixels);
        }
    }

    /// Brings the planes to the graphics card; returns whether all of them are there.
    unsafe fn upload(&mut self, gl: &glow::Context, planes: &Planes<'_>) -> bool {
        let bytes = planes.layout.depth.bytes();
        for index in 0..3 {
            let (across, down) = planes.extent(index);
            if across == 0 {
                continue;
            }
            let (data, stride) = planes.planes[index];
            let paired = index == 1 && planes.layout.interleaved;
            let channels = if paired { 2 } else { 1 };
            let width = across / channels as u32;
            let row = stride / (bytes * channels);
            let needed = stride * (down as usize - 1) + across as usize * bytes;
            if data.len() < needed || row * bytes * channels != stride {
                return false;
            }
            let (internal, format) = match (bytes, channels) {
                (1, 1) => (glow::R8, glow::RED),
                (1, _) => (glow::RG8, glow::RG),
                (_, 1) => (glow::R16, glow::RED),
                (_, _) => (glow::RG16, glow::RG),
            };
            let kind = if bytes == 1 {
                glow::UNSIGNED_BYTE
            } else {
                glow::UNSIGNED_SHORT
            };
            let (w, h) = (width as i32, down as i32);
            let pixels = glow::PixelUnpackData::Slice(Some(&data[..needed]));
            // SAFETY: the caller has the context current, and the slice holds the rows the size
            // and the row length name.
            unsafe {
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.planes[index]));
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row as i32);
                let shape = Some((width, down, bytes, channels));
                if self.shapes[index] == shape {
                    gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w, h, format, kind, pixels);
                } else {
                    let internal = internal as i32;
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, internal, w, h, 0, format, kind, pixels);
                    self.shapes[index] = shape;
                }
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }
        }
        true
    }

    /// Draws the planes into [`Self::target`]; returns whether the card could.
    unsafe fn convert(
        &mut self,
        gl: &glow::Context,
        frame: &DecodedFrame,
        layout: PlaneLayout,
        planes: [glow::Texture; 3],
    ) -> bool {
        let size = (frame.width, frame.height);
        let (width, height) = (size.0 as i32, size.1 as i32);
        let levels = levels(layout, frame.colors);
        // SAFETY: the caller has the context current, and all of these are its objects.
        unsafe {
            let ready = self.target.fit(gl, size);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.target.framebuffer));
            if ready {
                gl.viewport(0, 0, width, height);
                gl.disable(glow::SCISSOR_TEST);
                gl.disable(glow::BLEND);
                gl.use_program(Some(self.program));
                let place = |name| gl.get_uniform_location(self.program, name);
                gl.uniform_1_i32(place("u_paired").as_ref(), i32::from(layout.interleaved));
                gl.uniform_1_f32(place("u_scale").as_ref(), levels.scale);
                gl.uniform_3_f32_slice(place("u_black").as_ref(), &levels.black);
                gl.uniform_2_f32_slice(place("u_range").as_ref(), &levels.range);
                gl.uniform_4_f32_slice(place("u_mix").as_ref(), &levels.mix);
                for (unit, plane) in planes.iter().enumerate() {
                    gl.active_texture(glow::TEXTURE0 + unit as u32);
                    gl.bind_texture(glow::TEXTURE_2D, Some(*plane));
                }
                gl.bind_vertex_array(Some(self.vao));
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
                for unit in (0..3).rev() {
                    gl.active_texture(glow::TEXTURE0 + unit);
                    gl.bind_texture(glow::TEXTURE_2D, None);
                }
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            ready
        }
    }

    /// Deletes everything.
    ///
    /// # Safety
    /// The context `gl` must be current on the calling thread, and nothing is used afterwards.
    pub(super) unsafe fn delete(&mut self, gl: &glow::Context) {
        // SAFETY: the caller has the context current.
        unsafe {
            for plane in self.planes {
                gl.delete_texture(plane);
            }
            #[cfg(any(windows, target_os = "linux", target_os = "android"))]
            if let Some(cards) = &mut self.cards {
                cards.leave(gl);
            }
            gl.delete_texture(self.target.texture);
            gl.delete_framebuffer(self.target.framebuffer);
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }
}
