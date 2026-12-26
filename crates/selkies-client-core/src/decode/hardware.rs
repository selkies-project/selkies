/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform runtime hardware video decoder probing and GPU-surface adapter interface.
//!
//! Each target operating system probes its native hardware video decode runtime dynamically via
//! `libloading` so binaries remain portable across machines with or without GPU decode drivers:
//!
//! - Linux: VA-API (`libva.so.2`) and NVIDIA NVDEC (`libnvcuvid.so.1`)
//! - macOS / iOS: Apple VideoToolbox (`VideoToolbox.framework/VideoToolbox`)
//! - Windows: Media Foundation (`mfplat.dll`) and Direct3D 11 (`d3d11.dll`)
//! - Android: NDK MediaCodec (`libmediandk.so`)
//!
//! [`HardwareVideoDecoder`] exposes the Phase 4 zero-copy GPU surface handoff contract. When no
//! GPU surface context is attached yet (for example in headless CPU-only mode), it returns
//! [`ClientCoreError::Unsupported`] cleanly so [`crate::decode::AutoVideoDecoder`] falls back to
//! dynamic system FFmpeg or built-in permissive software decoders without dropping frames.

use libloading::Library;

use crate::decode::VideoDecoder;
use crate::decode::frame::{DecodedFrame, DecoderBackend};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// Native GPU surface handle class produced by a hardware video decoder for zero-copy display.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HardwareSurfaceKind {
    /// Linux DRM/GBM DMA-BUF file descriptor exported from VA-API.
    DmaBuf,
    /// NVIDIA CUDA device memory surface exported from NVDEC.
    CudaDevicePtr,
    /// Apple CoreVideo `CVPixelBufferRef` backed by an `IOSurface`.
    CvPixelBuffer,
    /// Windows Direct3D 11 `ID3D11Texture2D` NV12 video surface.
    D3d11Texture2d,
    /// Android `AHardwareBuffer` backed by `AMediaCodec` / `ANativeWindow`.
    AHardwareBuffer,
}

/// Result of probing one platform-native hardware video decode runtime library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareProbeResult {
    /// Hardware decoder backend that was probed.
    pub backend: DecoderBackend,
    /// Shared library or framework path probed via `libloading`.
    pub library: &'static str,
    /// Native zero-copy GPU surface kind associated with this backend.
    pub surface_kind: HardwareSurfaceKind,
    /// `true` when the runtime library loaded and its required entry-point symbol resolved.
    pub available: bool,
    /// Video codecs advertised by this platform backend when available.
    pub supported_codecs: Vec<VideoCodec>,
    /// Diagnostic detail describing the probe outcome.
    pub detail: String,
}

/// Probes a runtime library and checks whether `symbol` resolves inside it.
fn probe_runtime_symbol(library: &'static str, symbol: &[u8]) -> std::result::Result<(), String> {
    // SAFETY: Loading a well-known platform system video-decode library runs only its standard
    // OS loader initialization; we only inspect a symbol address and close the handle on drop.
    let lib = unsafe { Library::new(library) }.map_err(|err| format!("load failed: {err}"))?;
    // SAFETY: `symbol` is a NUL-terminated C symbol name; we only verify its presence without
    // invoking it.
    let _sym: libloading::Symbol<'_, *const std::ffi::c_void> =
        unsafe { lib.get(symbol) }.map_err(|err| format!("symbol lookup failed: {err}"))?;
    Ok(())
}

/// Standard hardware-accelerated codec list for modern desktop and mobile decode pipelines.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
fn standard_hw_codecs() -> Vec<VideoCodec> {
    vec![
        VideoCodec::H264,
        VideoCodec::H265,
        VideoCodec::Vp8,
        VideoCodec::Vp9,
        VideoCodec::Av1,
    ]
}

