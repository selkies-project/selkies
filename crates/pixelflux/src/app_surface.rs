/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A GPU surface that draws an application's frames at the stream's size, the way the
//! compositor draws a client's buffer into its output.
//!
//! An application that renders on the CPU (an emulator's software core, for one) hands
//! [`AppSurface::draw`](crate::app_surface::AppSurface::draw) its frame at the size it renders at. The frame is uploaded once into a GL
//! texture on the encode node, drawn into a GBM render target at the size the stream is encoded
//! at, and that target goes to the hardware encoder as a dmabuf, as the compositor's output does.
//! Resizing the stream is a different target size and nothing else: the GPU does the scaling, so
//! a 256x240 frame streamed at 1920x1440 costs the CPU the upload of 256x240 pixels, where scaling
//! on the CPU before a host upload costs a pass over every output pixel and the upload of all of
//! them.
//!
//! Whole multiples of a host frame are drawn with nearest sampling, so pixel art keeps hard
//! edges; what is left over (a non-square pixel aspect corrected to square pixels, or a target
//! that is no whole multiple) is drawn with linear sampling from the largest whole multiple that
//! fits, in a second pass through an intermediate texture. A target that is a whole multiple on
//! both axes takes the one nearest pass. The CPU scaler the software path uses samples the same
//! way (`scale_sharp` in [`crate::app_pipeline`]), so a stream looks alike on either.
//!
//! An application that renders on the GPU hands its dmabuf to an encoder that scales an import
//! itself (VA-API, in the convert it runs anyway); one that cannot (NVENC, which encodes the
//! buffer it is given) has [`AppSurface::draw_dmabuf`](crate::app_surface::AppSurface::draw_dmabuf) draw it into a target of the stream's
//! size with linear sampling, as a rendered picture is scaled. Its imports are kept for the
//! buffers an application cycles through, told apart as the VA-API session tells its own apart
//! (`DmaBufIdentity`).
//!
//! smithay's [`GlesRenderer`] is bound to the thread that made it, and the pipeline that owns a
//! surface is shared across threads behind a lock, so the renderer lives on a thread of its own
//! and each call hands it a frame and waits for the target, a hop that keeps the renderer off a
//! thread it cannot run on. A host frame is copied into a staging buffer the two sides pass back
//! and forth, so no frame allocates.

use std::fs::File;
use std::os::fd::{BorrowedFd, RawFd};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

use gbm::{BufferObject, Device as RawGbmDevice, Format as GbmFormat};
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::egl::fence::EGLFence;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, Frame as _, ImportDma, ImportMem, Offscreen, Renderer as _, Texture as _, TextureFilter,
};
use smithay::utils::{Buffer as BufferCoord, Physical, Rectangle, Size, Transform};

use crate::encoders::dmabuf::DmabufDesc;
use crate::encoders::dmabuf_identity::DmaBufIdentity;

/// The application dmabufs a surface keeps imported, as many as an application's swapchain
/// cycles through.
const DMABUF_IMPORTS: usize = 4;

/// What the render thread draws.
enum Source {
    /// Tightly packed host rows of `size` pixels, RGBA bytes when `rgba` and BGRA otherwise.
    Pixels {
        pixels: Vec<u8>,
        size: (u32, u32),
        rgba: bool,
    },
    /// An application's dmabuf, valid until the reply.
    Dmabuf(DmabufDesc),
}

/// One frame handed to the render thread, and the size to draw it at.
struct Job {
    source: Source,
    target: (u32, u32),
}

/// The render thread's answer: the staging buffer back (empty for a dmabuf), and the target the
/// frame was drawn into.
type Reply = (Vec<u8>, Result<DmabufDesc, String>);

/// A GPU surface on a render node that draws frames into a dmabuf at the stream's size.
pub(crate) struct AppSurface {
    jobs: Option<SyncSender<Job>>,
    replies: Receiver<Reply>,
    staging: Vec<u8>,
    thread: Option<JoinHandle<()>>,
}

