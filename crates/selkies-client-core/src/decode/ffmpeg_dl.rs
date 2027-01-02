/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Runtime `libloading` dynamic system FFmpeg (`libavcodec` + `libavutil`) video decoder.
//!
//! Selkies never statically links or compile-time links against FFmpeg so the native client
//! remains free of GPL/LGPL static-link obligations. Instead, this module probes the host's
//! shared libraries at runtime (`libavcodec.so.62` down to `.58`, `avcodec-62.dll`,
//! `libavcodec.dylib` paired with matching `libavutil`) and resolves only the ABI-stable prefix
//! fields of `AVPacket` and `AVFrame` (identical across FFmpeg 4 through 8) plus opaque C entry
//! points (`avcodec_find_decoder_by_name`, `avcodec_alloc_context3`, `avcodec_open2`,
//! `avcodec_send_packet`, `avcodec_receive_frame`, `av_packet_alloc`, `av_new_packet`,
//! `av_frame_alloc`). When no system FFmpeg shared library is installed, loading returns
//! [`ClientCoreError::Unsupported`] cleanly so callers fall back to built-in permissive decoders.

#[cfg(target_os = "linux")]
pub mod vaapi;

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Arc, OnceLock};

use libloading::Library;

use crate::decode::VideoDecoder;
use crate::decode::color::{Depth, PlaneLayout, Planes};
use crate::decode::frame::{
    DecodedFrame, DecoderBackend, HeldPlanes, MAX_ENCODED_PAYLOAD_BYTES, Picture,
    validate_dimensions,
};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// FFmpeg's names of the pixel formats its decoders give, whose numbers it does not promise.
const PIXEL_FORMATS: [(&CStr, PlaneLayout); 10] = [
    (c"yuv420p", layout(false, false, Depth::Eight)),
    (c"yuvj420p", layout(false, false, Depth::Eight)),
    (c"yuv444p", layout(true, false, Depth::Eight)),
    (c"yuvj444p", layout(true, false, Depth::Eight)),
    (c"nv12", layout(false, true, Depth::Eight)),
    (c"nv24", layout(true, true, Depth::Eight)),
    (c"yuv420p10le", layout(false, false, Depth::TenLow)),
    (c"yuv444p10le", layout(true, false, Depth::TenLow)),
    (c"p010le", layout(false, true, Depth::TenHigh)),
    (c"p410le", layout(true, true, Depth::TenHigh)),
];

const fn layout(full_color: bool, interleaved: bool, depth: Depth) -> PlaneLayout {
    PlaneLayout {
        full_color,
        interleaved,
        depth,
    }
}

/// The most threads a picture is decoded on.
const MAX_THREADS: usize = 8;

/// `AV_LOG_FATAL`
const LOG_FATAL: c_int = 8;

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

/// ABI-stable prefix of FFmpeg's `AVPacket` across libavcodec 58 to 62.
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

/// ABI-stable prefix of FFmpeg's `AVFrame` across libavutil 56 to 60.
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
type AvDictSetFn =
    unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type AvDictFreeFn = unsafe extern "C" fn(*mut *mut c_void);
type AvGetPixFmtFn = unsafe extern "C" fn(*const c_char) -> c_int;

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
    av_dict_set: AvDictSetFn,
    av_dict_free: AvDictFreeFn,
    /// The numbers this library has for [`PIXEL_FORMATS`].
    pixel_formats: Vec<(c_int, PlaneLayout)>,
    /// What decodes on a graphics card, where the library has it.
    #[cfg(target_os = "linux")]
    card: Option<vaapi::CardApi>,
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
            ("avcodec-62.dll", "avutil-60.dll"),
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
            ("libavcodec.62.dylib", "libavutil.60.dylib"),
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
            ("libavcodec.so.62", "libavutil.so.60"),
            ("libavcodec.so.61", "libavutil.so.59"),
            ("libavcodec.so.60", "libavutil.so.58"),
            ("libavcodec.so.59", "libavutil.so.57"),
            ("libavcodec.so.58", "libavutil.so.56"),
            ("libavcodec.so", "libavutil.so"),
        ]
    }
}

/// The FFmpeg decoders of each codec, the preferred first. Those of a graphics card are not among
/// them: they hold a frame back, and [`crate::decode::hardware`] has the card without that.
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

/// Opens the library `name` of Windows' own folder and no other: by its name alone the program's
/// folder is searched first, which for a program that was only downloaded is the downloads.
///
/// # Safety
/// As for [`Library::new`].
#[cfg(windows)]
pub(super) unsafe fn open_system(name: &str) -> std::result::Result<Library, libloading::Error> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
    // SAFETY: the caller's.
    unsafe { Library::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32) }.map(Into::into)
}

