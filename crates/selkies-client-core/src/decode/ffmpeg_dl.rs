/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Runtime `libloading` dynamic system FFmpeg (`libavcodec` + `libavutil`) video decoder.
//!
//! Selkies never statically links or compile-time links against FFmpeg so the native client
//! remains free of GPL/LGPL static-link obligations. Instead, this module probes the host's
//! shared libraries at runtime (`libavcodec.so.61`/`.60`/`.59`/`.58`, `avcodec-61.dll`,
//! `libavcodec.dylib` paired with matching `libavutil`) and resolves only the ABI-stable prefix
//! fields of `AVPacket` and `AVFrame` (identical across FFmpeg 4 through 8) plus opaque C entry
//! points (`avcodec_find_decoder_by_name`, `avcodec_alloc_context3`, `avcodec_open2`,
//! `avcodec_send_packet`, `avcodec_receive_frame`, `av_packet_alloc`, `av_new_packet`,
//! `av_frame_alloc`). When no system FFmpeg shared library is installed, loading returns
//! [`ClientCoreError::Unsupported`] cleanly so callers fall back to built-in permissive decoders.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Arc, OnceLock};

use libloading::Library;
use yuv::{YuvRange, YuvStandardMatrix};

use crate::decode::VideoDecoder;
use crate::decode::frame::{
    DecodedFrame, DecoderBackend, MAX_ENCODED_PAYLOAD_BYTES, PixelFormat, checked_rgba_buffer_len,
    i420_to_rgba8_with_color, i444_to_rgba8_with_color, nv12_to_rgba8, validate_dimensions,
};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// FFmpeg `AV_PIX_FMT_YUV420P`.
const AV_PIX_FMT_YUV420P: c_int = 0;
/// FFmpeg `AV_PIX_FMT_YUV444P`.
const AV_PIX_FMT_YUV444P: c_int = 5;
/// FFmpeg `AV_PIX_FMT_YUVJ420P` (full-range 4:2:0).
const AV_PIX_FMT_YUVJ420P: c_int = 12;
/// FFmpeg `AV_PIX_FMT_YUVJ444P` (full-range 4:4:4).
const AV_PIX_FMT_YUVJ444P: c_int = 14;
/// FFmpeg `AV_PIX_FMT_NV12`.
const AV_PIX_FMT_NV12: c_int = 23;
/// FFmpeg `AV_PIX_FMT_RGBA`.
const AV_PIX_FMT_RGBA: c_int = 26;
/// FFmpeg `AV_PIX_FMT_BGRA`.
const AV_PIX_FMT_BGRA: c_int = 28;

/// FFmpeg `AVERROR_EOF = -MKTAG('E', 'O', 'F', ' ')`.
const AVERROR_EOF: c_int =
    -((b'E' as c_int) | ((b'O' as c_int) << 8) | ((b'F' as c_int) << 16) | ((b' ' as c_int) << 24));

/// Returns `AVERROR(EAGAIN)` for the current operating system.
const fn averror_eagain() -> c_int {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        -35
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        -11
    }
}

/// Opaque FFmpeg `AVCodec`.
#[repr(C)]
struct AvCodec {
    _private: [u8; 0],
}

/// Opaque FFmpeg `AVCodecContext`.
#[repr(C)]
struct AvCodecContext {
    _private: [u8; 0],
}

/// ABI-stable prefix of FFmpeg's `AVPacket` across libavcodec 58, 59, 60, and 61.
///
/// Only the first five fields are ever read through this header; packet allocation, resizing,
/// padding, and deallocation are always delegated to `av_packet_alloc`, `av_new_packet`,
/// `av_packet_unref`, and `av_packet_free`.
#[repr(C)]
struct AvPacketPrefix {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
}

