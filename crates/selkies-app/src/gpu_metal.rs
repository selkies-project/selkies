/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Drawing with Metal, on macOS and iOS.
//!
//! [`MetalPresenter`] puts a layer into the window and draws each frame into it: the stream's
//! picture, the still picture over it, the interface, and the bar at the top edge, as the OpenGL
//! presenter does elsewhere. A picture of the system's decoder is drawn from where the decoder
//! left it; one in memory is copied to the graphics chip first. What draws knows nothing of the
//! window ([`Drawing`]), so that a test can have a picture of it.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_core_video::{CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBlitCommandEncoder as _, MTLClearColor, MTLCommandBuffer,
    MTLCommandBufferError, MTLCommandBufferStatus, MTLCommandEncoder as _, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions, MTLScissorRect,
    MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable as _, CAMetalLayer};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use selkies_client_core::chop::ChopMask;
use selkies_client_core::decode::color::{Depth, PlaneLayout, Planes};
use selkies_client_core::decode::hardware::CardPicture;
use selkies_client_core::decode::{DecodedFrame, Picture};
use selkies_client_core::monitors::ViewportRect;
use selkies_ui::batch::{UiFrame, UiInstance, UiTextureFormat, UiTextureId, UiTextureUpload};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes};

use crate::canvas::Draws;
use crate::gpu::{
    CANVAS_CLEAR_RGBA, LoweredUiFrame, PresentFrame, QuadDrawStyle, StillSource, UI_INSTANCE_BYTES,
    VideoSource, VideoZoomState, compute_cover_uv, env_disables_gl, has_rgba_bytes, levels,
    logical_clip_to_gl_scissor, lower_over,
};

const SHADERS: &str = include_str!("gpu_metal/shaders.metal");
/// The format of the window's layer.
const WINDOW: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
/// The pictures of the decoder that are kept, for the graphics chip may still read the ones before
/// the newest.
const LENT: usize = 3;

type Device = Retained<ProtocolObject<dyn MTLDevice>>;
type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type Encoder = ProtocolObject<dyn MTLRenderCommandEncoder>;

/// How a pipeline mixes what it draws with what is there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mix {
    /// It replaces it.
    Over,
    /// By its opacity.
    Straight,
    /// By its opacity, which its colors have in them already.
    Premultiplied,
}

/// What the shader of a quad is told, laid out as `Quad` there.
#[repr(C)]
#[derive(Clone, Copy)]
struct Quad {
    frame: [f32; 4],
    place: [f32; 4],
    uv: [f32; 4],
    border: [f32; 4],
    solid: [f32; 4],
    style: [f32; 4],
}

/// A texture and its size.
struct Kept {
    texture: Texture,
    size: (u32, u32),
    format: MTLPixelFormat,
}

/// A texture of the interface's.
struct Shape {
    texture: Texture,
    size: (u32, u32),
    mipmaps: bool,
}

/// A picture of the decoder's as textures, for as long as this is.
struct Lent {
    _planes: [CFRetained<CVMetalTexture>; 2],
}

fn failed(what: &str) -> impl Fn(Retained<objc2_foundation::NSError>) -> String + '_ {
    move |err| format!("Metal: {what}: {}", err.localizedDescription())
}

fn descriptor(
    format: MTLPixelFormat,
    size: (u32, u32),
    mipmaps: bool,
    usage: MTLTextureUsage,
) -> Retained<MTLTextureDescriptor> {
    // SAFETY: the sizes are of pictures that were checked to be of one.
    let made = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format,
            size.0.max(1) as usize,
            size.1.max(1) as usize,
            mipmaps,
        )
    };
    made.setUsage(usage);
    made
}

/// Copies rows of `row` bytes into a part of a texture. The slice was checked to hold them.
fn copy_in(texture: &Texture, at: (u32, u32), size: (u32, u32), bytes: &[u8], row: usize) {
    let region = MTLRegion {
        origin: MTLOrigin {
            x: at.0 as usize,
            y: at.1 as usize,
            z: 0,
        },
        size: MTLSize {
            width: size.0 as usize,
            height: size.1 as usize,
            depth: 1,
        },
    };
    let start = NonNull::from(bytes).cast::<c_void>();
    // SAFETY: the callers check that the bytes are as many as the rows ask for, and that the part
    // is within the texture.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, start, row);
    }
}

/// Everything that draws, apart from the window.
struct Drawing {
    device: Device,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// The last frame's commands, which the chip may still be at.
    last: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    planes_to_rgb: Pipeline,
    quad: Pipeline,
    quad_mixed: Pipeline,
    shapes: Pipeline,
    /// A texture for the quads that have none.
    blank: Texture,
    cache: Option<CFRetained<CVMetalTextureCache>>,
    lent: VecDeque<Lent>,
    planes: [Option<Kept>; 3],
    /// The stream's picture in red, green, and blue.
    video: Option<Kept>,
    shown: Option<u64>,
    still: Option<Kept>,
    still_shown: Option<u64>,
    scratch: Vec<u8>,
    bar: Option<Kept>,
    textures: HashMap<UiTextureId, Shape>,
    lowered: LoweredUiFrame,
}