/// The file `name` in the first folder of `path`, written as `PATH` is, that has it. A folder that
/// is not named in full would be one of wherever the program was started, and is passed over.
#[cfg(any(windows, test))]
fn found_on(path: &std::ffi::OsStr, name: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(path)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(name))
        .find(|file| file.is_file())
}

/// Opens FFmpeg's library `name`. On Windows that is the one of a folder on the `PATH`, with what
/// it needs from beside itself or from the system, and never one that lies beside the program
/// ([`open_system`]).
///
/// # Safety
/// As for [`Library::new`].
unsafe fn open_ffmpeg(name: &str) -> std::result::Result<Library, String> {
    #[cfg(windows)]
    // SAFETY: the caller's.
    unsafe {
        open_on(&std::env::var_os("PATH").unwrap_or_default(), name)
    }
    #[cfg(not(windows))]
    // SAFETY: the caller's.
    unsafe { Library::new(name) }.map_err(|err| err.to_string())
}

/// [`open_ffmpeg`] for a `PATH` of `path`.
///
/// # Safety
/// As for [`Library::new`].
#[cfg(windows)]
unsafe fn open_on(path: &std::ffi::OsStr, name: &str) -> std::result::Result<Library, String> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
    };
    let file = found_on(path, name).ok_or("no folder on the PATH has it")?;
    let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
    // SAFETY: the caller's.
    unsafe { Library::load_with_flags(file, flags) }
        .map(Into::into)
        .map_err(|err| err.to_string())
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
        let avutil = unsafe { open_ffmpeg(avutil_path) }.map_err(|err| {
            ClientCoreError::Unsupported(format!("failed to load {avutil_path}: {err}"))
        })?;
        // SAFETY: Same rationale as `avutil` above; `libavutil` is already loaded first so
        // symbol resolution for `libavcodec` succeeds cleanly.
        let avcodec = unsafe { open_ffmpeg(avcodec_path) }.map_err(|err| {
            ClientCoreError::Unsupported(format!("failed to load {avcodec_path}: {err}"))
        })?;

        // SAFETY: the symbol has had this signature since it exists.
        let get_pix_fmt: AvGetPixFmtFn = unsafe { load_sym(&avutil, b"av_get_pix_fmt\0")? };
        // SAFETY: the names are NUL-terminated; one it does not know is a negative number.
        let number = |name: &CStr| unsafe { get_pix_fmt(name.as_ptr()) };
        let pixel_formats = PIXEL_FORMATS
            .iter()
            .map(|(name, layout)| (number(name), *layout))
            .filter(|(number, _)| *number >= 0)
            .collect();

        // What a card or a build lacks is asked and answered in words of our own.
        // SAFETY: the symbol has had this signature since it exists, and takes a number alone.
        unsafe {
            if let Ok(quiet) =
                load_sym::<unsafe extern "C" fn(c_int)>(&avutil, b"av_log_set_level\0")
            {
                quiet(LOG_FATAL);
            }
        }

        // SAFETY: Every symbol name below matches the official FFmpeg C API signature for
        // libavcodec 58 to 62 and libavutil 56 to 60, and both `Library` handles are stored inside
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
                av_dict_set: load_sym(&avutil, b"av_dict_set\0")?,
                av_dict_free: load_sym(&avutil, b"av_dict_free\0")?,
                pixel_formats,
                #[cfg(target_os = "linux")]
                card: vaapi::CardApi::load(&avutil).ok(),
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

/// The graphics card a decoder is handed, on the systems whose FFmpeg has one.
#[cfg(target_os = "linux")]
type Device = Arc<vaapi::Device>;
#[cfg(not(target_os = "linux"))]
type Device = std::convert::Infallible;