/// ABI-stable prefix of FFmpeg's `AVFrame` across libavutil 56, 57, 58, and 59.
///
/// Every field read by this module sits strictly before FFmpeg's `#if FF_API_FRAME_KEY` boundary.
/// Allocation, reference clearing, and freeing are always delegated to `av_frame_alloc`,
/// `av_frame_unref`, and `av_frame_free`.
#[repr(C)]
struct AvFramePrefix {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

type AvCodecVersionFn = unsafe extern "C" fn() -> c_uint;
type AvUtilVersionFn = unsafe extern "C" fn() -> c_uint;
type AvCodecFindDecoderByNameFn = unsafe extern "C" fn(*const c_char) -> *const AvCodec;
type AvCodecAllocContext3Fn = unsafe extern "C" fn(*const AvCodec) -> *mut AvCodecContext;
type AvCodecFreeContextFn = unsafe extern "C" fn(*mut *mut AvCodecContext);
type AvCodecOpen2Fn =
    unsafe extern "C" fn(*mut AvCodecContext, *const AvCodec, *mut *mut c_void) -> c_int;
type AvCodecSendPacketFn =
    unsafe extern "C" fn(*mut AvCodecContext, *const AvPacketPrefix) -> c_int;
type AvCodecReceiveFrameFn = unsafe extern "C" fn(*mut AvCodecContext, *mut AvFramePrefix) -> c_int;
type AvCodecFlushBuffersFn = unsafe extern "C" fn(*mut AvCodecContext);
type AvPacketAllocFn = unsafe extern "C" fn() -> *mut AvPacketPrefix;
type AvPacketFreeFn = unsafe extern "C" fn(*mut *mut AvPacketPrefix);
type AvPacketUnrefFn = unsafe extern "C" fn(*mut AvPacketPrefix);
type AvNewPacketFn = unsafe extern "C" fn(*mut AvPacketPrefix, c_int) -> c_int;
type AvFrameAllocFn = unsafe extern "C" fn() -> *mut AvFramePrefix;
type AvFrameFreeFn = unsafe extern "C" fn(*mut *mut AvFramePrefix);
type AvFrameUnrefFn = unsafe extern "C" fn(*mut AvFramePrefix);

/// Resolved runtime FFmpeg function table paired with the loaded dynamic library handles.
///
/// Holding `_avcodec` and `_avutil` inside the same `Arc` guarantees the shared objects remain
/// mapped for as long as any [`FfmpegDynamicDecoder`] or [`FfmpegLibrary`] holds function
/// pointers resolved from them.
struct FfmpegApi {
    avcodec_name: String,
    avutil_name: String,
    avcodec_version: AvCodecVersionFn,
    avutil_version: AvUtilVersionFn,
    avcodec_find_decoder_by_name: AvCodecFindDecoderByNameFn,
    avcodec_alloc_context3: AvCodecAllocContext3Fn,
    avcodec_free_context: AvCodecFreeContextFn,
    avcodec_open2: AvCodecOpen2Fn,
    avcodec_send_packet: AvCodecSendPacketFn,
    avcodec_receive_frame: AvCodecReceiveFrameFn,
    avcodec_flush_buffers: AvCodecFlushBuffersFn,
    av_packet_alloc: AvPacketAllocFn,
    av_packet_free: AvPacketFreeFn,
    av_packet_unref: AvPacketUnrefFn,
    av_new_packet: AvNewPacketFn,
    av_frame_alloc: AvFrameAllocFn,
    av_frame_free: AvFrameFreeFn,
    av_frame_unref: AvFrameUnrefFn,
    _avcodec: Library,
    _avutil: Library,
}

// SAFETY: `libloading::Library` is `Send + Sync`, and raw C function pointers are immutable
// addresses within the mapped libraries kept alive by `_avcodec` and `_avutil`.
unsafe impl Send for FfmpegApi {}
// SAFETY: All fields are immutable function pointers or `Sync` library handles.
unsafe impl Sync for FfmpegApi {}

impl std::fmt::Debug for FfmpegApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegApi")
            .field("avcodec", &self.avcodec_name)
            .field("avutil", &self.avutil_name)
            .finish()
    }
}

/// Summary of a successfully loaded runtime FFmpeg shared library pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfmpegProbeInfo {
    /// Loaded `libavcodec` shared library filename or path.
    pub avcodec_library: String,
    /// Loaded `libavutil` shared library filename or path.
    pub avutil_library: String,
    /// Packed `libavcodec` version (`(major << 16) | (minor << 8) | micro`).
    pub avcodec_version: u32,
    /// Packed `libavutil` version (`(major << 16) | (minor << 8) | micro`).
    pub avutil_version: u32,
    /// Selkies video codecs with a discoverable decoder in this `libavcodec`.
    pub codecs: Vec<VideoCodec>,
}

/// Handle to the dynamically loaded system FFmpeg libraries (`libavcodec` + `libavutil`).
#[derive(Clone, Debug)]
pub struct FfmpegLibrary {
    api: Arc<FfmpegApi>,
}

static GLOBAL_FFMPEG: OnceLock<std::result::Result<FfmpegLibrary, String>> = OnceLock::new();