impl Drawing {
    fn new(device: Device, format: MTLPixelFormat) -> Result<Self, String> {
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(failed("the shaders"))?;
        let pipeline = |vertex: &str, fragment: &str, format, mix| {
            let find = |name: &str| {
                let found = library.newFunctionWithName(&NSString::from_str(name));
                found.ok_or_else(|| format!("Metal: no shader {name}"))
            };
            let made = MTLRenderPipelineDescriptor::new();
            made.setVertexFunction(Some(&*find(vertex)?));
            made.setFragmentFunction(Some(&*find(fragment)?));
            // SAFETY: the first of the attachments is always there.
            let to = unsafe { made.colorAttachments().objectAtIndexedSubscript(0) };
            to.setPixelFormat(format);
            to.setBlendingEnabled(mix != Mix::Over);
            to.setSourceRGBBlendFactor(if mix == Mix::Premultiplied {
                MTLBlendFactor::One
            } else {
                MTLBlendFactor::SourceAlpha
            });
            to.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            // Accumulate alpha so `selkies-ui` and overlays remain visible over transparent
            // seamless Metal surfaces (identical to `gpu_gl.rs`).
            to.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            to.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            device
                .newRenderPipelineStateWithDescriptor_error(&made)
                .map_err(failed(fragment))
        };
        let read = MTLTextureUsage::ShaderRead;
        let blank = device
            .newTextureWithDescriptor(&descriptor(MTLPixelFormat::RGBA8Unorm, (1, 1), false, read))
            .ok_or("Metal: no texture")?;
        copy_in(&blank, (0, 0), (1, 1), &[0; 4], 4);
        let queue = device.newCommandQueue().ok_or("Metal: no command queue")?;
        let rgb = MTLPixelFormat::RGBA8Unorm;
        let mut cache: *mut CVMetalTextureCache = std::ptr::null_mut();
        // SAFETY: the call writes the cache, one reference to which is then ours.
        let cache = unsafe {
            let made = NonNull::from(&mut cache);
            let answer = CVMetalTextureCache::create(None, None, &device, None, made);
            NonNull::new(cache)
                .filter(|_| answer == 0)
                .map(|cache| CFRetained::from_raw(cache))
        };
        Ok(Self {
            planes_to_rgb: pipeline("plane_vertex", "plane_fragment", rgb, Mix::Over)?,
            quad: pipeline("quad_vertex", "quad_fragment", format, Mix::Over)?,
            quad_mixed: pipeline("quad_vertex", "quad_fragment", format, Mix::Straight)?,
            shapes: pipeline("shape_vertex", "shape_fragment", format, Mix::Premultiplied)?,
            device,
            queue,
            last: None,
            blank,
            cache,
            lent: VecDeque::new(),
            planes: [None, None, None],
            video: None,
            shown: None,
            still: None,
            still_shown: None,
            scratch: Vec::new(),
            bar: None,
            textures: HashMap::new(),
            lowered: LoweredUiFrame::default(),
        })
    }

    /// Whether the chip of the last frame is gone, as one in a box of its own may be.
    fn is_gone(&self) -> bool {
        let gone = [
            MTLCommandBufferError::DeviceRemoved.0,
            MTLCommandBufferError::AccessRevoked.0,
        ];
        let last = self.last.as_ref();
        let failed = last.filter(|last| last.status() == MTLCommandBufferStatus::Error);
        let error = failed.and_then(|last| last.error());
        error.is_some_and(|error| gone.contains(&error.code().cast_unsigned()))
    }

    /// Waits for the chip to be done with the last frame, before what it reads is written over.
    fn settle(&mut self) {
        if let Some(last) = self.last.take()
            && last.status().0 < MTLCommandBufferStatus::Completed.0
        {
            last.waitUntilCompleted();
        }
    }