impl AppSurface {
    /// Bring a surface up on render node `node_index` (`/dev/dri/renderD{128 + index}`).
    ///
    /// Fails, naming the step, where the node has no GBM device, EGL display, or GLES renderer;
    /// the caller then keeps to the encoder's own upload.
    pub(crate) fn open(node_index: i32) -> Result<Self, String> {
        let path = crate::render_node_path(node_index.max(0));
        let (jobs, job_rx) = sync_channel::<Job>(1);
        let (reply_tx, replies) = sync_channel::<Reply>(1);
        let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
        let thread = std::thread::Builder::new()
            .name("app-surface".into())
            .spawn(move || {
                let mut gpu = match Gpu::open(&path) {
                    Ok(gpu) => {
                        let _ = ready_tx.send(Ok(()));
                        gpu
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while let Ok(job) = job_rx.recv() {
                    let drawn = gpu.draw(&job);
                    let staging = match job.source {
                        Source::Pixels { pixels, .. } => pixels,
                        Source::Dmabuf(_) => Vec::new(),
                    };
                    if reply_tx.send((staging, drawn)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn the surface thread: {e}"))?;
        let ready = ready_rx
            .recv()
            .unwrap_or_else(|_| Err("the surface thread ended before it was ready".into()));
        if let Err(e) = ready {
            let _ = thread.join();
            return Err(e);
        }
        Ok(Self {
            jobs: Some(jobs),
            replies,
            staging: Vec::new(),
            thread: Some(thread),
        })
    }

    /// Draw one host frame (`width` by `height`, rows `stride` bytes apart, RGBA bytes when `rgba`
    /// and BGRA otherwise) into a dmabuf of `target_width` by `target_height`, and describe it.
    ///
    /// The dmabuf stays the surface's: it is valid until the next call that changes the target
    /// size, and the caller encodes it before drawing the next frame.
    #[expect(
        clippy::too_many_arguments,
        reason = "the frame's geometry and byte order travel as the pipeline's push API takes them"
    )]
    pub(crate) fn draw(
        &mut self,
        pixels: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        rgba: bool,
        target_width: u32,
        target_height: u32,
    ) -> Result<DmabufDesc, String> {
        let row = width as usize * 4;
        let rows = height as usize;
        let needed = stride
            .checked_mul(rows.saturating_sub(1))
            .and_then(|n| n.checked_add(row));
        if rows == 0 || row == 0 || stride < row || needed.is_none_or(|n| pixels.len() < n) {
            return Err(format!(
                "a {width}x{height} frame does not fit {} bytes at stride {stride}",
                pixels.len()
            ));
        }
        let mut staging = std::mem::take(&mut self.staging);
        staging.clear();
        if stride == row {
            staging.extend_from_slice(&pixels[..row * rows]);
        } else {
            staging.reserve(row * rows);
            for line in pixels.chunks(stride).take(rows) {
                staging.extend_from_slice(&line[..row]);
            }
        }
        let source = Source::Pixels {
            pixels: staging,
            size: (width, height),
            rgba,
        };
        self.run(source, (target_width, target_height))
    }

    /// Draw an application's dmabuf into a dmabuf of `target_width` by `target_height`, and
    /// describe it, for an encoder that does not scale an import itself.
    ///
    /// `dmabuf`'s file descriptors stay open until this returns, which is all the render
    /// thread reads them for. The target is the surface's, as for [`Self::draw`].
    pub(crate) fn draw_dmabuf(
        &mut self,
        dmabuf: &DmabufDesc,
        target_width: u32,
        target_height: u32,
    ) -> Result<DmabufDesc, String> {
        self.run(Source::Dmabuf(*dmabuf), (target_width, target_height))
    }

    /// Hand `source` to the render thread and wait for its answer.
    fn run(&mut self, source: Source, target: (u32, u32)) -> Result<DmabufDesc, String> {
        let jobs = self.jobs.as_ref().ok_or("the surface is closed")?;
        jobs.send(Job { source, target })
            .map_err(|_| "the surface thread ended")?;
        let (staging, drawn) = self
            .replies
            .recv()
            .map_err(|_| "the surface thread ended")?;
        if staging.capacity() > 0 {
            self.staging = staging;
        }
        drawn
    }
}

impl Drop for AppSurface {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An application's dmabuf as the render thread imported it, and what tells it from a buffer
/// reusing the same descriptor number.
struct Import {
    fd: RawFd,
    identity: DmaBufIdentity,
    texture: GlesTexture,
    _dmabuf: Dmabuf,
}

/// The render thread's GPU state: the renderer, the allocator of render targets, and what the
/// last frames left to reuse.
struct Gpu {
    gbm: RawGbmDevice<File>,
    renderer: GlesRenderer,
    /// The texture host frames are uploaded into, and the format it was made for.
    source: Option<(GlesTexture, Fourcc)>,
    /// The whole multiple of the frame a two-pass draw scales from.
    middle: Option<GlesTexture>,
    /// The render target the encoder reads.
    target: Option<(BufferObject<()>, Dmabuf)>,
    /// An application's dmabufs imported as textures, oldest first.
    imports: Vec<Import>,
}

impl Gpu {
    fn open(path: &str) -> Result<Self, String> {
        let (gbm, renderer) = crate::wayland::thread::gpu_render_init(std::path::Path::new(path))?;
        Ok(Self {
            gbm,
            renderer,
            source: None,
            middle: None,
            target: None,
            imports: Vec::new(),
        })
    }

    /// Draw `job`'s frame into the target at `job.target`, and wait for the GPU.
    fn draw(&mut self, job: &Job) -> Result<DmabufDesc, String> {
        let out = Size::<i32, Physical>::from((to_i32(job.target.0)?, to_i32(job.target.1)?));
        let reuse = self
            .target
            .as_ref()
            .is_some_and(|(bo, _)| (bo.width(), bo.height()) == job.target);
        if !reuse {
            let bo = crate::wayland::thread::alloc_render_target(
                &self.gbm,
                job.target.0,
                job.target.1,
                GbmFormat::Argb8888,
            )
            .map_err(|e| format!("allocate a {}x{} target: {e}", out.w, out.h))?;
            let dmabuf = crate::wayland::thread::create_dmabuf_from_bo(&bo);
            self.target = Some((bo, dmabuf));
        }
        let sync = match &job.source {
            Source::Pixels { pixels, size, rgba } => {
                let size = Size::<i32, BufferCoord>::from((to_i32(size.0)?, to_i32(size.1)?));
                let texture = self.upload(pixels, size, *rgba)?;
                self.draw_sharp(&texture, size, out)?
            }
            Source::Dmabuf(desc) => {
                let texture = self.import(desc)?;
                let (_, target) = self.target.as_mut().ok_or("no target")?;
                paint(
                    &mut self.renderer,
                    target,
                    out,
                    &texture,
                    TextureFilter::Linear,
                )?
            }
        };
        wait(&sync)?;
        let (_, dmabuf) = self.target.as_ref().ok_or("no target")?;
        Ok(DmabufDesc::from(dmabuf))
    }

    /// Draw `texture` (`size`) over the target at `out` (see the module documentation).
    fn draw_sharp(
        &mut self,
        texture: &GlesTexture,
        size: Size<i32, BufferCoord>,
        out: Size<i32, Physical>,
    ) -> Result<SyncPoint, String> {
        let multiple = Size::<i32, Physical>::from((
            size.w * (out.w / size.w).max(1),
            size.h * (out.h / size.h).max(1),
        ));
        let (_, target) = self.target.as_mut().ok_or("no target")?;
        if multiple == out {
            return paint(
                &mut self.renderer,
                target,
                out,
                texture,
                TextureFilter::Nearest,
            );
        }
        if multiple.w == size.w && multiple.h == size.h {
            return paint(
                &mut self.renderer,
                target,
                out,
                texture,
                TextureFilter::Linear,
            );
        }
        let wanted = Size::<i32, BufferCoord>::from((multiple.w, multiple.h));
        let mut middle = match self.middle.take() {
            Some(made) if made.size() == wanted => made,
            _ => Offscreen::<GlesTexture>::create_buffer(
                &mut self.renderer,
                Fourcc::Xbgr8888,
                wanted,
            )
            .map_err(|e| format!("create a {}x{} texture: {e}", multiple.w, multiple.h))?,
        };
        let first = paint(
            &mut self.renderer,
            &mut middle,
            multiple,
            texture,
            TextureFilter::Nearest,
        );
        let drawn = first.and_then(|_| {
            let (_, target) = self.target.as_mut().ok_or("no target")?;
            paint(
                &mut self.renderer,
                target,
                out,
                &middle,
                TextureFilter::Linear,
            )
        });
        self.middle = Some(middle);
        drawn
    }

    /// Put `pixels` into the source texture, updating the one already made where the frame's
    /// size and byte order are unchanged.
    ///
    /// Packed bytes R, G, B, A are DRM's little-endian XBGR8888 and B, G, R, A its XRGB8888; the
    /// X formats leave the application's alpha out, so a frame is drawn opaque whatever its alpha
    /// bytes hold.
    fn upload(
        &mut self,
        pixels: &[u8],
        size: Size<i32, BufferCoord>,
        rgba: bool,
    ) -> Result<GlesTexture, String> {
        let format = if rgba {
            Fourcc::Xbgr8888
        } else {
            Fourcc::Xrgb8888
        };
        if let Some((texture, made_for)) = &self.source
            && *made_for == format
            && texture.size() == size
        {
            self.renderer
                .update_memory(texture, pixels, Rectangle::from_size(size))
                .map_err(|e| format!("upload a {}x{} frame: {e}", size.w, size.h))?;
            return Ok(texture.clone());
        }
        let texture = self
            .renderer
            .import_memory(pixels, format, size, false)
            .map_err(|e| format!("upload a {}x{} frame: {e}", size.w, size.h))?;
        self.source = Some((texture.clone(), format));
        Ok(texture)
    }

    /// The texture over an application's dmabuf: the one kept for it where its descriptor
    /// still names the same buffer, else a new import, the oldest kept one given up for it.
    fn import(&mut self, desc: &DmabufDesc) -> Result<GlesTexture, String> {
        let plane = desc.planes().first().ok_or("the dmabuf carries no plane")?;
        let identity = DmaBufIdentity::probe(plane.fd, desc);
        if let Some(kept) = self
            .imports
            .iter()
            .find(|i| i.fd == plane.fd && i.identity == identity)
        {
            return Ok(kept.texture.clone());
        }
        self.imports.retain(|i| i.fd != plane.fd);
        let format = Fourcc::try_from(desc.drm_format)
            .map_err(|_| format!("unknown DRM format {:#x}", desc.drm_format))?;
        let mut builder = Dmabuf::builder(
            (to_i32(desc.width)?, to_i32(desc.height)?),
            format,
            Modifier::from(desc.modifier),
            DmabufFlags::empty(),
        );
        for plane in desc.planes() {
            // SAFETY: `draw_dmabuf`'s caller keeps every plane's descriptor open until the
            // render thread has answered, and the descriptor is duplicated before that ends.
            let fd = unsafe { BorrowedFd::borrow_raw(plane.fd) }
                .try_clone_to_owned()
                .map_err(|e| format!("duplicate a dmabuf descriptor: {e}"))?;
            builder.add_plane(fd, plane.offset, plane.stride);
        }
        let dmabuf = builder
            .build()
            .ok_or("the dmabuf description is incomplete")?;
        let texture = self
            .renderer
            .import_dmabuf(&dmabuf, None)
            .map_err(|e| format!("import a {}x{} dmabuf: {e}", desc.width, desc.height))?;
        if self.imports.len() == DMABUF_IMPORTS {
            self.imports.remove(0);
        }
        self.imports.push(Import {
            fd: plane.fd,
            identity,
            texture: texture.clone(),
            _dmabuf: dmabuf,
        });
        Ok(texture)
    }
}

/// Draw all of `texture` over all of `target` at `out`, sampled with `filter`.
fn paint<T>(
    renderer: &mut GlesRenderer,
    target: &mut T,
    out: Size<i32, Physical>,
    texture: &GlesTexture,
    filter: TextureFilter,
) -> Result<SyncPoint, String>
where
    GlesRenderer: Bind<T>,
{
    renderer
        .upscale_filter(filter)
        .and_then(|()| renderer.downscale_filter(filter))
        .map_err(|e| format!("set the sampling filter: {e}"))?;
    let mut framebuffer = renderer
        .bind(target)
        .map_err(|e| format!("bind the target: {e}"))?;
    let mut frame = renderer
        .render(&mut framebuffer, out, Transform::Normal)
        .map_err(|e| format!("begin a {}x{} frame: {e}", out.w, out.h))?;
    let whole = Rectangle::from_size(out);
    frame
        .render_texture_from_to(
            texture,
            Rectangle::from_size(texture.size()).to_f64(),
            whole,
            &[whole],
            &[whole],
            Transform::Normal,
            1.0,
            None,
            &[],
        )
        .map_err(|e| format!("draw the frame: {e}"))?;
    frame.finish().map_err(|e| format!("finish the frame: {e}"))
}

/// Wait until the GPU has drawn the target, so the encoder that imports it next reads a whole
/// frame; bounded as the compositor's own render fence is.
fn wait(sync: &SyncPoint) -> Result<(), String> {
    let reached = match sync.get::<EGLFence>() {
        Some(fence) => fence
            .client_wait(Some(crate::wayland::thread::RENDER_FENCE_TIMEOUT), true)
            .unwrap_or(false),
        None => sync.wait().is_ok(),
    };
    if reached {
        Ok(())
    } else {
        Err(format!(
            "the frame was not drawn within {:?}",
            crate::wayland::thread::RENDER_FENCE_TIMEOUT
        ))
    }
}

/// `v` as the `i32` the renderer's geometry takes.
fn to_i32(v: u32) -> Result<i32, String> {
    i32::try_from(v).map_err(|_| format!("{v} pixels is beyond what a surface draws"))
}