/// Version-matched `(libavcodec, libavutil)` candidate pairs for the active operating system.
const fn platform_library_pairs() -> &'static [(&'static str, &'static str)] {
    #[cfg(target_os = "windows")]
    {
        &[
            ("avcodec-61.dll", "avutil-59.dll"),
            ("avcodec-60.dll", "avutil-58.dll"),
            ("avcodec-59.dll", "avutil-57.dll"),
            ("avcodec-58.dll", "avutil-56.dll"),
            ("avcodec.dll", "avutil.dll"),
        ]
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        &[
            ("libavcodec.61.dylib", "libavutil.59.dylib"),
            ("libavcodec.60.dylib", "libavutil.58.dylib"),
            ("libavcodec.59.dylib", "libavutil.57.dylib"),
            ("libavcodec.58.dylib", "libavutil.56.dylib"),
            ("libavcodec.dylib", "libavutil.dylib"),
            (
                "/opt/homebrew/lib/libavcodec.dylib",
                "/opt/homebrew/lib/libavutil.dylib",
            ),
            (
                "/usr/local/lib/libavcodec.dylib",
                "/usr/local/lib/libavutil.dylib",
            ),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]
    {
        &[
            ("libavcodec.so.61", "libavutil.so.59"),
            ("libavcodec.so.60", "libavutil.so.58"),
            ("libavcodec.so.59", "libavutil.so.57"),
            ("libavcodec.so.58", "libavutil.so.56"),
            ("libavcodec.so", "libavutil.so"),
        ]
    }
}

/// Candidate FFmpeg decoder names for each Selkies [`VideoCodec`], ordered by preference.
const fn ffmpeg_decoder_names(codec: VideoCodec) -> &'static [&'static CStr] {
    match codec {
        VideoCodec::H264 => &[c"h264", c"libopenh264"],
        VideoCodec::H265 => &[c"hevc"],
        VideoCodec::Vp8 => &[c"vp8", c"libvpx"],
        VideoCodec::Vp9 => &[c"vp9", c"libvpx-vp9"],
        VideoCodec::Av1 => &[c"libdav1d", c"av1"],
        VideoCodec::Jpeg => &[],
    }
}

unsafe fn load_sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T> {
    // SAFETY: Caller specifies the exact C ABI function signature for `name`, and the returned
    // function pointer is only stored inside `FfmpegApi` alongside `lib`.
    let sym = unsafe { lib.get::<T>(name) }.map_err(|err| {
        let sym_str = String::from_utf8_lossy(name);
        ClientCoreError::Unsupported(format!("missing FFmpeg symbol {sym_str}: {err}"))
    })?;
    Ok(*sym)
}

impl FfmpegLibrary {
    /// Returns the process-wide dynamically loaded system FFmpeg library pair, probing standard
    /// versioned filenames on first call.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] when no compatible system `libavcodec` +
    /// `libavutil` shared library pair is present.
    pub fn load() -> Result<Self> {
        let cached = GLOBAL_FFMPEG.get_or_init(|| {
            let mut last_err = String::from("no candidate FFmpeg shared libraries found");
            for &(avcodec_path, avutil_path) in platform_library_pairs() {
                match Self::load_from_paths(avcodec_path, avutil_path) {
                    Ok(lib) => return Ok(lib),
                    Err(err) => {
                        last_err = err.to_string();
                    }
                }
            }
            Err(last_err)
        });
        match cached {
            Ok(lib) => Ok(lib.clone()),
            Err(msg) => Err(ClientCoreError::Unsupported(msg.clone())),
        }
    }