    /// A texture of the size and format, the one that is there where it fits.
    fn fitted<'a>(
        device: &Device,
        slot: &'a mut Option<Kept>,
        format: MTLPixelFormat,
        size: (u32, u32),
        usage: MTLTextureUsage,
    ) -> Option<&'a Texture> {
        let fits = |kept: &Kept| kept.size == size && kept.format == format;
        if !slot.as_ref().is_some_and(fits) {
            let made = descriptor(format, size, false, usage);
            if usage.contains(MTLTextureUsage::RenderTarget) {
                made.setStorageMode(MTLStorageMode::Private);
            }
            *slot = Some(Kept {
                texture: device.newTextureWithDescriptor(&made)?,
                size,
                format,
            });
        }
        slot.as_ref().map(|kept| &kept.texture)
    }

    /// Puts packed pixels into a texture; returns whether they are there.
    fn upload(
        device: &Device,
        slot: &mut Option<Kept>,
        (width, height): (u32, u32),
        pixels: &[u8],
    ) -> bool {
        let row = width as usize * 4;
        if row == 0 || height == 0 || pixels.len() < row * height as usize {
            return false;
        }
        let read = MTLTextureUsage::ShaderRead;
        let format = MTLPixelFormat::RGBA8Unorm;
        let Some(texture) = Self::fitted(device, slot, format, (width, height), read) else {
            return false;
        };
        copy_in(texture, (0, 0), (width, height), pixels, row);
        true
    }

    /// The pixel format of a plane, and whether its samples are pairs.
    fn format_of(layout: PlaneLayout, index: usize) -> (MTLPixelFormat, bool) {
        let paired = index == 1 && layout.interleaved;
        let format = match (layout.depth, paired) {
            (Depth::Eight, false) => MTLPixelFormat::R8Unorm,
            (Depth::Eight, true) => MTLPixelFormat::RG8Unorm,
            (_, false) => MTLPixelFormat::R16Unorm,
            (_, true) => MTLPixelFormat::RG16Unorm,
        };
        (format, paired)
    }

    /// The planes of a picture the decoder left with the chip, as textures.
    fn borrow(&mut self, card: &CardPicture) -> Option<Vec<Texture>> {
        let cache = self.cache.as_ref()?;
        let layout = card.layout();
        let shape = Planes {
            width: card.size().0,
            height: card.size().1,
            layout,
            planes: [(&[], 0); 3],
        };
        let plane = |index: usize| {
            let (format, paired) = Self::format_of(layout, index);
            let (across, down) = shape.extent(index);
            let across = if paired { across / 2 } else { across };
            let mut made: *mut CVMetalTexture = std::ptr::null_mut();
            // SAFETY: the picture is there, its plane is of this format, and the call writes the
            // texture, one reference to which is then ours.
            unsafe {
                let out = NonNull::from(&mut made);
                let answer = CVMetalTextureCache::create_texture_from_image(
                    None,
                    cache,
                    card.buffer(),
                    None,
                    format,
                    across as usize,
                    down as usize,
                    index,
                    out,
                );
                NonNull::new(made)
                    .filter(|_| answer == 0)
                    .map(|made| CFRetained::from_raw(made))
            }
        };
        let planes = [plane(0)?, plane(1)?];
        let textures = vec![
            CVMetalTextureGetTexture(&planes[0])?,
            CVMetalTextureGetTexture(&planes[1])?,
        ];
        self.lent.push_back(Lent { _planes: planes });
        while self.lent.len() > LENT {
            self.lent.pop_front();
        }
        Some(textures)
    }

    /// Copies a picture's planes to the chip.
    fn copy(&mut self, planes: &Planes<'_>) -> Option<Vec<Texture>> {
        self.settle();
        let mut textures = Vec::with_capacity(3);
        for index in 0..3 {
            let (across, down) = planes.extent(index);
            if across == 0 {
                continue;
            }
            let (format, paired) = Self::format_of(planes.layout, index);
            let row = across as usize * planes.layout.depth.bytes();
            let across = if paired { across / 2 } else { across };
            let (data, stride) = planes.planes[index];
            if stride < row || data.len() < stride * (down as usize - 1) + row {
                return None;
            }
            let read = MTLTextureUsage::ShaderRead;
            let slot = &mut self.planes[index];
            let texture = Self::fitted(&self.device, slot, format, (across, down), read)?;
            copy_in(texture, (0, 0), (across, down), data, stride);
            textures.push(texture.clone());
        }
        Some(textures)
    }

    /// Has the chip turn planes into the picture's texture.
    fn convert(
        &mut self,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        frame: &DecodedFrame,
        layout: PlaneLayout,
        planes: &[Texture],
    ) -> Option<()> {
        let size = (frame.width, frame.height);
        let usage = MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead;
        let format = MTLPixelFormat::RGBA8Unorm;
        // The one that is there may be of the size but not to be drawn to.
        if self
            .video
            .as_ref()
            .is_some_and(|kept| !kept.texture.usage().contains(usage))
        {
            self.video = None;
        }
        let target = Self::fitted(&self.device, &mut self.video, format, size, usage)?;
        let pass = pass_onto(target, None);
        let encoder = commands.renderCommandEncoderWithDescriptor(&pass)?;
        let levels = levels(layout, frame.colors);
        let [y, u, v] = levels.black;
        let told: [[f32; 4]; 3] = [
            [y, u, v, levels.scale],
            [
                levels.range[0],
                levels.range[1],
                f32::from(u8::from(layout.interleaved)),
                0.0,
            ],
            levels.mix,
        ];
        encoder.setRenderPipelineState(&self.planes_to_rgb);
        // SAFETY: the shader reads as many bytes as it is handed, and the triangle has no more
        // corners than it makes.
        unsafe {
            for index in 0..3 {
                let plane = planes.get(index).unwrap_or(&self.blank);
                encoder.setFragmentTexture_atIndex(Some(plane), index);
            }
            tell(&encoder, &told, false);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        encoder.endEncoding();
        Some(())
    }

    /// Brings the session's picture into its texture; returns whether there is one.
    fn take_video(
        &mut self,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        video: VideoSource<'_>,
    ) -> bool {
        match video {
            VideoSource::Frame(frame) => {
                if self.shown == Some(frame.serial()) && self.video.is_some() {
                    return true;
                }
                let taken = match frame.picture() {
                    Picture::Planes(held) => {
                        let planes = held.planes();
                        let layout = planes.layout;
                        self.copy(&planes).map(|textures| (textures, layout))
                    }
                    Picture::Card(card) => {
                        let layout = card.layout();
                        let lent = self.borrow(card).map(|textures| (textures, layout));
                        lent.or_else(|| {
                            let held = card.read_back().ok()?;
                            let planes = held.planes();
                            self.copy(&planes).map(|textures| (textures, layout))
                        })
                    }
                    Picture::Rgba(_) => None,
                };
                let drawn = taken.and_then(|(textures, layout)| {
                    self.convert(commands, frame, layout, &textures)
                });
                if drawn.is_none() {
                    self.settle();
                    self.video = None;
                    let size = (frame.width, frame.height);
                    Self::upload(&self.device, &mut self.video, size, frame.pixels());
                }
                self.shown = Some(frame.serial());
            }
            VideoSource::Preview(small) if has_rgba_bytes(small) => {
                self.settle();
                self.shown = None;
                self.video = None;
                let size = (small.width, small.height);
                Self::upload(&self.device, &mut self.video, size, small.pixels);
            }
            VideoSource::Preview(_) => return false,
        }
        self.video.is_some()
    }

    /// Keeps the still texture current even before the first video frame.
    /// The canvas releases the picture after presenting it once and sends
    /// [`StillSource::Kept`] when the video arrives.
    fn take_still(&mut self, still: Option<StillSource<'_>>) -> bool {
        let still = match still {
            Some(StillSource::New(still)) => still,
            Some(StillSource::Kept) => return self.still_shown.is_some(),
            None => return false,
        };
        let Some(serial) = still.serial() else {
            return false;
        };
        if self.still_shown != Some(serial) {
            self.still_shown = None;
            let (width, height) = still.dimensions();
            self.scratch.clear();
            self.scratch.resize(width as usize * height as usize * 4, 0);
            let made = still.composite_onto(&mut self.scratch, width, height);
            if made.is_ok() {
                self.settle();
                let (slot, scratch) = (&mut self.still, &self.scratch);
                if Self::upload(&self.device, slot, (width, height), scratch) {
                    self.still_shown = Some(serial);
                }
            }
        }
        self.still_shown.is_some()
    }

    /// Brings the interface's textures up to date.
    fn take_textures(&mut self, commands: &ProtocolObject<dyn MTLCommandBuffer>, frame: &UiFrame) {
        for id in &frame.releases {
            self.textures.remove(id);
        }
        if frame.uploads.is_empty() {
            return;
        }
        self.settle();
        let each = |format| match format {
            UiTextureFormat::Rgba8 => (MTLPixelFormat::RGBA8Unorm, 4),
            UiTextureFormat::Alpha8 => (MTLPixelFormat::R8Unorm, 1),
        };
        let mut stale = Vec::new();
        for upload in &frame.uploads {
            let (id, at, size, bytes, pixels) = match upload {
                UiTextureUpload::Full {
                    id,
                    width,
                    height,
                    format,
                    pixels,
                } => {
                    let (format, bytes) = each(*format);
                    let size = (*width, *height);
                    let mipmaps = bytes == 4 && size.0 >= 4 && size.1 >= 4;
                    if size.0 == 0 || size.1 == 0 {
                        continue;
                    }
                    let made = descriptor(format, size, mipmaps, MTLTextureUsage::ShaderRead);
                    let Some(texture) = self.device.newTextureWithDescriptor(&made) else {
                        continue;
                    };
                    let shape = Shape {
                        texture,
                        size,
                        mipmaps,
                    };
                    self.textures.insert(*id, shape);
                    (*id, (0, 0), size, bytes, pixels)
                }
                UiTextureUpload::SubRect {
                    id,
                    x,
                    y,
                    width,
                    height,
                    format,
                    pixels,
                } => (*id, (*x, *y), (*width, *height), each(*format).1, pixels),
            };
            let Some(shape) = self.textures.get(&id) else {
                continue;
            };
            let row = size.0 as usize * bytes;
            let within = at.0.saturating_add(size.0) <= shape.size.0
                && at.1.saturating_add(size.1) <= shape.size.1;
            if row == 0 || size.1 == 0 || !within || pixels.len() < row * size.1 as usize {
                continue;
            }
            copy_in(&shape.texture, at, size, pixels, row);
            if shape.mipmaps {
                stale.push(id);
            }
        }
        if stale.is_empty() {
            return;
        }
        if let Some(encoder) = commands.blitCommandEncoder() {
            for shape in stale.iter().filter_map(|id| self.textures.get(id)) {
                encoder.generateMipmapsForTexture(&shape.texture);
            }
            encoder.endEncoding();
        }
    }

    /// Draws a quad, with a texture or in a color.
    fn quad(
        &self,
        encoder: &Encoder,
        texture: Option<&Texture>,
        place: [f32; 4],
        size: (u32, u32),
        mixed: bool,
        style: QuadDrawStyle,
    ) {
        let quad = Quad {
            frame: [size.0 as f32, size.1 as f32, 0.0, 0.0],
            place,
            uv: style.uv_rect,
            border: style.border_color,
            solid: style.solid_color,
            style: [
                f32::from(u8::from(style.force_opaque)),
                style.corner_radius,
                style.opacity,
                style.border_width,
            ],
        };
        encoder.setRenderPipelineState(if mixed { &self.quad_mixed } else { &self.quad });
        // SAFETY: the shaders read as many bytes as they are handed, and a strip of four corners
        // is what they make.
        unsafe {
            tell(encoder, &quad, true);
            encoder.setFragmentTexture_atIndex(Some(texture.unwrap_or(&self.blank)), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
        }
    }

    /// Draws the interface.
    fn interface(
        &mut self,
        encoder: &Encoder,
        frame: &UiFrame,
        logical: (u32, u32),
        size: (u32, u32),
    ) {
        if frame.is_empty() {
            return;
        }
        let logical = (logical.0.max(1), logical.1.max(1));
        if frame.clear[3] == 255 {
            let [r, g, b, _] = frame.clear.map(|channel| f32::from(channel) / 255.0);
            let style = QuadDrawStyle {
                solid_color: [r, g, b, 1.0],
                ..QuadDrawStyle::default()
            };
            let whole = [0.0, 0.0, size.0 as f32, size.1 as f32];
            self.quad(encoder, None, whole, size, false, style);
        }
        lower_over(frame, logical, &mut self.lowered);
        let instances = self.lowered.instances.as_slice();
        if instances.is_empty() {
            return;
        }
        // SAFETY: the buffer is made with a copy of the instances, whose layout the shader has.
        let buffer = unsafe {
            self.device.newBufferWithBytes_length_options(
                NonNull::from(instances).cast(),
                size_of_val::<[UiInstance]>(instances),
                MTLResourceOptions::StorageModeShared,
            )
        };
        let Some(buffer) = buffer else {
            return;
        };
        encoder.setRenderPipelineState(&self.shapes);
        let viewport = [logical.0 as f32, logical.1 as f32];
        // SAFETY: the shader reads the two numbers, and the instances of the buffer by the draws
        // below, each of which is within it.
        unsafe {
            encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, 0);
            let start = NonNull::from(&viewport).cast();
            encoder.setVertexBytes_length_atIndex(start, size_of_val(&viewport), 1);
        }
        for batch in &self.lowered.batches {
            let texture = match batch.tex_id {
                Some(id) => match self.textures.get(&id) {
                    Some(shape) => &shape.texture,
                    None => continue,
                },
                None => &self.blank,
            };
            let Some(part) = part(batch.clip, logical, size) else {
                continue;
            };
            encoder.setScissorRect(part);
            // SAFETY: as above.
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(texture), 0);
                let from = batch.first_instance * UI_INSTANCE_BYTES;
                encoder.setVertexBufferOffset_atIndex(from, 0);
                encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    batch.count,
                );
            }
        }
        if let Some(whole) = part(None, logical, size) {
            encoder.setScissorRect(whole);
        }
    }

    /// Draws the picture where it fits, with the still one over it.
    fn picture(
        &self,
        encoder: &Encoder,
        still: bool,
        chop_mask: Option<&ChopMask>,
        size: (u32, u32),
    ) {
        let Some(video) = &self.video else {
            return;
        };
        let (width, height) = video.size;
        let fit = ViewportRect::fit_aspect(size.0 as f32, size.1 as f32, width, height);
        if let Some(mask) = chop_mask {
            let mw = f32::from(mask.width().max(1));
            let mh = f32::from(mask.height().max(1));
            for rect in mask.iter_rects() {
                let u0 = f32::from(rect.x) / mw;
                let v0 = f32::from(rect.y) / mh;
                let u1 = f32::from(rect.x.saturating_add(rect.w)) / mw;
                let v1 = f32::from(rect.y.saturating_add(rect.h)) / mh;
                let sub_place = [
                    fit.origin_x + u0 * fit.width,
                    fit.origin_y + v0 * fit.height,
                    (u1 - u0) * fit.width,
                    (v1 - v0) * fit.height,
                ];
                let style = QuadDrawStyle {
                    uv_rect: [u0, v0, u1, v1],
                    force_opaque: true,
                    ..QuadDrawStyle::default()
                };
                self.quad(encoder, Some(&video.texture), sub_place, size, false, style);
            }
            if let Some(still) = self.still.as_ref().filter(|_| still) {
                for rect in mask.iter_rects() {
                    let u0 = f32::from(rect.x) / mw;
                    let v0 = f32::from(rect.y) / mh;
                    let u1 = f32::from(rect.x.saturating_add(rect.w)) / mw;
                    let v1 = f32::from(rect.y.saturating_add(rect.h)) / mh;
                    let sub_place = [
                        fit.origin_x + u0 * fit.width,
                        fit.origin_y + v0 * fit.height,
                        (u1 - u0) * fit.width,
                        (v1 - v0) * fit.height,
                    ];
                    let style = QuadDrawStyle {
                        uv_rect: [u0, v0, u1, v1],
                        ..QuadDrawStyle::default()
                    };
                    self.quad(encoder, Some(&still.texture), sub_place, size, true, style);
                }
            }
            return;
        }
        let place = [fit.origin_x, fit.origin_y, fit.width, fit.height];
        let style = QuadDrawStyle {
            force_opaque: true,
            ..QuadDrawStyle::default()
        };
        self.quad(encoder, Some(&video.texture), place, size, false, style);
        if let Some(still) = self.still.as_ref().filter(|_| still) {
            let style = QuadDrawStyle::default();
            self.quad(encoder, Some(&still.texture), place, size, true, style);
        }
    }

    /// Draws the card a session zooms in and out in.
    fn card(
        &self,
        encoder: &Encoder,
        zoom: VideoZoomState,
        (video, still): (bool, bool),
        logical: (u32, u32),
        size: (u32, u32),
    ) {
        let Some(card) = zoom.card(logical, size) else {
            return;
        };
        let style = QuadDrawStyle {
            force_opaque: true,
            corner_radius: card.corner_radius,
            opacity: card.opacity,
            border_color: card.accent,
            border_width: card.border_width,
            ..QuadDrawStyle::default()
        };
        let place = card.dst_rect;
        let Some(picture) = self.video.as_ref().filter(|_| video) else {
            let style = QuadDrawStyle {
                solid_color: CANVAS_CLEAR_RGBA,
                ..style
            };
            self.quad(encoder, None, place, size, true, style);
            return;
        };
        let (width, height) = picture.size;
        let uv_rect = compute_cover_uv(place[2], place[3], width, height);
        let still = self.still.as_ref().filter(|_| still);
        let below = QuadDrawStyle {
            uv_rect,
            border_width: if still.is_some() {
                0.0
            } else {
                style.border_width
            },
            ..style
        };
        self.quad(encoder, Some(&picture.texture), place, size, true, below);
        if let Some(still) = still {
            let above = QuadDrawStyle {
                uv_rect,
                force_opaque: false,
                ..style
            };
            self.quad(encoder, Some(&still.texture), place, size, true, above);
        }
    }

    /// Draws a frame onto a texture and hands the commands over; `then` adds the last of them.
    fn draw(
        &mut self,
        frame: &PresentFrame<'_>,
        onto: &Texture,
        then: impl FnOnce(&ProtocolObject<dyn MTLCommandBuffer>),
    ) -> Result<(), String> {
        let commands = self.queue.commandBuffer().ok_or("Metal: no commands")?;
        let video = frame
            .video
            .is_some_and(|video| self.take_video(&commands, video));
        let still = self.take_still(frame.still_overlay) && video;
        if let Some(interface) = frame.ui_frame.filter(|frame| frame.has_texture_ops()) {
            self.take_textures(&commands, interface);
        }
        let bar = frame.chrome_rgba.filter(|bar| has_rgba_bytes(*bar));
        if let Some(bar) = bar {
            self.settle();
            let size = (bar.width, bar.height);
            Self::upload(&self.device, &mut self.bar, size, bar.pixels);
        }

        let size = (frame.fb_width, frame.fb_height);
        let logical = (frame.logical_width, frame.logical_height);
        let clear = if frame.chop_mask.is_some() {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            CANVAS_CLEAR_RGBA
        };
        let pass = pass_onto(onto, Some(clear));
        let encoder = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("Metal: no pass to draw in")?;
        if let Some(zoom) = frame.video_zoom {
            if let Some(interface) = frame.ui_frame {
                self.interface(&encoder, interface, logical, size);
            }
            let scrim = zoom.clamped_scrim_alpha();
            if scrim > 0.001 {
                let style = QuadDrawStyle {
                    solid_color: [0.02, 0.03, 0.06, scrim],
                    ..QuadDrawStyle::default()
                };
                let whole = [0.0, 0.0, size.0 as f32, size.1 as f32];
                self.quad(&encoder, None, whole, size, true, style);
            }
            self.card(&encoder, zoom, (video, still), logical, size);
        } else {
            if video {
                self.picture(&encoder, still, frame.chop_mask, size);
            }
            if let Some(interface) = frame.ui_frame {
                self.interface(&encoder, interface, logical, size);
            }
        }
        if let Some(texture) = self.bar.as_ref().filter(|_| bar.is_some()) {
            let height = texture.size.1;
            // The window may have changed since the bar was made for its width, and what is at the
            // bar's end is to stay in sight.
            let place = [0.0, 0.0, size.0 as f32, height as f32];
            let style = QuadDrawStyle::default();
            self.quad(&encoder, Some(&texture.texture), place, size, true, style);
        }
        encoder.endEncoding();
        then(&commands);
        commands.commit();
        self.last = Some(commands);
        Ok(())
    }
}