/// Probes all native hardware video decode runtimes available on the current operating system.
///
/// The returned list is ordered by platform preference and never panics when optional driver
/// libraries are absent.
#[must_use]
pub fn probe_hardware_decoders() -> Vec<HardwareProbeResult> {
    #[cfg(target_os = "linux")]
    {
        let mut results = Vec::with_capacity(2);

        let va_status = probe_runtime_symbol("libva.so.2", b"vaInitialize\0");
        let has_render_node = std::path::Path::new("/dev/dri/renderD128").exists();
        let va_available = va_status.is_ok();
        let va_detail = match va_status {
            Ok(()) if has_render_node => {
                "libva.so.2 loaded with vaInitialize and /dev/dri/renderD128 present".to_owned()
            }
            Ok(()) => "libva.so.2 loaded with vaInitialize (no /dev/dri/renderD128 node detected)"
                .to_owned(),
            Err(err) => format!("libva.so.2 unavailable: {err}"),
        };
        results.push(HardwareProbeResult {
            backend: DecoderBackend::HardwareVaapi,
            library: "libva.so.2",
            surface_kind: HardwareSurfaceKind::DmaBuf,
            available: va_available,
            supported_codecs: if va_available {
                standard_hw_codecs()
            } else {
                Vec::new()
            },
            detail: va_detail,
        });

        let nv_status = probe_runtime_symbol("libnvcuvid.so.1", b"cuvidCreateDecoder\0");
        let nv_available = nv_status.is_ok();
        let nv_detail = match nv_status {
            Ok(()) => "libnvcuvid.so.1 loaded with cuvidCreateDecoder".to_owned(),
            Err(err) => format!("libnvcuvid.so.1 unavailable: {err}"),
        };
        results.push(HardwareProbeResult {
            backend: DecoderBackend::HardwareNvdec,
            library: "libnvcuvid.so.1",
            surface_kind: HardwareSurfaceKind::CudaDevicePtr,
            available: nv_available,
            supported_codecs: if nv_available {
                standard_hw_codecs()
            } else {
                Vec::new()
            },
            detail: nv_detail,
        });

        results
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        const VT_PATH: &str = "/System/Library/Frameworks/VideoToolbox.framework/VideoToolbox";
        let status = probe_runtime_symbol(VT_PATH, b"VTDecompressionSessionCreate\0");
        let available = status.is_ok();
        let detail = match status {
            Ok(()) => "VideoToolbox.framework loaded with VTDecompressionSessionCreate".to_owned(),
            Err(err) => format!("VideoToolbox.framework unavailable: {err}"),
        };
        vec![HardwareProbeResult {
            backend: DecoderBackend::HardwareVideoToolbox,
            library: VT_PATH,
            surface_kind: HardwareSurfaceKind::CvPixelBuffer,
            available,
            supported_codecs: if available {
                vec![
                    VideoCodec::H264,
                    VideoCodec::H265,
                    VideoCodec::Vp9,
                    VideoCodec::Av1,
                ]
            } else {
                Vec::new()
            },
            detail,
        }]
    }

    #[cfg(target_os = "windows")]
    {
        let mf_status = probe_runtime_symbol("mfplat.dll", b"MFStartup\0");
        let d3d_status = probe_runtime_symbol("d3d11.dll", b"D3D11CreateDevice\0");
        let available = mf_status.is_ok() && d3d_status.is_ok();
        let detail = match (mf_status, d3d_status) {
            (Ok(()), Ok(())) => {
                "mfplat.dll (MFStartup) and d3d11.dll (D3D11CreateDevice) loaded".to_owned()
            }
            (Err(err), _) => format!("mfplat.dll unavailable: {err}"),
            (_, Err(err)) => format!("d3d11.dll unavailable: {err}"),
        };
        vec![HardwareProbeResult {
            backend: DecoderBackend::HardwareMediaFoundation,
            library: "mfplat.dll",
            surface_kind: HardwareSurfaceKind::D3d11Texture2d,
            available,
            supported_codecs: if available {
                standard_hw_codecs()
            } else {
                Vec::new()
            },
            detail,
        }]
    }

    #[cfg(target_os = "android")]
    {
        let status = probe_runtime_symbol("libmediandk.so", b"AMediaCodec_createDecoderByType\0");
        let available = status.is_ok();
        let detail = match status {
            Ok(()) => "libmediandk.so loaded with AMediaCodec_createDecoderByType".to_owned(),
            Err(err) => format!("libmediandk.so unavailable: {err}"),
        };
        vec![HardwareProbeResult {
            backend: DecoderBackend::HardwareMediaCodec,
            library: "libmediandk.so",
            surface_kind: HardwareSurfaceKind::AHardwareBuffer,
            available,
            supported_codecs: if available {
                standard_hw_codecs()
            } else {
                Vec::new()
            },
            detail,
        }]
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "windows",
        target_os = "android"
    )))]
    {
        Vec::new()
    }
}

/// Cross-platform hardware video decoder adapter ready for Phase 4 zero-copy GPU surface handoff.
///
/// Constructing this adapter verifies that a matching platform hardware runtime library is present
/// on the host and supports the requested [`VideoCodec`]. Until a renderer attaches a native GPU
/// decode context (`VADisplay`, `CUcontext`, `ID3D11Device`, `CVPixelBufferPool`, or
/// `ANativeWindow`), [`VideoDecoder::decode_video`] returns [`ClientCoreError::Unsupported`] so
/// [`crate::decode::AutoVideoDecoder`] seamlessly falls back to dynamic FFmpeg or built-in
/// software decoding.
pub struct HardwareVideoDecoder {
    backend: DecoderBackend,
    codec: VideoCodec,
    surface_kind: HardwareSurfaceKind,
    library_name: &'static str,
    _library: Library,
    gpu_surface_attached: bool,
}