    /// Attempts to dynamically load a specific `libavcodec` and `libavutil` shared library pair.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] if either library cannot be opened or lacks any
    /// required FFmpeg decode symbol.
    pub fn load_from_paths(avcodec_path: &str, avutil_path: &str) -> Result<Self> {
        // SAFETY: Opening a platform shared library executes its standard C library loader
        // initializers; we only load user/system FFmpeg library paths and validate every symbol
        // before calling into it.
        let avutil = unsafe { Library::new(avutil_path) }.map_err(|err| {
            ClientCoreError::Unsupported(format!("failed to load {avutil_path}: {err}"))
        })?;
        // SAFETY: Same rationale as `avutil` above; `libavutil` is already loaded first so
        // symbol resolution for `libavcodec` succeeds cleanly.
        let avcodec = unsafe { Library::new(avcodec_path) }.map_err(|err| {
            ClientCoreError::Unsupported(format!("failed to load {avcodec_path}: {err}"))
        })?;

        // SAFETY: Every symbol name below matches the official FFmpeg C API signature for
        // libavcodec 58..=61 and libavutil 56..=59, and both `Library` handles are stored inside
        // the returned `FfmpegApi` so the pointers never outlive the libraries.
        let api = unsafe {
            FfmpegApi {
                avcodec_name: avcodec_path.to_owned(),
                avutil_name: avutil_path.to_owned(),
                avcodec_version: load_sym(&avcodec, b"avcodec_version\0")?,
                avutil_version: load_sym(&avutil, b"avutil_version\0")?,
                avcodec_find_decoder_by_name: load_sym(
                    &avcodec,
                    b"avcodec_find_decoder_by_name\0",
                )?,
                avcodec_alloc_context3: load_sym(&avcodec, b"avcodec_alloc_context3\0")?,
                avcodec_free_context: load_sym(&avcodec, b"avcodec_free_context\0")?,
                avcodec_open2: load_sym(&avcodec, b"avcodec_open2\0")?,
                avcodec_send_packet: load_sym(&avcodec, b"avcodec_send_packet\0")?,
                avcodec_receive_frame: load_sym(&avcodec, b"avcodec_receive_frame\0")?,
                avcodec_flush_buffers: load_sym(&avcodec, b"avcodec_flush_buffers\0")?,
                av_packet_alloc: load_sym(&avcodec, b"av_packet_alloc\0")?,
                av_packet_free: load_sym(&avcodec, b"av_packet_free\0")?,
                av_packet_unref: load_sym(&avcodec, b"av_packet_unref\0")?,
                av_new_packet: load_sym(&avcodec, b"av_new_packet\0")?,
                av_frame_alloc: load_sym(&avutil, b"av_frame_alloc\0")?,
                av_frame_free: load_sym(&avutil, b"av_frame_free\0")?,
                av_frame_unref: load_sym(&avutil, b"av_frame_unref\0")?,
                _avcodec: avcodec,
                _avutil: avutil,
            }
        };

        Ok(Self { api: Arc::new(api) })
    }

    /// Returns the list of Selkies [`VideoCodec`]s supported by this loaded FFmpeg library.
    #[must_use]
    pub fn available_codecs(&self) -> Vec<VideoCodec> {
        let candidates = [
            VideoCodec::H264,
            VideoCodec::H265,
            VideoCodec::Vp8,
            VideoCodec::Vp9,
            VideoCodec::Av1,
        ];
        candidates
            .into_iter()
            .filter(|&codec| self.find_decoder_ptr(codec).is_some())
            .collect()
    }

    /// Returns metadata describing the loaded library paths, versions, and available codecs.
    #[must_use]
    pub fn probe_info(&self) -> FfmpegProbeInfo {
        // SAFETY: `avcodec_version` and `avutil_version` are pure C getters taking no arguments.
        let (avcodec_version, avutil_version) =
            unsafe { ((self.api.avcodec_version)(), (self.api.avutil_version)()) };
        FfmpegProbeInfo {
            avcodec_library: self.api.avcodec_name.clone(),
            avutil_library: self.api.avutil_name.clone(),
            avcodec_version,
            avutil_version,
            codecs: self.available_codecs(),
        }
    }

    fn find_decoder_ptr(&self, codec: VideoCodec) -> Option<*const AvCodec> {
        for name in ffmpeg_decoder_names(codec) {
            // SAFETY: `name.as_ptr()` is a valid NUL-terminated static C string, and
            // `avcodec_find_decoder_by_name` returns either null or a static `AVCodec*`.
            let ptr = unsafe { (self.api.avcodec_find_decoder_by_name)(name.as_ptr()) };
            if !ptr.is_null() {
                return Some(ptr);
            }
        }
        None
    }
}

/// Probes the host for a compatible dynamic FFmpeg shared library pair and reports metadata.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] when no system FFmpeg library is available.
pub fn probe_ffmpeg() -> Result<FfmpegProbeInfo> {
    FfmpegLibrary::load().map(|lib| lib.probe_info())
}

/// Returns all Selkies [`VideoCodec`]s decodable by the system's dynamic FFmpeg, or an empty
/// vector when no system FFmpeg shared library is installed.
#[must_use]
pub fn available_codecs() -> Vec<VideoCodec> {
    FfmpegLibrary::load()
        .map(|lib| lib.available_codecs())
        .unwrap_or_default()
}