/// Hands a structure to the fragment shader, and to the vertex shader where it `places` too.
///
/// # Safety
/// The shaders have to read no more than the structure at their first buffer.
unsafe fn tell<T>(encoder: &Encoder, told: &T, places: bool) {
    let start = NonNull::from(told).cast::<c_void>();
    // SAFETY: the structure is there during the calls, which copy it.
    unsafe {
        if places {
            encoder.setVertexBytes_length_atIndex(start, size_of::<T>(), 0);
        }
        encoder.setFragmentBytes_length_atIndex(start, size_of::<T>(), 0);
    }
}

/// A pass that draws onto a texture, over a color or over all of it.
fn pass_onto(texture: &Texture, clear: Option<[f32; 4]>) -> Retained<MTLRenderPassDescriptor> {
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: the first of the attachments is always there.
    let to = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    to.setTexture(Some(texture));
    to.setStoreAction(MTLStoreAction::Store);
    to.setLoadAction(if clear.is_some() {
        MTLLoadAction::Clear
    } else {
        MTLLoadAction::DontCare
    });
    if let Some([red, green, blue, alpha]) = clear.map(|color| color.map(f64::from)) {
        to.setClearColor(MTLClearColor {
            red,
            green,
            blue,
            alpha,
        });
    }
    pass
}