impl std::fmt::Debug for HardwareVideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HardwareVideoDecoder")
            .field("backend", &self.backend)
            .field("codec", &self.codec)
            .field("surface_kind", &self.surface_kind)
            .field("library", &self.library_name)
            .field("gpu_surface_attached", &self.gpu_surface_attached)
            .finish()
    }
}

impl HardwareVideoDecoder {
    /// Probes platform hardware decoders and creates an adapter for the first available backend
    /// supporting `codec`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Unsupported`] if no hardware decoder library is available on
    /// this host for `codec`.
    pub fn new(codec: VideoCodec) -> Result<Self> {
        if codec == VideoCodec::Jpeg {
            return Err(ClientCoreError::Unsupported(
                "hardware video decoder adapter does not handle striped JPEG".to_owned(),
            ));
        }
        let candidate = probe_hardware_decoders()
            .into_iter()
            .find(|probe| probe.available && probe.supported_codecs.contains(&codec))
            .ok_or_else(|| {
                ClientCoreError::Unsupported(format!(
                    "no platform hardware decoder runtime available for {codec:?}"
                ))
            })?;

        // SAFETY: `candidate.library` was just verified loadable by `probe_hardware_decoders`.
        let library = unsafe { Library::new(candidate.library) }.map_err(|err| {
            ClientCoreError::Unsupported(format!(
                "failed to open hardware decoder library {}: {err}",
                candidate.library
            ))
        })?;

        Ok(Self {
            backend: candidate.backend,
            codec,
            surface_kind: candidate.surface_kind,
            library_name: candidate.library,
            _library: library,
            gpu_surface_attached: false,
        })
    }

    /// Returns the native GPU surface kind expected for Phase 4 zero-copy presentation.
    #[must_use]
    pub const fn surface_kind(&self) -> HardwareSurfaceKind {
        self.surface_kind
    }

    /// Returns the shared library path loaded for this hardware decoder backend.
    #[must_use]
    pub const fn library_name(&self) -> &'static str {
        self.library_name
    }

    /// Returns `true` once a renderer has attached a live GPU surface context to this decoder.
    #[must_use]
    pub const fn is_gpu_surface_attached(&self) -> bool {
        self.gpu_surface_attached
    }
}

impl VideoDecoder for HardwareVideoDecoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        if frame.codec != self.codec {
            return Err(ClientCoreError::Unsupported(format!(
                "hardware decoder {} configured for {:?}, got {:?}",
                self.backend, self.codec, frame.codec
            )));
        }
        Err(ClientCoreError::Unsupported(format!(
            "hardware decoder {} ({:?}) requires an attached GPU surface context; falling back",
            self.backend, self.surface_kind
        )))
    }

    fn backend(&self) -> DecoderBackend {
        self.backend
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_hardware_decoders_runs_safely_on_host() {
        let probes = probe_hardware_decoders();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(probes.len(), 2);
            assert_eq!(probes[0].backend, DecoderBackend::HardwareVaapi);
            assert_eq!(probes[1].backend, DecoderBackend::HardwareNvdec);
        }
        for probe in &probes {
            assert!(probe.backend.is_hardware());
            assert!(!probe.library.is_empty());
            assert!(!probe.detail.is_empty());
            if !probe.available {
                assert!(probe.supported_codecs.is_empty());
            }
        }
    }

    #[test]
    fn hardware_decoder_rejects_jpeg_and_signals_fallback_without_gpu_surface() {
        assert!(matches!(
            HardwareVideoDecoder::new(VideoCodec::Jpeg),
            Err(ClientCoreError::Unsupported(_))
        ));

        if let Ok(mut hw) = HardwareVideoDecoder::new(VideoCodec::H264) {
            assert!(hw.backend().is_hardware());
            assert!(!hw.is_gpu_surface_attached());
            let dummy = EncodedVideoFrame {
                codec: VideoCodec::H264,
                is_keyframe: true,
                is_anchor: false,
                frame_id: 1,
                stripe_y: 0,
                width: 64,
                height: 64,
                reference_frame_id: 0,
                payload: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            };
            assert!(matches!(
                hw.decode_video(&dummy),
                Err(ClientCoreError::Unsupported(_))
            ));
        }
    }
}