/// Dynamic runtime FFmpeg video decoder for H.264, H.265, VP8, VP9, and AV1.
///
/// All FFmpeg objects (`AVCodecContext`, `AVPacket`, `AVFrame`) are freed deterministically in
/// [`Drop`] before the underlying `Arc<FfmpegApi>` releases its library handles.
pub struct FfmpegDynamicDecoder {
    codec: VideoCodec,
    ctx: NonNull<AvCodecContext>,
    packet: NonNull<AvPacketPrefix>,
    frame: NonNull<AvFramePrefix>,
    api: Arc<FfmpegApi>,
}

// SAFETY: `FfmpegDynamicDecoder` owns its `AVCodecContext`, `AVPacket`, and `AVFrame`
// exclusively and only mutates them behind `&mut self`, so moving the decoder to another thread
// is safe.
unsafe impl Send for FfmpegDynamicDecoder {}

impl std::fmt::Debug for FfmpegDynamicDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegDynamicDecoder")
            .field("codec", &self.codec)
            .field("api", &self.api)
            .finish()
    }
}

impl Drop for FfmpegDynamicDecoder {
    fn drop(&mut self) {
        let mut frame_ptr = self.frame.as_ptr();
        let mut pkt_ptr = self.packet.as_ptr();
        let mut ctx_ptr = self.ctx.as_ptr();
        // SAFETY: `frame_ptr`, `pkt_ptr`, and `ctx_ptr` were allocated by `av_frame_alloc`,
        // `av_packet_alloc`, and `avcodec_alloc_context3` respectively, are exclusively owned by
        // `self`, and are freed strictly before `self.api` drops the loaded shared libraries.
        unsafe {
            (self.api.av_frame_free)(&raw mut frame_ptr);
            (self.api.av_packet_free)(&raw mut pkt_ptr);
            (self.api.avcodec_free_context)(&raw mut ctx_ptr);
        }
    }
}

impl FfmpegDynamicDecoder {
    /// Opens a dynamic FFmpeg decoder for `codec` using the system's shared libraries.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] when no system FFmpeg library is installed or the
    /// requested codec has no available decoder, and [`ClientCoreError::Codec`] when FFmpeg fails
    /// to allocate or open the decoder context.
    pub fn new(codec: VideoCodec) -> Result<Self> {
        let lib = FfmpegLibrary::load()?;
        Self::with_library(lib, codec)
    }

    /// Opens a dynamic FFmpeg decoder for `codec` from an explicitly loaded [`FfmpegLibrary`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] if `codec` is not supported by `lib`, or
    /// [`ClientCoreError::Codec`] if context initialization fails.
    pub fn with_library(lib: FfmpegLibrary, codec: VideoCodec) -> Result<Self> {
        let av_codec = lib.find_decoder_ptr(codec).ok_or_else(|| {
            ClientCoreError::Unsupported(format!(
                "system FFmpeg has no decoder for codec {codec:?}"
            ))
        })?;

        let api = lib.api;
        // SAFETY: `av_codec` is a non-null `AVCodec*` returned by `avcodec_find_decoder_by_name`.
        let ctx_raw = unsafe { (api.avcodec_alloc_context3)(av_codec) };
        let Some(ctx) = NonNull::new(ctx_raw) else {
            return Err(ClientCoreError::Codec(
                "avcodec_alloc_context3 returned null".to_owned(),
            ));
        };

        // SAFETY: `ctx` and `av_codec` are valid pointers; `options` is null (defaults).
        let open_rc = unsafe { (api.avcodec_open2)(ctx.as_ptr(), av_codec, ptr::null_mut()) };
        if open_rc < 0 {
            let mut ctx_ptr = ctx.as_ptr();
            // SAFETY: `ctx_ptr` was allocated by `avcodec_alloc_context3` and is not used again.
            unsafe {
                (api.avcodec_free_context)(&raw mut ctx_ptr);
            }
            return Err(ClientCoreError::Codec(format!(
                "avcodec_open2 failed for {codec:?} with code {open_rc}"
            )));
        }

        // SAFETY: `av_packet_alloc` and `av_frame_alloc` take no arguments and return owned
        // heap allocations or null on OOM.
        let pkt_raw = unsafe { (api.av_packet_alloc)() };
        let frame_raw = unsafe { (api.av_frame_alloc)() };
        let (Some(packet), Some(frame)) = (NonNull::new(pkt_raw), NonNull::new(frame_raw)) else {
            let mut f_ptr = frame_raw;
            let mut p_ptr = pkt_raw;
            let mut c_ptr = ctx.as_ptr();
            // SAFETY: FFmpeg's free functions accept pointers-to-null safely and release any
            // non-null allocation created above.
            unsafe {
                (api.av_frame_free)(&raw mut f_ptr);
                (api.av_packet_free)(&raw mut p_ptr);
                (api.avcodec_free_context)(&raw mut c_ptr);
            }
            return Err(ClientCoreError::Codec(
                "failed to allocate FFmpeg packet or frame".to_owned(),
            ));
        };

        Ok(Self {
            codec,
            ctx,
            packet,
            frame,
            api,
        })
    }