/// The part of a frame a clip leaves, from the top as Metal has it, or nothing where it is empty.
fn part(clip: Option<[i32; 4]>, logical: (u32, u32), size: (u32, u32)) -> Option<MTLScissorRect> {
    let [x, y, width, height] = match clip {
        Some(clip) => {
            let [x, y, width, height] = logical_clip_to_gl_scissor(clip, logical, size);
            let down = i32::try_from(size.1).unwrap_or(i32::MAX);
            [x, down - y - height, width, height].map(|side| usize::try_from(side).unwrap_or(0))
        }
        None => [0, 0, size.0 as usize, size.1 as usize],
    };
    (width > 0 && height > 0).then_some(MTLScissorRect {
        x,
        y,
        width,
        height,
    })
}

/// Draws a window's frames with Metal.
pub struct MetalPresenter {
    layer: Retained<CAMetalLayer>,
    drawing: Drawing,
    renderer_name: String,
    size: (u32, u32),
    /// Declared last, as the layer is in its view. Not to be asked anything while it draws.
    _window: Arc<Window>,
}

impl MetalPresenter {
    /// Creates a window with a layer that Metal draws to.
    ///
    /// # Errors
    ///
    /// Says why the graphics chip does not draw: `SELKIES_NO_GL` keeps it from it, or the system
    /// has none for Metal.
    pub fn new(
        event_loop: &ActiveEventLoop,
        attrs: WindowAttributes,
    ) -> Result<(Arc<Window>, Self), String> {
        if env_disables_gl() {
            return Err("SELKIES_NO_GL says so".to_owned());
        }
        let device = MTLCreateSystemDefaultDevice().ok_or("this system has no Metal")?;
        let renderer_name = device.name().to_string();
        let drawing = Drawing::new(device.clone(), WINDOW)?;
        let window = event_loop
            .create_window(attrs)
            .map_err(|err| format!("no window: {err}"))?;
        let handle = window
            .window_handle()
            .map_err(|err| format!("no view to draw to: {err}"))?
            .as_raw();
        // SAFETY: the view is the window's, which outlives the layer, and this is the main thread,
        // the only one an event loop runs on here.
        let layer = unsafe {
            let layer = match handle {
                #[cfg(target_os = "macos")]
                RawWindowHandle::AppKit(handle) => {
                    raw_window_metal::Layer::from_ns_view(handle.ns_view)
                }
                #[cfg(target_os = "ios")]
                RawWindowHandle::UiKit(handle) => {
                    raw_window_metal::Layer::from_ui_view(handle.ui_view)
                }
                _ => return Err("a view of another kind".to_owned()),
            };
            Retained::from_raw(layer.into_raw().as_ptr().cast::<CAMetalLayer>())
                .ok_or("no layer to draw to")?
        };
        layer.setDevice(Some(&device));
        layer.setPixelFormat(WINDOW);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        // SAFETY: a constant of the system's.
        let colors = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        layer.setColorspace(colors.as_deref());
        // A frame is shown as soon as it is drawn, not with the screen's next turn but one.
        #[cfg(target_os = "macos")]
        layer.setDisplaySyncEnabled(false);
        selkies_ui::font::invalidate_gpu_atlas();
        let window = Arc::new(window);
        let presenter = Self {
            layer,
            drawing,
            renderer_name,
            size: (0, 0),
            _window: Arc::clone(&window),
        };
        Ok((window, presenter))
    }