/// Opens the first usable `AVCodecContext` for `codec` from [`ffmpeg_decoder_names`], or FFmpeg's
/// own one for a graphics card.
fn open_decoder_context(
    api: &FfmpegApi,
    codec: VideoCodec,
    device: Option<&Device>,
) -> Result<(NonNull<AvCodecContext>, String)> {
    let mut found_any = false;
    let mut last_err = String::new();

    let names = match codec {
        VideoCodec::Av1 if device.is_some() => &[c"av1"],
        _ if device.is_some() => &ffmpeg_decoder_names(codec)[..1],
        _ => ffmpeg_decoder_names(codec),
    };
    for &name in names {
        // SAFETY: `name.as_ptr()` is a valid NUL-terminated static C string, and
        // `avcodec_find_decoder_by_name` returns either null or a static `AVCodec*`.
        let av_codec = unsafe { (api.avcodec_find_decoder_by_name)(name.as_ptr()) };
        if av_codec.is_null() {
            continue;
        }
        found_any = true;
        let label = name.to_string_lossy().into_owned();

        // SAFETY: `av_codec` is a non-null `AVCodec*` returned by `avcodec_find_decoder_by_name`.
        let ctx_raw = unsafe { (api.avcodec_alloc_context3)(av_codec) };
        let Some(ctx) = NonNull::new(ctx_raw) else {
            last_err = format!("avcodec_alloc_context3 returned null for {label}");
            log::debug!(target: "decode", "{last_err}; trying next candidate");
            continue;
        };

        // A frame in, a frame out: threads share a frame's slices and never take frames of their
        // own, each of which would come out a frame later.
        let threads = match device {
            Some(_) => 1,
            None => std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(MAX_THREADS),
        };
        let threads = CString::new(threads.to_string()).unwrap_or_default();
        let mut opts: *mut c_void = ptr::null_mut();
        for (key, value) in [
            (c"flags", c"+low_delay"),
            (c"thread_type", c"slice"),
            (c"threads", threads.as_c_str()),
        ] {
            // SAFETY: `opts` starts out null, as a dictionary does, and the strings end in NUL.
            unsafe {
                (api.av_dict_set)(&raw mut opts, key.as_ptr(), value.as_ptr(), 0);
            }
        }

        #[cfg(target_os = "linux")]
        if let Some(device) = device {
            let extra = (c"extra_hw_frames".as_ptr(), vaapi::EXTRA_SURFACES.as_ptr());
            // SAFETY: as above.
            unsafe { (api.av_dict_set)(&raw mut opts, extra.0, extra.1, 0) };
            if let Err(err) = device.give(ctx) {
                let mut ctx = ctx.as_ptr();
                // SAFETY: both were made above and are not used again.
                unsafe {
                    (api.av_dict_free)(&raw mut opts);
                    (api.avcodec_free_context)(&raw mut ctx);
                }
                return Err(err);
            }
        }

        // SAFETY: `ctx` and `av_codec` are valid pointers; `opts` is a valid AVDictionary**.
        let open_rc = unsafe { (api.avcodec_open2)(ctx.as_ptr(), av_codec, &raw mut opts) };
        // SAFETY: `av_dict_free` safely releases any remaining unconsumed dictionary entries.
        unsafe {
            (api.av_dict_free)(&raw mut opts);
        }
        if open_rc < 0 {
            let mut ctx_ptr = ctx.as_ptr();
            // SAFETY: `ctx_ptr` was allocated by `avcodec_alloc_context3` and is not used again.
            unsafe {
                (api.avcodec_free_context)(&raw mut ctx_ptr);
            }
            last_err = format!("avcodec_open2 failed for {label} ({codec:?}) with code {open_rc}");
            log::debug!(target: "decode", "{last_err}; trying next candidate");
            continue;
        }

        log::info!(
            target: "decode",
            "opened FFmpeg decoder {label} for {codec:?}"
        );
        return Ok((ctx, label));
    }

    if !found_any {
        return Err(ClientCoreError::Unsupported(format!(
            "system FFmpeg has no decoder for codec {codec:?}"
        )));
    }
    Err(ClientCoreError::Codec(last_err))
}

/// Dynamic runtime FFmpeg video decoder for H.264, H.265, VP8, VP9, and AV1.
///
/// All FFmpeg objects (`AVCodecContext`, `AVPacket`, `AVFrame`) are freed deterministically in
/// [`Drop`] before the underlying `Arc<FfmpegApi>` releases its library handles.
pub struct FfmpegDynamicDecoder {
    codec: VideoCodec,
    decoder_name: String,
    ctx: NonNull<AvCodecContext>,
    packet: NonNull<AvPacketPrefix>,
    frame: NonNull<AvFramePrefix>,
    device: Option<Device>,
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
            .field("decoder_name", &self.decoder_name)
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
    /// Skips candidates whose `avcodec_open2` fails.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] if `codec` is not supported by `lib`, or
    /// [`ClientCoreError::Codec`] if every matching candidate fails context initialization.
    pub fn with_library(lib: FfmpegLibrary, codec: VideoCodec) -> Result<Self> {
        Self::on(lib, codec, None)
    }