    fn copy_frame_to_rgba(&self, frame_id: u16) -> Result<DecodedFrame> {
        // SAFETY: `self.frame` was populated by a successful `avcodec_receive_frame` call and is
        // valid until `av_frame_unref` is called after this function returns.
        let header = unsafe { &*self.frame.as_ptr() };
        let width = u32::try_from(header.width).map_err(|_| {
            ClientCoreError::Codec(format!("invalid FFmpeg frame width {}", header.width))
        })?;
        let height = u32::try_from(header.height).map_err(|_| {
            ClientCoreError::Codec(format!("invalid FFmpeg frame height {}", header.height))
        })?;
        validate_dimensions(width, height)?;

        let (rgba_stride, total_rgba_bytes) = checked_rgba_buffer_len(width, height)?;
        let pixels = match header.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => {
                let range = if header.format == AV_PIX_FMT_YUVJ420P {
                    YuvRange::Full
                } else {
                    YuvRange::Limited
                };
                let chroma_h = height.div_ceil(2);
                let (y, y_stride) = extract_plane(header, 0, height)?;
                let (u, u_stride) = extract_plane(header, 1, chroma_h)?;
                let (v, v_stride) = extract_plane(header, 2, chroma_h)?;
                i420_to_rgba8_with_color(
                    y,
                    y_stride,
                    u,
                    u_stride,
                    v,
                    v_stride,
                    width,
                    height,
                    range,
                    YuvStandardMatrix::Bt709,
                )?
            }
            AV_PIX_FMT_NV12 => {
                let chroma_h = height.div_ceil(2);
                let (y, y_stride) = extract_plane(header, 0, height)?;
                let (uv, uv_stride) = extract_plane(header, 1, chroma_h)?;
                nv12_to_rgba8(y, y_stride, uv, uv_stride, width, height)?
            }
            AV_PIX_FMT_YUV444P | AV_PIX_FMT_YUVJ444P => {
                let range = if header.format == AV_PIX_FMT_YUVJ444P {
                    YuvRange::Full
                } else {
                    YuvRange::Limited
                };
                let (y, y_stride) = extract_plane(header, 0, height)?;
                let (u, u_stride) = extract_plane(header, 1, height)?;
                let (v, v_stride) = extract_plane(header, 2, height)?;
                i444_to_rgba8_with_color(
                    y,
                    y_stride,
                    u,
                    u_stride,
                    v,
                    v_stride,
                    width,
                    height,
                    range,
                    YuvStandardMatrix::Bt709,
                )?
            }
            AV_PIX_FMT_RGBA | AV_PIX_FMT_BGRA => {
                let (src, src_stride) = extract_plane(header, 0, height)?;
                let row_bytes = usize::try_from(rgba_stride)
                    .map_err(|_| ClientCoreError::Codec("RGBA stride exceeds usize".to_owned()))?;
                let src_stride_usize = usize::try_from(src_stride)
                    .map_err(|_| ClientCoreError::Codec("src stride exceeds usize".to_owned()))?;
                if src_stride_usize < row_bytes {
                    return Err(ClientCoreError::Codec(
                        "FFmpeg packed RGB linesize narrower than frame width".to_owned(),
                    ));
                }
                let height_usize = usize::try_from(height)
                    .map_err(|_| ClientCoreError::Codec("height exceeds usize".to_owned()))?;
                let mut out = vec![0u8; total_rgba_bytes];
                let swap_rb = header.format == AV_PIX_FMT_BGRA;
                for row in 0..height_usize {
                    let s = &src[row * src_stride_usize..row * src_stride_usize + row_bytes];
                    let d = &mut out[row * row_bytes..(row + 1) * row_bytes];
                    if swap_rb {
                        for (sp, dp) in s.as_chunks::<4>().0.iter().zip(d.as_chunks_mut::<4>().0) {
                            dp[0] = sp[2];
                            dp[1] = sp[1];
                            dp[2] = sp[0];
                            dp[3] = sp[3];
                        }
                    } else {
                        d.copy_from_slice(s);
                    }
                }
                out
            }
            other => {
                return Err(ClientCoreError::Codec(format!(
                    "unsupported FFmpeg output pixel format {other}"
                )));
            }
        };