    /// The graphics chip's name.
    #[must_use]
    pub fn renderer_name(&self) -> &str {
        &self.renderer_name
    }

    #[must_use]
    pub const fn version_string(&self) -> &'static str {
        "Metal"
    }

    /// Fits the layer to the window, in pixels.
    pub fn resize(&mut self, width: u32, height: u32) {
        let size = (width.max(1), height.max(1));
        if self.size != size {
            self.size = size;
            self.layer.setDrawableSize(CGSize {
                width: size.0.into(),
                height: size.1.into(),
            });
        }
    }

    /// Draws a frame and shows it.
    ///
    /// # Errors
    ///
    /// Says what the system did not give for it.
    pub fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        if frame.fb_width == 0 || frame.fb_height == 0 {
            return Ok(());
        }
        // The last frame stays there, so that this is so until another window is made.
        if self.drawing.is_gone() {
            return Err("Metal: the graphics chip is gone".to_owned());
        }
        self.resize(frame.fb_width, frame.fb_height);
        self.layer.setOpaque(frame.chop_mask.is_none());
        autoreleasepool(|_| {
            let drawable = self
                .layer
                .nextDrawable()
                .ok_or("Metal: nothing to draw to")?;
            let onto = drawable.texture();
            self.drawing.draw(&frame, &onto, |commands| {
                commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
            })
        })
    }
}