    /// A decoder on the graphics card, or on the processor without one.
    fn on(lib: FfmpegLibrary, codec: VideoCodec, device: Option<Device>) -> Result<Self> {
        let api = lib.api;
        let (ctx, decoder_name) = open_decoder_context(&api, codec, device.as_ref())?;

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
            decoder_name,
            ctx,
            packet,
            frame,
            device,
            api,
        })
    }

    fn decode_payload_once(
        &mut self,
        frame_id: u16,
        payload: &[u8],
    ) -> Result<Option<DecodedFrame>> {
        let payload_len = c_int::try_from(payload.len()).map_err(|_| {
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
        // writable bytes that do not overlap `payload`.
        unsafe {
            let pkt = &*self.packet.as_ptr();
            if pkt.data.is_null() {
                (self.api.av_packet_unref)(self.packet.as_ptr());
                return Err(ClientCoreError::Codec(
                    "av_new_packet produced null data pointer".to_owned(),
                ));
            }
            ptr::copy_nonoverlapping(payload.as_ptr(), pkt.data, payload.len());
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
                "avcodec_send_packet failed for {} ({:?}) with code {send_rc}",
                self.decoder_name, self.codec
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
                "avcodec_receive_frame failed for {} ({:?}) with code {recv_rc}",
                self.decoder_name, self.codec
            )));
        }

        let mut held = HeldFrame::empty(&self.api)?;
        std::mem::swap(&mut self.frame, &mut held.frame);
        #[cfg(target_os = "linux")]
        if self.device.is_some() {
            return vaapi::picture(held, frame_id).map(Some);
        }
        held.checked()?.into_picture(frame_id).map(Some)
    }
}

/// A picture in FFmpeg's own buffer, which goes back to the decoder's pool with it.
struct HeldFrame {
    frame: NonNull<AvFramePrefix>,
    api: Arc<FfmpegApi>,
    size: (u32, u32),
    layout: PlaneLayout,
}

// SAFETY: the frame is this one's alone, nothing writes to it, and the count of who holds its
// buffers is kept with atomic operations.
unsafe impl Send for HeldFrame {}
// SAFETY: as above.
unsafe impl Sync for HeldFrame {}

impl Drop for HeldFrame {
    fn drop(&mut self) {
        let mut frame = self.frame.as_ptr();
        // SAFETY: the frame came of `av_frame_alloc` and is freed once.
        unsafe { (self.api.av_frame_free)(&raw mut frame) };
    }
}

impl HeldFrame {
    fn empty(api: &Arc<FfmpegApi>) -> Result<Self> {
        // SAFETY: it takes nothing and gives an empty frame, or null without memory for one.
        let frame = NonNull::new(unsafe { (api.av_frame_alloc)() })
            .ok_or_else(|| ClientCoreError::Codec("no memory for a frame".to_owned()))?;
        Ok(Self {
            frame,
            api: Arc::clone(api),
            size: (0, 0),
            layout: PlaneLayout::default(),
        })
    }

    /// The frame with its size and layout read, where they are ones this program knows.
    fn checked(mut self) -> Result<Self> {
        // SAFETY: `avcodec_receive_frame` filled the frame.
        let header = unsafe { self.frame.as_ref() };
        let side = |side: c_int| u32::try_from(side).unwrap_or(0);
        self.size = (side(header.width), side(header.height));
        validate_dimensions(self.size.0, self.size.1)?;
        let mut known = self.api.pixel_formats.iter();
        self.layout = known
            .find(|(number, _)| *number == header.format)
            .map(|(_, layout)| *layout)
            .ok_or_else(|| {
                ClientCoreError::Codec(format!("a pixel format of FFmpeg's: {}", header.format))
            })?;
        self.planes().check()?;
        Ok(self)
    }

    fn into_picture(self, frame_id: u16) -> Result<DecodedFrame> {
        let (size, held) = (self.size, Picture::Planes(Box::new(self)));
        DecodedFrame::new(size, frame_id, DecoderBackend::FfmpegDynamic, held)
    }
}

impl HeldPlanes for HeldFrame {
    fn planes(&self) -> Planes<'_> {
        // SAFETY: the frame lives as long as this does.
        let header = unsafe { self.frame.as_ref() };
        let mut planes = Planes {
            width: self.size.0,
            height: self.size.1,
            layout: self.layout,
            planes: [(&[], 0); 3],
        };
        for index in 0..3 {
            let rows = planes.extent(index).1;
            planes.planes[index] = extract_plane(header, index, rows);
        }
        planes
    }
}