        Ok(DecodedFrame {
            width,
            height,
            stride: rgba_stride,
            format: PixelFormat::Rgba8,
            pixels,
            frame_id,
            pts_us: 0,
            backend: DecoderBackend::FfmpegDynamic,
        })
    }
}

fn extract_plane(header: &AvFramePrefix, index: usize, rows: u32) -> Result<(&[u8], u32)> {
    let ptr = header.data[index];
    if ptr.is_null() {
        return Err(ClientCoreError::Codec(format!(
            "FFmpeg frame plane {index} pointer is null"
        )));
    }
    let linesize = header.linesize[index];
    if linesize <= 0 {
        return Err(ClientCoreError::Codec(format!(
            "FFmpeg frame plane {index} has non-positive linesize {linesize}"
        )));
    }
    let stride = u32::try_from(linesize)
        .map_err(|_| ClientCoreError::Codec("FFmpeg plane linesize overflow".to_owned()))?;
    let stride_usize = usize::try_from(stride)
        .map_err(|_| ClientCoreError::Codec("FFmpeg plane stride exceeds usize".to_owned()))?;
    let rows_usize = usize::try_from(rows)
        .map_err(|_| ClientCoreError::Codec("FFmpeg plane row count exceeds usize".to_owned()))?;
    let len = stride_usize
        .checked_mul(rows_usize)
        .ok_or_else(|| ClientCoreError::Codec("FFmpeg plane byte length overflow".to_owned()))?;
    // SAFETY: `header` came from a successful `avcodec_receive_frame` call, `ptr` is non-null,
    // `linesize` is positive, and FFmpeg guarantees `linesize * plane_height` readable bytes for
    // the lifetime of the frame reference prior to `av_frame_unref`.
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    Ok((slice, stride))
}