// SAFETY: a layer may be drawn to from any thread, and Metal's objects are used by one at a time. The
// window is only held here: `winit` asks the main thread for whatever it is asked, which may be
// waiting for this one.
unsafe impl Draws for MetalPresenter {
    fn size(&self) -> Option<(u32, u32)> {
        None
    }

    fn take_textures(&mut self, interface: &UiFrame) -> Result<(), String> {
        autoreleasepool(|_| {
            let commands = self.drawing.queue.commandBuffer();
            let commands = commands.ok_or("Metal: no commands")?;
            self.drawing.take_textures(&commands, interface);
            commands.commit();
            self.drawing.last = Some(commands);
            Ok(())
        })
    }

    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        Self::present(self, frame)
    }

    fn finish(&mut self) {
        self.drawing.settle();
    }

    fn leave_thread(&self) {}
}

#[cfg(test)]
mod tests {
    use selkies_client_core::decode::color::PlaneBuffer;
    use selkies_client_core::decode::{DecoderBackend, HeldPlanes as _};
    use selkies_ui::batch::UiGrad;

    use super::*;
    use crate::chrome::RgbaImageRef;

    const SIZE: (u32, u32) = (64, 32);

    /// Draws a frame of `SIZE` and reads it, or nothing on a Mac without Metal.
    fn drawn(frame: &PresentFrame<'_>) -> Option<Vec<u8>> {
        let device = MTLCreateSystemDefaultDevice()?;
        let mut drawing =
            Drawing::new(device, MTLPixelFormat::RGBA8Unorm).expect("the shaders are right");
        Some(draw(&mut drawing, frame))
    }