/// Plane `index` of a frame FFmpeg gave, and the bytes from one of its rows to the next; empty
/// where it has none.
fn extract_plane(header: &AvFramePrefix, index: usize, rows: u32) -> (&[u8], usize) {
    let start = header.data[index];
    let stride = usize::try_from(header.linesize[index]).unwrap_or(0);
    let length = stride.saturating_mul(rows as usize);
    if start.is_null() || length == 0 || length > isize::MAX as usize {
        return (&[], 0);
    }
    // SAFETY: the frame came of `avcodec_receive_frame`, which gives every plane its rows of
    // `linesize` bytes, and holds them as long as the frame.
    (unsafe { std::slice::from_raw_parts(start, length) }, stride)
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

        self.decode_payload_once(frame.frame_id, &frame.payload)
    }

    fn backend(&self) -> DecoderBackend {
        if self.device.is_some() {
            DecoderBackend::HardwareVaapi
        } else {
            DecoderBackend::FfmpegDynamic
        }
    }

    fn decoder_label(&self) -> String {
        #[cfg(target_os = "linux")]
        if let Some(device) = &self.device {
            return device.label();
        }
        self.decoder_name.clone()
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
    fn a_library_is_looked_for_in_the_folders_that_are_named_in_full() {
        let root = std::env::temp_dir().join(format!("selkies-path-{}", std::process::id()));
        let (empty, has) = (root.join("empty"), root.join("has"));
        for folder in [&empty, &has] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(has.join("a.dll"), b"").unwrap();
        let path = |folders: &[&std::path::Path]| std::env::join_paths(folders).unwrap();
        let all = path(&[".".as_ref(), &empty, &has]);
        assert_eq!(found_on(&all, "a.dll"), Some(has.join("a.dll")));
        assert_eq!(found_on(&all, "b.dll"), None);
        let here = std::fs::read_dir(".").unwrap().flatten();
        for file in here.filter(|entry| entry.path().is_file()) {
            let name = file.file_name();
            assert_eq!(
                found_on(&path(&[".".as_ref()]), &name.to_string_lossy()),
                None
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The ordinary search takes a library beside the program; neither way of ours does.
    #[cfg(windows)]
    #[test]
    fn a_library_beside_the_program_is_not_loaded() {
        let name = "selkies_client_planted.dll";
        let planted = std::env::current_exe().unwrap().with_file_name(name);
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let system = system.join("System32");
        std::fs::copy(system.join("version.dll"), &planted).unwrap();
        // Cargo puts the program's own folder on the PATH of a test, which a user's has not.
        let path = system.as_os_str();
        // SAFETY: a library of the system's, which does nothing as it is loaded.
        unsafe {
            assert!(open_system(name).is_err() && open_on(path, name).is_err());
            drop(Library::new(name).expect("the ordinary search"));
            drop(open_system("version.dll").expect("the system's"));
            drop(open_on(path, "version.dll").expect("one of a folder on the PATH"));
        }
        std::fs::remove_file(planted).unwrap();
    }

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
        let mut decoder = FfmpegDynamicDecoder::new(VideoCodec::H264).expect("ffmpeg h264");
        println!("FfmpegDynamicDecoder opened: {}", decoder.decoder_label());

        let mut decoded = None;
        let mut last_frame = None;
        for idx in 0u16..4 {
            let shade = u8::try_from(120 + idx * 10).unwrap_or(140);
            let rgb = vec![shade; w * h * 3];
            let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (w, h)));
            let bs = encoder.encode(&yuv).expect("encode h264").to_vec();
            let frame = EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: idx == 0,
                is_anchor: idx == 0,
                frame_id: 42 + idx,
                stripe_y: 0,
                width: 64,
                height: 48,
                reference_frame_id: 0,
                payload: Bytes::from(bs),
                chop: None,
            };
            if let Some(out) = decoder.decode_video(&frame).expect("ffmpeg decode") {
                decoded = Some(out);
                last_frame = Some(frame);
                break;
            }
            last_frame = Some(frame);
        }
        let decoded = decoded.expect("ffmpeg produced RGBA8 frame from IDR+P sequence");
        let frame = last_frame.expect("at least one encoded frame");
        assert_eq!(decoded.width, 64);
        assert_eq!(decoded.height, 48);
        assert_eq!(decoded.backend, DecoderBackend::FfmpegDynamic);
        assert_eq!(decoded.pixels().len(), 64 * 48 * 4);
        // Corrupt packet must not panic.
        let bad = EncodedVideoFrame {
            payload: Bytes::from_static(&[0x00, 0x00, 0x01, 0xFF, 0xAA, 0x55]),
            ..frame
        };
        let _ = decoder.decode_video(&bad);
        decoder.reset();
    }
}