impl VideoDecoder for FfmpegDynamicDecoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.codec != self.codec {
            return Err(ClientCoreError::Unsupported(format!(
                "FfmpegDynamicDecoder configured for {:?}, got {:?}",
                self.codec, frame.codec
            )));
        }
        if frame.payload.is_empty() {
            return Ok(None);
        }
        if frame.payload.len() > MAX_ENCODED_PAYLOAD_BYTES {
            return Err(ClientCoreError::Codec(format!(
                "FFmpeg payload length {} exceeds safety ceiling",
                frame.payload.len()
            )));
        }
        if frame.width > 0 && frame.height > 0 {
            validate_dimensions(u32::from(frame.width), u32::from(frame.height))?;
        }
        let payload_len = c_int::try_from(frame.payload.len()).map_err(|_| {
            ClientCoreError::Codec("encoded payload length exceeds c_int".to_owned())
        })?;

        // Allocate a properly padded FFmpeg packet (`AV_INPUT_BUFFER_PADDING_SIZE` zero-filled).
        // SAFETY: `self.packet` is a valid allocated `AVPacket*`; `av_new_packet` allocates a
        // reference-counted buffer of `payload_len` bytes plus FFmpeg's required SIMD padding.
        let alloc_rc = unsafe { (self.api.av_new_packet)(self.packet.as_ptr(), payload_len) };
        if alloc_rc < 0 {
            return Err(ClientCoreError::Codec(format!(
                "av_new_packet failed with code {alloc_rc}"
            )));
        }

        // SAFETY: `av_new_packet` succeeded, so `pkt.data` points to at least `payload_len`
        // writable bytes that do not overlap `frame.payload`.
        unsafe {
            let pkt = &*self.packet.as_ptr();
            if pkt.data.is_null() {
                (self.api.av_packet_unref)(self.packet.as_ptr());
                return Err(ClientCoreError::Codec(
                    "av_new_packet produced null data pointer".to_owned(),
                ));
            }
            ptr::copy_nonoverlapping(frame.payload.as_ptr(), pkt.data, frame.payload.len());
        }

        // SAFETY: `self.ctx` and `self.packet` are valid initialized FFmpeg objects.
        let mut send_rc =
            unsafe { (self.api.avcodec_send_packet)(self.ctx.as_ptr(), self.packet.as_ptr()) };

        if send_rc == averror_eagain() {
            // Drain one pending frame if the decoder queue is full, then retry sending once.
            // SAFETY: `self.ctx` and `self.frame` are valid FFmpeg objects.
            unsafe {
                let _ = (self.api.avcodec_receive_frame)(self.ctx.as_ptr(), self.frame.as_ptr());
                (self.api.av_frame_unref)(self.frame.as_ptr());
                send_rc = (self.api.avcodec_send_packet)(self.ctx.as_ptr(), self.packet.as_ptr());
            }
        }

        // Always release our packet buffer reference immediately after `avcodec_send_packet`.
        // SAFETY: `self.packet` is exclusively owned by `self`.
        unsafe {
            (self.api.av_packet_unref)(self.packet.as_ptr());
        }

        if send_rc < 0 {
            return Err(ClientCoreError::Codec(format!(
                "avcodec_send_packet failed for {:?} with code {send_rc}",
                self.codec
            )));
        }

        // SAFETY: `self.ctx` and `self.frame` are valid initialized FFmpeg objects.
        let recv_rc =
            unsafe { (self.api.avcodec_receive_frame)(self.ctx.as_ptr(), self.frame.as_ptr()) };
        if recv_rc == averror_eagain() || recv_rc == AVERROR_EOF {
            return Ok(None);
        }
        if recv_rc < 0 {
            return Err(ClientCoreError::Codec(format!(
                "avcodec_receive_frame failed for {:?} with code {recv_rc}",
                self.codec
            )));
        }

        let result = self.copy_frame_to_rgba(frame.frame_id);
        // SAFETY: `self.frame` holds a valid frame reference returned by `avcodec_receive_frame`.
        unsafe {
            (self.api.av_frame_unref)(self.frame.as_ptr());
        }
        result.map(Some)
    }

    fn backend(&self) -> DecoderBackend {
        DecoderBackend::FfmpegDynamic
    }

    fn reset(&mut self) {
        // SAFETY: `self.ctx` is an open `AVCodecContext*` exclusively owned by `self`.
        unsafe {
            (self.api.avcodec_flush_buffers)(self.ctx.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    use super::*;

    #[test]
    fn missing_ffmpeg_library_returns_unsupported_cleanly() {
        let err = FfmpegLibrary::load_from_paths(
            "libavcodec_nonexistent_selkies_test.so.999",
            "libavutil_nonexistent_selkies_test.so.999",
        )
        .expect_err("nonexistent FFmpeg library must fail");
        assert!(
            matches!(err, ClientCoreError::Unsupported(_)),
            "expected Unsupported, got {err:?}"
        );
    }

    #[test]
    fn system_ffmpeg_probe_and_h264_decode_when_installed() {
        let Ok(info) = probe_ffmpeg() else {
            // Host has no system FFmpeg shared library installed; absence must be clean.
            assert!(available_codecs().is_empty());
            return;
        };

        assert!(!info.avcodec_library.is_empty());
        assert!(!info.avutil_library.is_empty());
        assert!(info.avcodec_version > 0);
        assert!(info.avutil_version > 0);

        if !info.codecs.contains(&VideoCodec::H264) {
            return;
        }

        let (w, h) = (64usize, 48usize);
        let mut encoder = Encoder::new().expect("openh264 encoder");
        let rgb = vec![140u8; w * h * 3];
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (w, h)));
        let bs = encoder.encode(&yuv).expect("encode h264").to_vec();

        let mut decoder = FfmpegDynamicDecoder::new(VideoCodec::H264).expect("ffmpeg h264");
        let frame = EncodedVideoFrame {
            codec: VideoCodec::H264,
            is_keyframe: true,
            is_anchor: true,
            frame_id: 42,
            stripe_y: 0,
            width: 64,
            height: 48,
            reference_frame_id: 0,
            payload: Bytes::from(bs),
        };
        let decoded = decoder
            .decode_video(&frame)
            .expect("ffmpeg decode")
            .expect("ffmpeg produced RGBA8 frame");
        assert_eq!(decoded.width, 64);
        assert_eq!(decoded.height, 48);
        assert_eq!(decoded.format, PixelFormat::Rgba8);
        assert_eq!(decoded.backend, DecoderBackend::FfmpegDynamic);
        assert_eq!(decoded.pixels.len(), 64 * 48 * 4);

        // Corrupt packet must not panic.
        let bad = EncodedVideoFrame {
            payload: Bytes::from_static(&[0x00, 0x00, 0x01, 0xFF, 0xAA, 0x55]),
            ..frame
        };
        let _ = decoder.decode_video(&bad);
        decoder.reset();
    }
}