    /// Draws again with the same textures and reads the result.
    fn draw(drawing: &mut Drawing, frame: &PresentFrame<'_>) -> Vec<u8> {
        let format = MTLPixelFormat::RGBA8Unorm;
        let usage = MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead;
        let made = descriptor(format, SIZE, false, usage);
        made.setStorageMode(MTLStorageMode::Shared);
        let onto = drawing
            .device
            .newTextureWithDescriptor(&made)
            .expect("a texture");
        drawing.draw(frame, &onto, |_| {}).expect("drawn");
        drawing.settle();
        let mut pixels = vec![0_u8; SIZE.0 as usize * SIZE.1 as usize * 4];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: SIZE.0 as usize,
                height: SIZE.1 as usize,
                depth: 1,
            },
        };
        // SAFETY: there is room for every row.
        unsafe {
            onto.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(pixels.as_mut_slice()).cast(),
                SIZE.0 as usize * 4,
                region,
                0,
            );
        }
        pixels
    }

    #[test]
    fn a_reconnected_session_can_repeat_the_stamp_and_coverage_of_the_last_picture() {
        check_replacement(false);
    }

    #[test]
    fn a_still_picture_can_arrive_before_the_video_it_goes_over() {
        check_replacement(true);
    }

    /// Two sessions fill the same screen at the same stamp, first red, then green.
    fn check_replacement(early: bool) {
        use selkies_client_core::{StillTileUpdate, decode::StillOverlayCompositor};

        let Some(device) = MTLCreateSystemDefaultDevice() else {
            return;
        };
        let mut drawing = Drawing::new(device, MTLPixelFormat::RGBA8Unorm).unwrap();
        let video = VideoSource::Preview(RgbaImageRef {
            width: SIZE.0,
            height: SIZE.1,
            pixels: &[0; 64 * 32 * 4],
        });
        for color in [[255, 0, 0, 255], [0, 255, 0, 255]] {
            let rgba = color.repeat((SIZE.0 * SIZE.1) as usize);
            let mut png = Vec::new();
            let mut encoder = png::Encoder::new(&mut png, SIZE.0, SIZE.1);
            encoder.set_color(png::ColorType::Rgba);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&rgba)
                .unwrap();
            let mut overlay = StillOverlayCompositor::new();
            overlay
                .apply(&StillTileUpdate::Tile {
                    stamp: 2,
                    frame_width: 64,
                    frame_height: 32,
                    rect: [0, 0, 64, 32],
                    png: png.into(),
                    more: false,
                })
                .unwrap();
            let overlay = Arc::new(overlay);
            let mut picture = PresentFrame {
                still_overlay: Some(StillSource::New(&overlay)),
                ..frame()
            };
            if early {
                draw(&mut drawing, &picture);
                picture.still_overlay = Some(StillSource::Kept);
            }
            picture.video = Some(video);
            let pixels = draw(&mut drawing, &picture);
            for pixel in pixels.as_chunks::<4>().0 {
                assert_eq!(*pixel, color);
            }
            draw(&mut drawing, &frame());
        }
    }

    fn frame() -> PresentFrame<'static> {
        PresentFrame {
            fb_width: SIZE.0,
            fb_height: SIZE.1,
            logical_width: SIZE.0,
            logical_height: SIZE.1,
            video: None,
            still_overlay: None,
            sheet: None,
            ui_frame: None,
            chrome_rgba: None,
            video_zoom: None,
            chop_mask: None,
            chop_crop_y: None,
        }
    }

    fn at(pixels: &[u8], x: usize, y: usize) -> [u8; 3] {
        let at = (y * SIZE.0 as usize + x) * 4;
        [pixels[at], pixels[at + 1], pixels[at + 2]]
    }

    fn near(is: [u8; 3], wanted: [u8; 3]) -> bool {
        is.iter()
            .zip(wanted)
            .all(|(is, wanted)| is.abs_diff(wanted) <= 4)
    }

    #[test]
    fn a_picture_is_drawn_from_its_planes_with_its_first_row_at_the_top() {
        // Red above and blue below, by BT.709 in the range of television.
        let planes = PlaneBuffer::filled(SIZE, PlaneLayout::default(), |index, plane, row| {
            let half = plane.len() / 2;
            let (above, below) = [(63, 32), (102, 240), (240, 118)][index];
            plane[..half].fill(above);
            plane[half..].fill(below);
            assert_eq!(half % row, 0);
            Ok(())
        })
        .expect("planes");
        assert_eq!(planes.planes().planes[0].1, SIZE.0 as usize);
        let backend = DecoderBackend::SoftwareOpenH264;
        let picture = Picture::Planes(Box::new(planes));
        let picture = DecodedFrame::new(SIZE, 0, backend, picture).expect("a picture");
        let Some(pixels) = drawn(&PresentFrame {
            video: Some(VideoSource::Frame(&picture)),
            ..frame()
        }) else {
            return;
        };
        let (above, below) = (at(&pixels, 32, 4), at(&pixels, 32, 28));
        assert!(near(above, [255, 0, 0]), "{above:?}");
        assert!(near(below, [0, 0, 255]), "{below:?}");
    }

    #[test]
    fn the_interface_and_the_bar_are_drawn_over_the_canvas() {
        let mut interface = UiFrame::new();
        let green = [0, 200, 0, 255];
        interface.push_rect(
            [8.0, 16.0, 16.0, 8.0],
            0.0,
            0.0,
            0.0,
            UiGrad::Solid,
            green,
            green,
        );
        let bar = vec![255; 64 * 4 * 4];
        let Some(pixels) = drawn(&PresentFrame {
            ui_frame: Some(&interface),
            chrome_rgba: Some(RgbaImageRef {
                pixels: &bar,
                width: 64,
                height: 4,
            }),
            ..frame()
        }) else {
            return;
        };
        for (x, y, wanted) in [
            (16, 20, [0, 200, 0]),
            (40, 20, [11, 15, 25]),
            (16, 10, [11, 15, 25]),
            (32, 1, [255, 255, 255]),
        ] {
            let is = at(&pixels, x, y);
            assert!(near(is, wanted), "{x}, {y}: {is:?}");
        }
    }
}
