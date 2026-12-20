/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Windows desktop capture: Windows.Graphics.Capture hands each frame of the selected monitor
//! to the encoder as a D3D11 texture. On an NVIDIA device NVENC encodes that texture in place
//! on the device the capture runs on, so the encoded bitstream is the only thing that reaches
//! the CPU. CPU encoding requested by the settings, or required by an unavailable NVENC driver
//! or session, instead reads the texture through one staging texture into packed BGRA rows and
//! runs the shared pixelflux x264/OpenH264 pipeline. AMD and Intel devices still capture through
//! their D3D11 hardware; WARP is the renderer only where no hardware D3D11 device can be created.
//! The cursor is never composited into the frames: an indirect display does not render it
//! there, so clients draw it themselves from the shape updates the input side sends.
//!
//! The frames come from a free-threaded capture frame pool, which needs no dispatcher and
//! hands out one [`ID3D11Texture2D`] per frame it has buffered. The pool cycles a few textures,
//! so NVENC registers each one the first time it sees it and keeps the registration for the
//! session, cached by the texture's interface pointer; the frame is held for the encode and
//! released after, never copied on the hardware path. Windows.Graphics.Capture delivers a frame
//! only when the screen changed, so a still screen delivers nothing at all — the loop polls
//! briefly and waits — and it delivers the first frame the moment `StartCapture` runs, so a
//! fresh capture always opens with a frame to encode as an IDR. A pool that has no frame
//! reports that through a null result that reaches the projection as `HRESULT(0)`, which is
//! how an empty pool is told apart from a failed one.
//!
//! The encoder is an NVENC session bound to the capture's D3D11 device
//! (`NV_ENC_DEVICE_TYPE_DIRECTX`) at the settings' codec (H.264, HEVC or AV1; VP8, VP9,
//! JPEG, 10-bit and full-color requests take the software pipeline instead), tuned for
//! end-to-end latency: preset P4 under the
//! ultra-low-latency tuning, no B-frames (`frameIntervalP` 1), no lookahead, no reorder
//! delay, and repeated parameter sets so every IDR carries them and a decoder that joins
//! the stream at any frame decodes the first keyframe it receives without waiting for one
//! that carries them. The rate is CBR at the settings' bitrate; the GOP is the settings'
//! keyframe interval, or infinite (IDRs only on demand, through [`Controls::force_idr`])
//! where the settings name none.
//!
//! Everything COM and NVENC this module touches is created, used, and released on the one
//! capture thread [`run_capture`] runs on; the handles it returns to the rest of the crate
//! are plain atomics, so nothing unsafe crosses a thread boundary.

// The NVENC entry points are called through function pointers resolved at runtime, so the
// safety contract is carried by the function signatures rather than by a block around each
// call.
#![allow(unsafe_op_in_unsafe_fn)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use libloading::Library;
use nvcodec_sys::*;

use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::BOOL;
use windows::core::{IInspectable, Interface, PCWSTR, factory};

use crate::CaptureSettings;
use crate::encoders::codec::{Codec, FRAME_DELTA, FRAME_INTRA, FRAME_KEY, push_video_header};
use crate::encoders::frame_rate::FrameRate;
use crate::encoders::reference::Reference;
use crate::encoders::software::{EncodedStripe, FrameTiming};

pub(crate) mod computer_use;
mod geometry;
mod scale;
mod software;

use geometry::{Geometry, Size};
use software::SoftwareEncoder;

/// How long the capture loop sleeps when the frame pool holds no frame: the screen has not
/// changed, so nothing is due but the next poll.
const IDLE_POLL: Duration = Duration::from_millis(1);

/// The bitrate a capture serves (kbps) where the settings name none.
const DEFAULT_BITRATE_KBPS: i32 = 8000;

/// The CBR target the settings name, as bits per second.
fn bitrate_bps(settings: &CaptureSettings) -> u32 {
    (if settings.video_bitrate_kbps > 0 {
        settings.video_bitrate_kbps
    } else {
        DEFAULT_BITRATE_KBPS
    }) as u32
        * 1000
}

/// The GOP length in frames the settings name, over the rate the encoder runs at: the
/// keyframe interval in seconds, or infinite where the settings keep the GOP open.
fn gop_frames(settings: &CaptureSettings) -> u32 {
    if settings.keyframe_interval_s > 0.0 {
        (settings.keyframe_interval_s * FrameRate::of(settings.target_fps).fps())
            .round()
            .max(1.0) as u32
    } else {
        NVENC_INFINITE_GOPLENGTH
    }
}

/// Cross-thread controls for a running capture: the atomics the owning `ScreenCapture` sets
/// from its own thread and the capture loop reads at the top of each iteration. It exists so
/// nothing unsafe crosses the thread boundary; the COM and NVENC state the loop owns stays
/// on the capture thread.
///
/// 1. **Lifecycle**: `stop` ends the capture loop, which tears the NVENC session down on its
///    way out; `force_idr` requests an on-demand keyframe on the next encoded frame.
pub struct Controls {
    pub stop: AtomicBool,
    pub force_idr: AtomicBool,
    /// The capture, encoder, and current frame-geometry report for this session.
    pub report: Arc<crate::report::StreamReport>,
    /// The native monitor's width and height before fitting, used to return pointer coordinates
    /// from the encoded frame's pixels to native desktop pixels.
    pub source_width: AtomicI32,
    pub source_height: AtomicI32,
    /// The current encoder's fitted output width and height in video pixels.
    ///
    /// These are measured from the native capture geometry, not inferred from the requested
    /// viewport. Clients use them to restore input coordinates after display fitting.
    pub output_width: AtomicI32,
    pub output_height: AtomicI32,
    /// FPS as `f64::to_bits`, read only on the capture thread after `rate_dirty`.
    pub fps_bits: AtomicU64,
    pub bitrate_kbps: AtomicI32,
    pub link_kbps: AtomicI32,
    pub vbv_multiplier_milli: AtomicI32,
    pub rate_dirty: AtomicBool,
    /// The latest display tunables payload, replaced wholesale between capture jobs.
    pub tunables: Mutex<Option<crate::LiveTunables>>,
    pub tunables_dirty: AtomicBool,
}

impl Default for Controls {
    fn default() -> Self {
        Self::new()
    }
}

impl Controls {
    pub fn new() -> Self {
        Self {
            report: crate::report::StreamReport::new("wgc"),
            stop: AtomicBool::new(false),
            force_idr: AtomicBool::new(false),
            source_width: AtomicI32::new(0),
            source_height: AtomicI32::new(0),
            output_width: AtomicI32::new(0),
            output_height: AtomicI32::new(0),
            fps_bits: AtomicU64::new(30.0f64.to_bits()),
            bitrate_kbps: AtomicI32::new(8_000),
            link_kbps: AtomicI32::new(0),
            vbv_multiplier_milli: AtomicI32::new(1_500),
            rate_dirty: AtomicBool::new(false),
            tunables: Mutex::new(None),
            tunables_dirty: AtomicBool::new(false),
        }
    }

    /// Publish the native source and fitted output selected by the capture and encoder setup.
    fn record_geometry(&self, geometry: &Geometry) {
        crate::report::source_dimensions(
            geometry.source.width as i32,
            geometry.source.height as i32,
        );
        crate::report::output_dimensions(
            geometry.output.width as i32,
            geometry.output.height as i32,
        );
        self.source_width
            .store(geometry.source.width as i32, Ordering::Relaxed);
        self.source_height
            .store(geometry.source.height as i32, Ordering::Relaxed);
        self.output_width
            .store(geometry.output.width as i32, Ordering::Relaxed);
        self.output_height
            .store(geometry.output.height as i32, Ordering::Relaxed);
    }

    /// Seed the shared controls with the values the session was opened with. Seeding is not a
    /// dirty update, so a fresh session does not re-open merely because it was configured already.
    fn seed(&self, settings: &CaptureSettings) {
        self.fps_bits
            .store(settings.target_fps.to_bits(), Ordering::Relaxed);
        self.bitrate_kbps
            .store(settings.video_bitrate_kbps, Ordering::Relaxed);
        self.vbv_multiplier_milli.store(
            (settings.video_vbv_multiplier * 1000.0).round() as i32,
            Ordering::Relaxed,
        );
        self.link_kbps
            .store(settings.video_link_kbps, Ordering::Relaxed);
        self.rate_dirty.store(false, Ordering::Release);
        self.tunables_dirty.store(false, Ordering::Release);
    }
}

/// COM as multithreaded for the thread, released when the guard drops. `S_FALSE` (the thread
/// already had an apartment) balances its own `CoUninitialize`; a mode conflict leaves the
/// caller's apartment alone. Every activation and interface call the capture makes — the
/// capture item, the frame pool, the session — is a COM call on this thread.
struct ComApartment {
    uninit: bool,
}

impl ComApartment {
    /// Bring the apartment up for this thread, or note that it could not.
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self { uninit: hr.is_ok() }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// One NVENC session (H.264, HEVC or AV1) on the capture's D3D11 device.
///
/// The session registers each frame-pool texture the first time it carries a frame, keyed by
/// its interface pointer, and keeps the registration (and a reference on the texture) for
/// its life: the pool cycles a few textures, so the map stays small and no texture is
/// registered twice. One bitstream buffer serves the strictly serial encode of this thread.
/// `_lib` keeps the driver library resident for the function pointers' life. Everything the
/// struct holds is created and released on the capture thread.
struct NvencDirectX {
    _lib: Library,
    funcs: Box<NV_ENCODE_API_FUNCTION_LIST>,
    session: *mut c_void,
    bitstream: NV_ENC_OUTPUT_PTR,
    width: u32,
    height: u32,
    /// The live settings and a self-owned encode configuration. Keeping these owned lets
    /// FPS, bitrate, and VBV retune the session in place without a dangling config pointer.
    settings: CaptureSettings,
    init_params: NV_ENC_INITIALIZE_PARAMS,
    config: NV_ENC_CONFIG,
    /// Each pool texture NVENC has registered: its interface pointer, the texture (held so
    /// the registration cannot outlive it), and the registered handle.
    registered: HashMap<*mut c_void, (ID3D11Texture2D, NV_ENC_REGISTERED_PTR)>,
}

/// Close an NVENC session whose open sequence has not yet been moved into [`NvencDirectX`].
/// This is what makes an initialization refusal safe to fall through to software encoding.
struct SessionGuard<'a> {
    funcs: &'a NV_ENCODE_API_FUNCTION_LIST,
    session: *mut c_void,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.funcs.nvEncDestroyEncoder.unwrap())(self.session);
        }
    }
}

impl NvencDirectX {
    /// Keep encoder state at a stable address for NVENC's configuration pointer. Live encoder
    /// calls follow `init_params.encodeConfig`, so boxing the state rebinds that pointer to the
    /// boxed configuration rather than retaining the address of the constructor's stack value.
    fn boxed(self) -> Box<Self> {
        let mut boxed = Box::new(self);
        boxed.init_params.encodeConfig = ptr::addr_of_mut!(boxed.config);
        boxed
    }

    /// Open the session on `device` for `width` x `height` at the settings' codec
    /// (H.264, HEVC or AV1), rate and GOP, and create its single bitstream buffer.
    ///
    /// The latency posture comes from the preset and tuning (P4, ultra-low-latency) plus the
    /// explicit no-B-frames, no-lookahead, no-reorder settings; `repeatSPSPPS` makes every
    /// IDR self-contained so a decoder joining at any frame decodes the first keyframe it
    /// receives; CBR runs at the settings' bitrate with the shared VBV policy
    /// ([`crate::encoders::vbv_bits`]).
    unsafe fn open(
        lib: Library,
        funcs: Box<NV_ENCODE_API_FUNCTION_LIST>,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        settings: &CaptureSettings,
    ) -> Result<Self, String> {
        let mut session_params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
            device: device.as_raw(),
            apiVersion: NVENCAPI_VERSION,
            ..Default::default()
        };
        let mut session: *mut c_void = ptr::null_mut();
        let status = (funcs.nvEncOpenEncodeSessionEx.unwrap())(&mut session_params, &mut session);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncOpenEncodeSessionEx: {status:?}"));
        }
        let guard = SessionGuard {
            funcs: &funcs,
            session,
        };

        let kbps = bitrate_bps(settings) / 1000;
        let vbv = crate::encoders::vbv_bits(
            kbps * 1000,
            settings.target_fps,
            settings.keyframe_interval_s,
            settings.video_vbv_multiplier,
        );
        let rate = FrameRate::of(settings.target_fps);
        let gop = gop_frames(settings);

        let mut preset = NV_ENC_PRESET_CONFIG {
            version: NV_ENC_PRESET_CONFIG_VER,
            presetCfg: NV_ENC_CONFIG {
                version: NV_ENC_CONFIG_VER,
                ..Default::default()
            },
            ..Default::default()
        };
        let codec_guid = nvenc_codec_guid(settings.codec)
            .ok_or_else(|| format!("NVENC has no engine for {:?}", settings.codec))?;
        let status = (funcs.nvEncGetEncodePresetConfigEx.unwrap())(
            session,
            codec_guid,
            NV_ENC_PRESET_P4_GUID,
            NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            &mut preset,
        );
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncGetEncodePresetConfigEx: {status:?}"));
        }
        let mut config = preset.presetCfg;
        config.frameIntervalP = 1;
        config.gopLength = gop;
        match settings.codec {
            Codec::H265 => config.encodeCodecConfig.hevcConfig.set_repeatSPSPPS(1),
            Codec::Av1 => config.encodeCodecConfig.av1Config.set_repeatSeqHdr(1),
            _ => config.encodeCodecConfig.h264Config.set_repeatSPSPPS(1),
        }
        config.rcParams.version = NV_ENC_RC_PARAMS_VER;
        config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
        config.rcParams.averageBitRate = kbps * 1000;
        config.rcParams.maxBitRate = kbps * 1000;
        config.rcParams.vbvBufferSize = vbv;
        config.rcParams.vbvInitialDelay = vbv;
        config.rcParams.set_zeroReorderDelay(1);
        config.rcParams.set_strictGOPTarget(1);
        config.rcParams.set_enableLookahead(0);
        config.rcParams.lookaheadDepth = 0;

        let mut init_params = NV_ENC_INITIALIZE_PARAMS {
            version: NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: codec_guid,
            presetGUID: NV_ENC_PRESET_P4_GUID,
            tuningInfo: NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            encodeWidth: width,
            encodeHeight: height,
            darWidth: width,
            darHeight: height,
            frameRateNum: rate.num,
            frameRateDen: rate.den,
            enablePTD: 1,
            encodeConfig: &mut config,
            maxEncodeWidth: width,
            maxEncodeHeight: height,
            ..Default::default()
        };
        let status = (funcs.nvEncInitializeEncoder.unwrap())(session, &mut init_params);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncInitializeEncoder: {status:?}"));
        }

        let mut bitstream = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        let status = (funcs.nvEncCreateBitstreamBuffer.unwrap())(session, &mut bitstream);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncCreateBitstreamBuffer: {status:?}"));
        }
        std::mem::forget(guard);
        let opened = Self {
            _lib: lib,
            funcs,
            session,
            bitstream: bitstream.bitstreamBuffer,
            width,
            height,
            settings: settings.clone(),
            init_params,
            config,
            registered: HashMap::new(),
        };
        let mut opened = opened;
        opened.init_params.encodeConfig = &mut opened.config;
        Ok(opened)
    }

    /// Encode one frame out of `texture`, registering it with NVENC the first time it
    /// appears, and return the bitstream bytes with the picture type the encoder says it
    /// produced. The texture is mapped for the encode and unmapped after, on every path.
    unsafe fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        force_idr: bool,
    ) -> Result<(Vec<u8>, NV_ENC_PIC_TYPE), String> {
        let key = texture.as_raw();
        let registered = match self.registered.get(&key) {
            Some((_, registered)) => *registered,
            None => {
                let mut reg = NV_ENC_REGISTER_RESOURCE {
                    version: NV_ENC_REGISTER_RESOURCE_VER,
                    resourceType: NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                    width: self.width,
                    height: self.height,
                    resourceToRegister: key,
                    bufferFormat: NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                    bufferUsage: NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
                    ..Default::default()
                };
                let status = (self.funcs.nvEncRegisterResource.unwrap())(self.session, &mut reg);
                if status != NVENCSTATUS::NV_ENC_SUCCESS {
                    return Err(format!("nvEncRegisterResource: {status:?}"));
                }
                let registered = reg.registeredResource;
                self.registered.insert(key, (texture.clone(), registered));
                crate::log::debug!(
                    "[Windows] registered a capture texture with NVENC ({} seen)",
                    self.registered.len()
                );
                registered
            }
        };
        let mut map = NV_ENC_MAP_INPUT_RESOURCE {
            version: NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: registered,
            ..Default::default()
        };
        let status = (self.funcs.nvEncMapInputResource.unwrap())(self.session, &mut map);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncMapInputResource: {status:?}"));
        }
        let input = map.mappedResource;
        let encoded = self.encode_mapped(input, force_idr);
        // The mapping is released whether the encode worked or not, so no registration is
        // left mapped over the session's teardown.
        let _ = (self.funcs.nvEncUnmapInputResource.unwrap())(self.session, input);
        encoded
    }

    /// Encode from an already-mapped input, locking the bitstream and copying it out.
    unsafe fn encode_mapped(
        &mut self,
        input: NV_ENC_INPUT_PTR,
        force_idr: bool,
    ) -> Result<(Vec<u8>, NV_ENC_PIC_TYPE), String> {
        let mut pic = NV_ENC_PIC_PARAMS {
            version: NV_ENC_PIC_PARAMS_VER,
            inputBuffer: input,
            bufferFmt: NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            inputWidth: self.width,
            inputHeight: self.height,
            outputBitstream: self.bitstream,
            pictureStruct: NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME,
            ..Default::default()
        };
        if force_idr {
            pic.encodePicFlags = NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32;
        }
        let status = (self.funcs.nvEncEncodePicture.unwrap())(self.session, &mut pic);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncEncodePicture: {status:?}"));
        }
        let mut lock = NV_ENC_LOCK_BITSTREAM {
            version: NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.bitstream,
            ..Default::default()
        };
        let status = (self.funcs.nvEncLockBitstream.unwrap())(self.session, &mut lock);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncLockBitstream: {status:?}"));
        }
        let bytes = std::slice::from_raw_parts(
            lock.bitstreamBufferPtr as *const u8,
            lock.bitstreamSizeInBytes as usize,
        )
        .to_vec();
        let picture_type = lock.pictureType;
        let status = (self.funcs.nvEncUnlockBitstream.unwrap())(self.session, self.bitstream);
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncUnlockBitstream: {status:?}"));
        }
        Ok((bytes, picture_type))
    }
}

impl NvencDirectX {
    /// Retune FPS, CBR bitrate, and VBV size without resetting the encoder's reference stream.
    /// Output dimensions are unchanged, and no IDR is requested, so the next delta remains
    /// valid. The configuration is committed only after NVENC accepts the whole reconfigure.
    fn reconfigure_rate(
        &mut self,
        fps: f64,
        bitrate_kbps: i32,
        vbv_multiplier: f64,
    ) -> Result<(), String> {
        self.settings.target_fps = fps;
        self.settings.video_bitrate_kbps = bitrate_kbps;
        self.settings.video_vbv_multiplier = vbv_multiplier;
        let kbps = bitrate_bps(&self.settings) / 1000;
        let vbv = crate::encoders::vbv_bits(
            kbps * 1000,
            fps,
            self.settings.keyframe_interval_s,
            vbv_multiplier,
        );
        let rate = FrameRate::of(fps);
        let mut config = self.config;
        config.gopLength = gop_frames(&self.settings);
        config.rcParams.averageBitRate = kbps * 1000;
        config.rcParams.maxBitRate = kbps * 1000;
        config.rcParams.vbvBufferSize = vbv;
        config.rcParams.vbvInitialDelay = vbv;
        let mut initialize = self.init_params;
        initialize.frameRateNum = rate.num;
        initialize.frameRateDen = rate.den;
        initialize.encodeConfig = &mut config;
        let mut params = NV_ENC_RECONFIGURE_PARAMS {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: initialize,
            ..Default::default()
        };
        params.set_resetEncoder(0);
        params.set_forceIDR(0);
        let status =
            unsafe { (self.funcs.nvEncReconfigureEncoder.unwrap())(self.session, &mut params) };
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvEncReconfigureEncoder: {status:?}"));
        }
        self.init_params = initialize;
        self.config = config;
        Ok(())
    }
}

impl Drop for NvencDirectX {
    /// Tear the session down in the reverse order it came up: every registered texture is
    /// unregistered (their textures and the D3D11 device are still alive here, dropped after
    /// this struct on the same thread), the bitstream buffer destroyed, and the encoder
    /// session closed.
    fn drop(&mut self) {
        unsafe {
            for (_, registered) in self.registered.values() {
                let _ = (self.funcs.nvEncUnregisterResource.unwrap())(self.session, *registered);
            }
            let _ = (self.funcs.nvEncDestroyBitstreamBuffer.unwrap())(self.session, self.bitstream);
            let _ = (self.funcs.nvEncDestroyEncoder.unwrap())(self.session);
        }
    }
}

/// The encoder a live capture settled on after trying the hardware path its adapter and
/// settings allow. A software session owns its readback and shares the crate's host-frame
/// rate control; the hardware session never allocates either.
enum CaptureEncoder {
    Nvenc {
        session: Box<NvencDirectX>,
        scaler: Option<scale::VideoScaler>,
    },
    Software(Box<SoftwareEncoder>),
    Transition,
}

/// Capture-owned values shared by one encode call and its software fallback retry.
struct EncodeContext<'a> {
    device: &'a ID3D11Device,
    settings: &'a CaptureSettings,
    frame_id: &'a mut i32,
}

impl CaptureEncoder {
    /// Encode one WGC texture, demoting an NVENC session to software once if the actual input
    /// registration or encode refuses it. The current frame is retained through that demotion:
    /// NVENC drops its registrations before the staging texture is created, and the same texture
    /// is encoded again through software at a forced IDR, so a driver transcript does not turn
    /// into a gap followed by an unrelated frame. The stream's frame numbering continues.
    fn encode(
        &mut self,
        context: &mut EncodeContext<'_>,
        size: Size,
        texture: &ID3D11Texture2D,
        force_idr: bool,
        capture_ns: i64,
    ) -> Result<Vec<EncodedStripe>, String> {
        let encode_start_ns = crate::clock::now_ns();
        match self {
            Self::Nvenc { session, scaler } => {
                let attempted = (|| {
                    let texture = match scaler {
                        Some(scaler) => scaler.scale(texture)?,
                        None => texture,
                    };
                    unsafe { session.encode(texture, force_idr) }
                })();
                let (bytes, picture_type) = match attempted {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        eprintln!(
                            "[Windows] NVENC encode failed ({error}); using software encoding"
                        );
                        let previous = std::mem::replace(self, Self::Transition);
                        drop(previous);
                        let mut software = SoftwareEncoder::new(
                            context.device,
                            size.width,
                            size.height,
                            context.settings,
                        )?;
                        software.renumber_from(*context.frame_id as u16);
                        *self = Self::Software(Box::new(software));
                        return self.encode(context, size, texture, true, capture_ns);
                    }
                };
                *context.frame_id += 1;
                // What the bitstream carries decides the wire's frame kind and the reference it
                // names: the encoder inserts IDRs at the GOP boundary on its own, so the frame is
                // read back from the lock rather than assumed from the request.
                let wire_type = match picture_type {
                    NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR => FRAME_KEY,
                    NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_I => FRAME_INTRA,
                    _ => FRAME_DELTA,
                };
                // With no B-frames, a predicted picture codes from the picture before it, which is
                // the frame this one follows in the stream.
                let reference = if wire_type == FRAME_DELTA {
                    Reference::Frame((*context.frame_id - 1) as u16)
                } else {
                    Reference::None
                };
                let mut data = Vec::with_capacity(bytes.len() + 12);
                if !context.settings.omit_stripe_headers {
                    push_video_header(
                        &mut data,
                        Codec::H264,
                        wire_type,
                        *context.frame_id as u16,
                        0,
                        session.width as u16,
                        session.height as u16,
                        reference,
                    );
                }
                data.extend_from_slice(&bytes);
                let mut stripes = vec![EncodedStripe {
                    data: Arc::new(data),
                    codec: Codec::H264,
                    stripe_y_start: 0,
                    stripe_height: session.height as i32,
                    frame_id: *context.frame_id,
                    timing: FrameTiming::default(),
                    reference,
                }];
                FrameTiming::stamp(&mut stripes, capture_ns, encode_start_ns);
                Ok(stripes)
            }
            Self::Software(software) => {
                let mut stripes = software.encode(texture, force_idr)?;
                FrameTiming::stamp(&mut stripes, capture_ns, encode_start_ns);
                Ok(stripes)
            }
            Self::Transition => Err("encoder transition did not complete".to_string()),
        }
    }

    /// Apply target rate changes without rebuilding the encoder. On Windows H.264 is CBR, so the
    /// shared bitrate and VBV settings determine both the actual instant rate and the clean-up cost.
    fn update_rate(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        match self {
            Self::Nvenc { session, .. } => session.reconfigure_rate(
                settings.target_fps,
                settings.video_bitrate_kbps,
                settings.video_vbv_multiplier,
            ),
            Self::Software(software) => {
                software.update_rate(settings);
                Ok(())
            }
            Self::Transition => Err("cannot retarget during an encoder transition".into()),
        }
    }

    /// Apply display tunables, passing the whole settings-derived object to the shared pipeline.
    fn update_tunables(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        match self {
            Self::Nvenc { session, .. } => {
                session.settings.keyframe_interval_s = settings.keyframe_interval_s;
                session.reconfigure_rate(
                    settings.target_fps,
                    settings.video_bitrate_kbps,
                    settings.video_vbv_multiplier,
                )
            }
            Self::Software(software) => {
                software.update_tunables(settings);
                Ok(())
            }
            Self::Transition => Err("cannot apply tunables during an encoder transition".into()),
        }
    }

    /// The encoder the stream is using now, including after a runtime demotion.
    fn name(&self) -> &'static str {
        match self {
            Self::Nvenc { .. } => "NVENC",
            Self::Software(_) => "Software H264",
            Self::Transition => "encoder transition",
        }
    }
}

/// The NVENC codec GUID of a codec the Windows session serves, or `None` for one NVENC has
/// no engine for (VP8, VP9 and JPEG always take the software path).
fn nvenc_codec_guid(codec: Codec) -> Option<GUID> {
    match codec {
        Codec::H264 => Some(NV_ENC_CODEC_H264_GUID),
        Codec::H265 => Some(NV_ENC_CODEC_HEVC_GUID),
        Codec::Av1 => Some(NV_ENC_CODEC_AV1_GUID),
        Codec::Jpeg | Codec::Vp8 | Codec::Vp9 => None,
    }
}

/// Whether the settings and adapter permit an NVENC session: H.264, HEVC or AV1 at 8-bit
/// 4:2:0 (10-bit and full-color requests take the software path, which carries them).
///
/// Automatic adapter selection (`encode_node_index < -1`) and an explicit non-negative adapter
/// both retain hardware encoding; `-1` is the public forced-software route, as is `use_cpu`.
fn nvenc_requested(settings: &CaptureSettings, nvidia: bool) -> bool {
    !settings.use_cpu
        && settings.encode_node_index != -1
        && nvidia
        && !settings.video_fullcolor
        && settings.video_bit_depth <= 8
        && nvenc_codec_guid(settings.codec).is_some()
}

/// Select zero-copy NVENC unless CPU encoding was requested, the forced-software node was
/// selected, or the adapter is not NVIDIA. Where an NVIDIA adapter exists, a driver-load or
/// session-open refusal falls through rather than ending the capture; the software path is
/// created only after that refusal.
fn open_encoder(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    settings: &CaptureSettings,
    nvidia: bool,
) -> Result<CaptureEncoder, String> {
    let geometry = geometry::fit(settings, Size { width, height });
    // NVENC serves H.264, HEVC and AV1 at 8-bit 4:2:0; VP8/VP9/JPEG and 10-bit or
    // full-color requests take the software path, where the shared pipeline selects
    // the encoder the build links.
    if nvenc_requested(settings, nvidia) {
        let attempted = load_nvenc_functions().and_then(|(lib, funcs)| unsafe {
            NvencDirectX::open(
                lib,
                funcs,
                device,
                geometry.output.width,
                geometry.output.height,
                settings,
            )
        });
        match attempted {
            Ok(session) => {
                let scaler = if geometry.output == geometry.source {
                    None
                } else {
                    match scale::VideoScaler::new(device, geometry) {
                        Ok(scaler) => Some(scaler),
                        Err(error) => {
                            drop(session);
                            eprintln!(
                                "[Windows] BGRA scaling unavailable ({error}); using software encoding"
                            );
                            return SoftwareEncoder::new(device, width, height, settings)
                                .map(|software| CaptureEncoder::Software(Box::new(software)));
                        }
                    }
                };
                return Ok(CaptureEncoder::Nvenc {
                    session: session.boxed(),
                    scaler,
                });
            }
            Err(error) => {
                eprintln!("[Windows] NVENC unavailable ({error}); using software encoding")
            }
        }
    }
    SoftwareEncoder::new(device, width, height, settings)
        .map(|software| CaptureEncoder::Software(Box::new(software)))
}

/// Record the encoder and pixel format in use, including a change made after a running
/// hardware session's refusal. Windows encodes 8-bit 4:2:0 H.264, HEVC or AV1 on NVENC,
/// and the requested codec in software.
fn record_encoder_path(settings: &CaptureSettings, software: bool, adapter_desc: &str) {
    crate::report::capture(
        if software {
            "D3D11 staging readback"
        } else {
            "Windows.Graphics.Capture"
        },
        !software,
    );
    let actual = settings.clone();
    crate::report::stream(
        &actual,
        1,
        (!software).then_some(("NVENC", true)),
        false,
        false,
    );
    if !software {
        crate::report::hardware_encoder(adapter_desc, "WDDM", -1);
    }
}

/// Resolve the NVENC driver library and its function list, as the Linux backend does: the
/// driver is loaded at run time by the name the platform names it, and
/// `NvEncodeAPICreateInstance` fills the list for this API version.
fn load_nvenc_functions() -> Result<(Library, Box<NV_ENCODE_API_FUNCTION_LIST>), String> {
    unsafe {
        let lib = Library::new(nvcodec_sys::NVENC_DLL_NAME)
            .map_err(|e| format!("Could not load the NVENC library: {e}"))?;
        let create: libloading::Symbol<NvEncodeApiCreateInstanceFn> = lib
            .get(NV_ENCODE_API_CREATE_INSTANCE_FN_NAME)
            .map_err(|e| format!("Missing symbol NvEncodeAPICreateInstance: {e}"))?;
        let mut funcs = NV_ENCODE_API_FUNCTION_LIST {
            version: NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        create(&mut funcs);
        if funcs.nvEncOpenEncodeSessionEx.is_none() {
            return Err("NvEncodeAPICreateInstance filled no entry points".into());
        }
        Ok((lib, Box::new(funcs)))
    }
}

/// The adapter capture runs on: the first NVIDIA one (vendor `0x10DE`, whose driver can
/// serve NVENC), the default adapter where none is present, or none where the system lists no
/// adapter at all (the D3D11 default hardware path picks one). The description and whether the
/// adapter is NVIDIA decide the encoder ladder after WGC is up.
fn pick_adapter(factory: &IDXGIFactory1) -> Result<(Option<IDXGIAdapter1>, String, bool), String> {
    let mut adapters: Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = Vec::new();
    let mut i = 0u32;
    loop {
        let adapter = unsafe { factory.EnumAdapters1(i) };
        let Ok(adapter) = adapter else {
            break;
        };
        let desc = unsafe { adapter.GetDesc1() }.map_err(|e| format!("GetDesc1: {e}"))?;
        adapters.push((adapter, desc));
        i += 1;
    }
    if let Some((adapter, desc)) = adapters.iter().find(|(_, d)| d.VendorId == 0x10DE) {
        return Ok((Some(adapter.clone()), adapter_name(desc), true));
    }
    if let Some((adapter, desc)) = adapters.first() {
        eprintln!(
            "[Windows] no NVIDIA adapter (vendor 0x10DE) found; capturing on the default adapter"
        );
        return Ok((Some(adapter.clone()), adapter_name(desc), false));
    }
    Ok((None, "the default adapter".to_string(), false))
}

/// An adapter's description, as the text it names itself with.
fn adapter_name(desc: &DXGI_ADAPTER_DESC1) -> String {
    desc.Description
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| char::from_u32(u32::from(*c)).unwrap_or('?'))
        .collect()
}

/// Create the D3D11 device WGC, its readback, and the encoder share, on `adapter` where one was
/// picked. If no hardware device can be made, retry as WARP and keep the failure and the chosen
/// renderer visible in the log. All WGC objects are created after this decision, so none belongs
/// to the failed hardware device.
fn create_render_device(
    adapter: Option<&IDXGIAdapter1>,
    adapter_desc: &str,
) -> Result<(ID3D11Device, String, bool), String> {
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    match create_device_with_driver(adapter, driver) {
        Ok(device) => Ok((device, adapter_desc.to_string(), true)),
        Err(hardware_error) => {
            eprintln!("[Windows] hardware D3D11 device failed ({hardware_error}); using WARP");
            let device = create_device_with_driver(None, D3D_DRIVER_TYPE_WARP)?;
            Ok((
                device,
                "Microsoft Basic Render Driver (WARP)".to_string(),
                false,
            ))
        }
    }
}

/// Create a device of the requested driver type with the BGRA support WGC writes. Hardware also
/// requests the video interface NVENC reads; WARP does not, because its software renderer rejects
/// that optional flag even though it supports WGC and staging textures. WARP accepts no adapter
/// because D3D_DRIVER_TYPE_WARP selects the CPU renderer.
fn create_device_with_driver(
    adapter: Option<&IDXGIAdapter1>,
    driver: D3D_DRIVER_TYPE,
) -> Result<ID3D11Device, String> {
    let flags = D3D11_CREATE_DEVICE_FLAG(if driver == D3D_DRIVER_TYPE_WARP {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0
    } else {
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 | D3D11_CREATE_DEVICE_BGRA_SUPPORT.0
    });
    let target: Option<IDXGIAdapter> = adapter
        .map(|a| a.cast::<IDXGIAdapter>())
        .transpose()
        .map_err(|e| format!("IDXGIAdapter cast: {e}"))?;
    let mut device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            target.as_ref(),
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
    device.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())
}

/// Wrap the D3D11 device as the `IDirect3DDevice` Windows.Graphics.Capture takes.
fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice, String> {
    let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device
        .cast()
        .map_err(|e| format!("device as IDXGIDevice: {e}"))?;
    let inspectable: IInspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
    inspectable
        .cast()
        .map_err(|e| format!("as IDirect3DDevice: {e}"))
}

/// One real desktop monitor, ordered primary first, then Virtual Display Driver outputs in
/// enumeration order, then any other outputs. The display id is that position, stable for a
/// recording's lifetime and accepted directly by `CaptureSettings::display_id`; this order
/// matches the server's `display2` mapping, which picks the driver's second output for a second
/// browser screen rather than a console or physical display enumerated ahead of it.
#[derive(Clone, Copy)]
struct Monitor {
    handle: HMONITOR,
    bounds: RECT,
    primary: bool,
    virtual_display: bool,
}

/// Whether a GDI device name (`\\.\DISPLAY3`) belongs to a Virtual Display Driver output.
fn is_virtual_display_driver_device(name: &str) -> bool {
    for index in 0..16u32 {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        let device_name = String::from_utf16_lossy(&device.DeviceName);
        if device_name
            .trim_end_matches('\0')
            .eq_ignore_ascii_case(name.trim_end_matches('\0'))
        {
            return String::from_utf16_lossy(&device.DeviceID)
                .trim_end_matches('\0')
                .to_ascii_lowercase()
                .starts_with("root\\mttvdd");
        }
    }
    false
}

/// The number of live WGC sessions on each display, including independent recorder captures.
static LIVE_MONITORS: OnceLock<Mutex<HashMap<u32, usize>>> = OnceLock::new();

fn live_monitors() -> &'static Mutex<HashMap<u32, usize>> {
    LIVE_MONITORS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mark one display as capturing until this guard drops on the capture thread.
struct CaptureRegistration(u32);

impl CaptureRegistration {
    fn new(display_id: u32) -> Self {
        let mut live = live_monitors().lock().unwrap_or_else(|e| e.into_inner());
        *live.entry(display_id).or_insert(0) += 1;
        Self(display_id)
    }
}

impl Drop for CaptureRegistration {
    fn drop(&mut self) {
        let mut live = live_monitors().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = live.get_mut(&self.0) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                live.remove(&self.0);
            }
        }
    }
}

/// Append one monitor to the vector `data` identifies.
///
/// # Safety
/// `data` must point to a live `Vec<Monitor>` for the duration of the enumeration callback.
unsafe extern "system" fn collect_monitor(
    handle: HMONITOR,
    _dc: HDC,
    _bounds: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let monitors = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or_default(),
            ..Default::default()
        },
        szDevice: [0; 32],
    };
    if unsafe { GetMonitorInfoW(handle, &mut info.monitorInfo) }.as_bool() {
        let device = String::from_utf16_lossy(&info.szDevice);
        monitors.push(Monitor {
            handle,
            bounds: info.monitorInfo.rcMonitor,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            virtual_display: is_virtual_display_driver_device(&device),
        });
    }
    true.into()
}

/// Real desktop monitors, primary first, then Virtual Display Driver outputs, then the rest.
/// WGC works in physical monitor pixels, so the output scale is one rather than a window
/// manager's logical-coordinate scale.
fn monitors() -> Vec<Monitor> {
    let mut monitors: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM((&mut monitors as *mut Vec<Monitor>) as isize),
        );
    }
    monitors.sort_by_key(|monitor| (!monitor.primary, !monitor.virtual_display));
    monitors
}

/// The real monitor list in the common output shape. Ids follow [`monitors`], primary first,
/// then the Virtual Display Driver outputs, then the remaining outputs, each group stable in
/// enumeration order; the final flag is true while any stream or recorder captures the monitor.
pub fn outputs() -> Vec<crate::OutputDesc> {
    let live = live_monitors().lock().unwrap_or_else(|e| e.into_inner());
    monitors()
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| {
            let id = index as u32;
            (
                id,
                monitor.bounds.left,
                monitor.bounds.top,
                monitor.bounds.right - monitor.bounds.left,
                monitor.bounds.bottom - monitor.bounds.top,
                1.0,
                live.contains_key(&id),
            )
        })
        .collect()
}

/// The capture item for `display_id`, over the interop interface that creates one from an
/// `HMONITOR` without a WinRT activation factory in a windowed context.
fn capture_item(display_id: u32) -> Result<(GraphicsCaptureItem, String), String> {
    let monitor = monitors()
        .into_iter()
        .nth(display_id as usize)
        .ok_or_else(|| format!("no Windows display with display id {display_id}"))?;
    let interop: IGraphicsCaptureItemInterop =
        factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory: {e}"))?;
    let item = unsafe { interop.CreateForMonitor(monitor.handle) }
        .map_err(|e| format!("CreateForMonitor: {e}"))?;
    let name = if monitor.primary {
        "the primary monitor".to_string()
    } else {
        format!("display {display_id}")
    };
    Ok((item, name))
}

/// The primary monitor's capture item for the direct WGC tests.
#[cfg(test)]
fn primary_item() -> Result<GraphicsCaptureItem, String> {
    capture_item(0).map(|(item, _)| item)
}

/// The D3D11 texture a capture frame carries, behind the surface it is handed over as.
fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D, String> {
    let surface: IDirect3DSurface = frame.Surface().map_err(|e| format!("frame Surface: {e}"))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| format!("surface as IDirect3DDxgiInterfaceAccess: {e}"))?;
    unsafe { access.GetInterface() }.map_err(|e| format!("frame as ID3D11Texture2D: {e}"))
}

/// Drain pending live controls before the next encode. Values stay stable throughout the
/// reconfiguration: replacing gamma or a GOP applies to the next frame, never partially.
fn apply_live_controls(
    controls: &Controls,
    session: &windows::Graphics::Capture::GraphicsCaptureSession,
    encoder: &mut CaptureEncoder,
    settings: &mut CaptureSettings,
    period: &mut Duration,
) -> Result<(), String> {
    if controls.rate_dirty.swap(false, Ordering::Acquire) {
        settings.target_fps = f64::from_bits(
            controls
                .fps_bits
                .load(Ordering::Relaxed)
                .max(1.0f64.to_bits()),
        );
        settings.video_bitrate_kbps = controls.bitrate_kbps.load(Ordering::Relaxed);
        settings.video_vbv_multiplier =
            f64::from(controls.vbv_multiplier_milli.load(Ordering::Relaxed)) / 1000.0;
        encoder.update_rate(settings)?;
        *period = Duration::from_secs_f64(1.0 / settings.target_fps.max(1.0));
        crate::log::debug!(
            "[Windows] live rate: {} fps, {} kbps, VBV {:.2}",
            settings.target_fps,
            settings.video_bitrate_kbps,
            settings.video_vbv_multiplier
        );
    }
    let link_kbps = controls.link_kbps.load(Ordering::Relaxed);
    if settings.video_link_kbps != link_kbps {
        settings.video_link_kbps = link_kbps;
        if let CaptureEncoder::Software(software) = encoder {
            software.set_link_rate(link_kbps);
        }
    }
    if controls.tunables_dirty.swap(false, Ordering::Acquire) {
        let tunables = {
            let guard = controls.tunables.lock().unwrap_or_else(|e| e.into_inner());
            *guard
        };
        let Some(tunables) = tunables else {
            return Ok(());
        };
        settings.capture_cursor = tunables.capture_cursor;
        settings.keyframe_interval_s = tunables.keyframe_interval_s;
        settings.jpeg_quality = tunables.jpeg_quality;
        settings.paint_over_jpeg_quality = tunables.paint_over_jpeg_quality;
        settings.use_paint_over_quality = tunables.use_paint_over_quality;
        settings.paint_over_trigger_frames = tunables.paint_over_trigger_frames;
        settings.video_crf = tunables.video_crf;
        settings.video_paintover_crf = tunables.video_paintover_crf;
        settings.video_paintover_burst_frames = tunables.video_paintover_burst_frames;
        settings.video_streaming_mode = tunables.video_streaming_mode;
        settings.cursor_size_cap = tunables.cursor_size_cap;
        encoder.update_tunables(settings)?;
        if let Err(error) = session.SetIsCursorCaptureEnabled(false) {
            eprintln!("[Windows] cursor capture into frames could not be disabled: {error}");
        }
    }
    Ok(())
}

/// Run the capture: bring the device, the capture item, the frame pool, and the NVENC
/// session up, signal `started` once the pipeline is live (`Err` where it came up short, so
/// the caller can fail the start), then encode every frame the pool delivers into one
/// [`EncodedStripe`] and hand it to `on_frame`, until `controls.stop`.
///
/// This is the body of the capture thread `ScreenCapture::start_capture` spawns: everything
/// it touches — the D3D11 device, the frame pool, the NVENC session — is created and
/// released on that thread, and the only things that cross a thread boundary are the
/// atomics in `controls` and the frames handed to `on_frame`. The frame is encoded in place
/// as a D3D11 texture registered with NVENC; the bitstream is copied out of the locked
/// output buffer, and that copy is the CPU's only share of the frame.
pub fn run_capture<F>(
    settings: CaptureSettings,
    controls: Arc<Controls>,
    started: std::sync::mpsc::Sender<Result<(), String>>,
    mut on_frame: F,
) -> Result<(), String>
where
    F: FnMut(Vec<EncodedStripe>),
{
    let _com = ComApartment::init();
    let _report = crate::report::enter(&controls.report);
    let (mut item, display_name) = capture_item(settings.display_id)?;
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
    let (adapter, adapter_desc, nvidia) = pick_adapter(&factory)?;
    let (device, adapter_desc, hardware_device) =
        create_render_device(adapter.as_ref(), &adapter_desc)?;
    let winrt = winrt_device(&device)?;
    let size = item.Size().map_err(|e| format!("capture item size: {e}"))?;
    let (mut width, mut height) = (size.Width as u32, size.Height as u32);
    let mut geometry = geometry::fit(&settings, Size::from_winrt(size));
    let mut pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        3,
        size,
    )
    .map_err(|e| format!("CreateFreeThreaded: {e}"))?;
    let mut session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("CreateCaptureSession: {e}"))?;
    if let Err(error) = session.SetIsCursorCaptureEnabled(false) {
        eprintln!("[Windows] cursor capture into frames could not be disabled: {error}");
    }
    session
        .StartCapture()
        .map_err(|e| format!("StartCapture: {e}"))?;

    controls.seed(&settings);
    let mut encoder = open_encoder(&device, width, height, &settings, nvidia && hardware_device)?;
    let mut software_encoder = matches!(encoder, CaptureEncoder::Software(_));
    crate::report::zero_copy_available(nvidia && hardware_device);
    record_encoder_path(&settings, software_encoder, &adapter_desc);
    if software_encoder {
        crate::report::capture_declined(
            "NVENC",
            "the requested CPU path or an unavailable hardware encoder",
        );
    }
    let encoder_name = if software_encoder {
        "Software H264"
    } else {
        "NVENC"
    };
    let frame_path = if software_encoder {
        "D3D11 staging readback"
    } else {
        "zero-copy through Windows.Graphics.Capture"
    };

    let kbps = bitrate_bps(&settings) / 1000;
    let gop = gop_frames(&settings);
    println!(
        "[Windows] Capture started for {display_name}: {width}x{height} on {adapter_desc}, {frame_path}"
    );
    println!(
        "[Windows] Stream settings active -> Res: {}x{} | FPS: {:.1} | Encoder: {encoder_name} | Mode: H264 | CBR {kbps} | GOP: {}",
        geometry.output.width,
        geometry.output.height,
        settings.target_fps,
        if gop == NVENC_INFINITE_GOPLENGTH {
            "infinite".to_string()
        } else {
            format!("{gop} frames")
        }
    );
    controls.record_geometry(&geometry);
    let _registration = CaptureRegistration::new(settings.display_id);
    let _ = started.send(Ok(()));

    // The first frame is forced to an IDR: a stream that starts on a delta frame has
    // nothing a decoder can start from, and the first frame the pool delivers (the one
    // StartCapture produced) is the natural keyframe.
    let mut frame_id: i32 = 0;
    let mut first = true;
    let mut logged_pool_error = false;
    let mut frames_coded: u64 = 0;
    let mut report_window = std::time::Instant::now();
    let mut period = Duration::from_secs_f64(1.0 / settings.target_fps.max(1.0));
    let mut pace = crate::pace::FramePace::windowed();
    let mut live = settings.clone();
    // WGC delivers nothing while the desktop is still, so a keyframe requested by a
    // joining page or relay re-encodes the last delivered frame. Keeping the frame open
    // until the next arrives preserves its texture without copying it on every frame.
    let mut last_frame: Option<Direct3D11CaptureFrame> = None;
    loop {
        apply_live_controls(&controls, &session, &mut encoder, &mut live, &mut period)?;
        if controls.stop.load(Ordering::Relaxed) {
            break;
        }
        let next = match pool.TryGetNextFrame() {
            Ok(frame) => {
                logged_pool_error = false;
                Some(frame)
            }
            // A null frame is how the projection reports the empty pool: nothing changed
            // on screen.
            Err(e) if e.code() == windows::core::HRESULT(0) => {
                if last_frame.is_some() && controls.force_idr.load(Ordering::Acquire) {
                    None
                } else {
                    thread::sleep(IDLE_POLL);
                    continue;
                }
            }
            Err(e) => {
                if !logged_pool_error {
                    eprintln!("[Windows] TryGetNextFrame: {e}; retrying");
                    logged_pool_error = true;
                }
                thread::sleep(IDLE_POLL);
                continue;
            }
        };
        let capture_ns;
        let stripes;
        if let Some(frame) = next {
            capture_ns = crate::clock::now_ns();
            let content = frame
                .ContentSize()
                .map_err(|e| format!("ContentSize: {e}"))?;
            if content.Width != width as i32 || content.Height != height as i32 {
                eprintln!(
                    "[Windows] desktop mode changed to {}x{}; recreating capture at the new native size",
                    content.Width, content.Height
                );
                // Recreate every source-bound object before the pool replaces its textures.
                // Dropping the encoder first unregisters those old textures while the old device
                // is alive. The frame id and next-frame IDR keep this a fresh, continuous stream.
                last_frame = None;
                drop(frame);
                drop(encoder);
                session.Close().map_err(|e| format!("StopCapture: {e}"))?;
                drop(session);
                drop(pool);
                item = capture_item(settings.display_id)?.0;
                let fresh_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &winrt,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    3,
                    content,
                )
                .map_err(|e| format!("CreateFreeThreaded after a native mode change: {e}"))?;
                let fresh_session = fresh_pool
                    .CreateCaptureSession(&item)
                    .map_err(|e| format!("CreateCaptureSession after a native mode change: {e}"))?;
                if let Err(error) = fresh_session.SetIsCursorCaptureEnabled(false) {
                    eprintln!(
                        "[Windows] cursor capture into frames could not be disabled: {error}"
                    );
                }
                fresh_session
                    .StartCapture()
                    .map_err(|e| format!("StartCapture after a native mode change: {e}"))?;
                pool = fresh_pool;
                session = fresh_session;
                width = content.Width as u32;
                height = content.Height as u32;
                geometry = geometry::fit(&settings, Size::from_winrt(content));
                let mut fresh_encoder =
                    open_encoder(&device, width, height, &live, nvidia && hardware_device)?;
                if let CaptureEncoder::Software(software) = &mut fresh_encoder {
                    software.renumber_from(frame_id as u16);
                }
                encoder = fresh_encoder;
                software_encoder = matches!(encoder, CaptureEncoder::Software(_));
                record_encoder_path(&live, software_encoder, &adapter_desc);
                controls.record_geometry(&geometry);
                first = true;
                frames_coded = 0;
                report_window = std::time::Instant::now();
                println!(
                    "[Windows] Capture restarted at {}x{} -> {}x{} on {}",
                    width, height, geometry.output.width, geometry.output.height, adapter_desc
                );
                continue;
            }
            // A cap is a frame-admission budget, not an encoder average: WGC keeps the newest
            // surface, so an early one is released rather than backing up old content behind it.
            if !pace.due(
                crate::pace::TickTrigger::HostFrame,
                period,
                std::time::Instant::now(),
            ) {
                last_frame = Some(frame);
                thread::sleep(IDLE_POLL);
                continue;
            }
            let texture = frame_texture(&frame)?;
            let force_idr = first || controls.force_idr.swap(false, Ordering::AcqRel);
            let mut context = EncodeContext {
                device: &device,
                settings: &settings,
                frame_id: &mut frame_id,
            };
            stripes = encoder.encode(
                &mut context,
                Size { width, height },
                &texture,
                force_idr,
                capture_ns,
            )?;
            last_frame = Some(frame);
        } else {
            let frame = last_frame.as_ref().expect("checked before idling");
            let texture = frame_texture(frame)?;
            controls.force_idr.swap(false, Ordering::AcqRel);
            capture_ns = crate::clock::now_ns();
            let mut context = EncodeContext {
                device: &device,
                settings: &settings,
                frame_id: &mut frame_id,
            };
            stripes = encoder.encode(
                &mut context,
                Size { width, height },
                &texture,
                true,
                capture_ns,
            )?;
        }
        let readback = matches!(encoder, CaptureEncoder::Software(_));
        if readback != software_encoder {
            software_encoder = readback;
            record_encoder_path(&live, software_encoder, &adapter_desc);
            crate::report::capture_declined(
                "NVENC",
                "the running session could not encode the capture texture",
            );
        }
        if stripes.is_empty() {
            continue;
        }
        first = false;
        frames_coded += 1;
        crate::screen_change::global().note_change(settings.display_id, None);
        on_frame(stripes);
        pace.ticked(
            crate::pace::TickTrigger::HostFrame,
            period,
            std::time::Instant::now(),
            false,
        );
        if report_window.elapsed().as_secs_f64() >= 1.0 {
            crate::log::debug!(
                "[Windows] Res: {width}x{height} Encoder: {} EncFPS: {:.2}",
                encoder.name(),
                frames_coded as f64 / report_window.elapsed().as_secs_f64()
            );
            frames_coded = 0;
            report_window = std::time::Instant::now();
        }
    }
    // The capture ends as the session and pool drop at the end of this scope, before the
    // D3D11 device does; the encoder was declared after them, so its teardown runs while the
    // device and every registered texture are still alive. The retained last frame drops
    // before the session and pool it came from.
    drop(last_frame);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoders::codec::VIDEO_HEADER_LEN;
    use crate::webcam::decode::{Decoder, VideoDecoder};
    use std::sync::mpsc;
    use std::time::Instant;

    /// A monitor remains live until every independent stream and recorder capture has stopped.
    #[test]
    fn monitor_liveness_counts_overlapping_capture_registrations() {
        let id = u32::MAX;
        let first = CaptureRegistration::new(id);
        let second = CaptureRegistration::new(id);
        assert_eq!(live_monitors().lock().unwrap().get(&id).copied(), Some(2));
        drop(first);
        assert_eq!(live_monitors().lock().unwrap().get(&id).copied(), Some(1));
        drop(second);
        assert!(!live_monitors().lock().unwrap().contains_key(&id));
    }

    #[test]
    fn automatic_windows_routing_keeps_nvenc_while_the_software_node_refuses_it() {
        let automatic = CaptureSettings {
            codec: Codec::H264,
            ..Default::default()
        };
        assert!(nvenc_requested(&automatic, true));
        assert!(!nvenc_requested(&automatic, false));

        let forced_software = CaptureSettings {
            encode_node_index: -1,
            ..automatic
        };
        assert!(!nvenc_requested(&forced_software, true));
    }

    /// An adapter without NVIDIA's vendor ID never attempts NVENC, even without an explicit CPU
    /// override: AMD, Intel, and Basic Display Adapters take the software path automatically.
    #[test]
    fn a_non_nvidia_adapter_uses_the_software_encoder_without_a_cpu_override() {
        let device = create_device_with_driver(None, D3D_DRIVER_TYPE_WARP).expect("WARP device");
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            use_cpu: false,
            ..Default::default()
        };
        let encoder = open_encoder(&device, 64, 64, &settings, false)
            .expect("software fallback without NVIDIA");
        assert!(matches!(encoder, CaptureEncoder::Software(_)));
    }

    /// Prove the GPU-less device path independently of NVENC: create WARP explicitly, bring the
    /// real WGC pool up on it, and encode its initial desktop texture without any NVIDIA adapter
    /// or driver entry point in play. The production path reaches WARP only when hardware device
    /// creation fails; the test exercises the API surface directly so an interactive desktop can
    /// verify that configuration on demand.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn warp_capture_streams_h264_from_the_desktop() {
        let device = create_device_with_driver(None, D3D_DRIVER_TYPE_WARP).expect("WARP device");
        let winrt = winrt_device(&device).expect("WARP WinRT device");
        let item = primary_item().expect("primary monitor item");
        let size = item.Size().expect("monitor size");
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            size,
        )
        .expect("WARP WGC frame pool");
        let session = pool.CreateCaptureSession(&item).expect("WARP WGC session");
        session.StartCapture().expect("WARP WGC start");
        let deadline = Instant::now() + Duration::from_secs(15);
        let frame = loop {
            match pool.TryGetNextFrame() {
                Ok(frame) => break frame,
                Err(error) if error.code() == windows::core::HRESULT(0) => {
                    assert!(
                        Instant::now() < deadline,
                        "WARP WGC delivered no initial frame"
                    );
                    thread::sleep(IDLE_POLL);
                }
                Err(error) => panic!("WARP WGC frame failed: {error}"),
            }
        };
        let texture = frame_texture(&frame).expect("WARP capture texture");
        let settings = CaptureSettings {
            width: size.Width,
            height: size.Height,
            codec: Codec::H264,
            video_cbr_mode: true,
            video_bitrate_kbps: 4_000,
            use_paint_over_quality: false,
            ..Default::default()
        };
        let mut software =
            SoftwareEncoder::new(&device, size.Width as u32, size.Height as u32, &settings)
                .expect("WARP software encoder");
        let stripes = software.encode(&texture, true).expect("WARP H.264 encode");
        assert!(!stripes.is_empty());
        let mut decoder = VideoDecoder::new(Codec::H264).expect("H.264 decoder");
        assert!(
            stripes.iter().any(|stripe| decoder
                .decode(&stripe.data[VIDEO_HEADER_LEN..])
                .expect("WARP H.264 access unit")),
            "no WARP frames decoded"
        );
    }

    #[test]
    fn a_running_capture_reports_its_actual_codec() {
        let capture = crate::ScreenCapture::new();
        let controls = Arc::new(Controls::new());
        {
            let mut state = capture.inner.lock().unwrap();
            state.backend = 3;
            state.win_controls = Some(controls);
        }
        assert_eq!(
            capture.active_codec().expect("active codec").as_deref(),
            Some("h264")
        );
        capture.inner.lock().unwrap().backend = 0;
        assert_eq!(capture.active_codec().expect("stopped codec"), None);
    }

    #[test]
    fn a_lost_reference_requests_a_keyframe() {
        for withheld in [false, true] {
            let capture = crate::ScreenCapture::new();
            let controls = Arc::new(Controls::new());
            capture.inner.lock().unwrap().win_controls = Some(controls.clone());
            capture
                .invalidate_reference(17, withheld)
                .expect("invalidate a Windows reference");
            assert!(
                controls.force_idr.load(Ordering::Acquire),
                "a lost reference cannot be left in NVENC's prediction chain"
            );
        }
    }

    #[test]
    fn stream_metadata_follows_a_software_demotion() {
        let controls = Controls::new();
        let settings = CaptureSettings {
            codec: Codec::Av1,
            video_fullcolor: true,
            ..Default::default()
        };
        let _report = crate::report::enter(&controls.report);
        record_encoder_path(&settings, false, "test GPU");
        let hardware = controls.report.info();
        assert_eq!(hardware.codec, "av1");
        assert!(hardware.hardware && hardware.zero_copy);
        assert!(!hardware.fullcolor && hardware.bit_depth == 8);

        record_encoder_path(&settings, true, "test GPU");
        crate::report::capture_declined("NVENC", "encode refused by the driver");
        let software = controls.report.info();
        assert_eq!(software.codec, "av1");
        assert_eq!(software.capture, "D3D11 staging readback");
        assert!(!software.hardware && !software.zero_copy);
        assert!(software.gpu.is_empty() && software.driver.is_empty());
        assert!(software.capture_reason.contains("NVENC"));
    }

    #[test]
    fn output_recording_tracks_the_fitted_geometry() {
        let controls = Controls::new();
        let settings = CaptureSettings {
            width: 256,
            height: 192,
            auto_adjust_screen_capture_size: false,
            ..Default::default()
        };
        let geometry = geometry::fit(
            &settings,
            Size {
                width: 1920,
                height: 1080,
            },
        );
        let _report = crate::report::enter(&controls.report);
        controls.record_geometry(&geometry);
        assert_eq!(controls.output_width.load(Ordering::Relaxed), 256);
        assert_eq!(controls.output_height.load(Ordering::Relaxed), 144);
        let published = controls.report.info();
        assert_eq!((published.width, published.height), (256, 144));
    }

    /// Drive a real desktop capture through the backend's public entry point, decode its first
    /// encoded frame, and stop it. `use_cpu` is the server's public encoder setting, not a
    /// test-only backend switch: this is the same path a browser session takes. WGC delivers an
    /// initial frame even where the desktop is completely still; waiting for more would make the
    /// test depend on unrelated desktop animation.
    fn desktop_capture_smoke(use_cpu: bool, output: Option<(i32, i32)>, codec: Codec) {
        let (width, height) = output.unwrap_or((0, 0));
        let settings = CaptureSettings {
            use_cpu,
            codec,
            width,
            height,
            target_fps: 30.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 4_000,
            use_paint_over_quality: false,
            capture_cursor: true,
            ..Default::default()
        };
        let controls = Arc::new(Controls::new());
        let thread_controls = controls.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (frames_tx, frames_rx) = mpsc::channel();
        let capture = thread::spawn(move || {
            run_capture(settings, thread_controls, started_tx, move |stripes| {
                let _ = frames_tx.send(stripes);
            })
        });
        match started_rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => panic!("capture startup failed: {error}"),
            Err(error) => panic!("capture startup did not answer: {error}"),
        }

        if output.is_some() {
            assert_eq!(controls.output_width.load(Ordering::Relaxed), 256);
            assert_eq!(controls.output_height.load(Ordering::Relaxed), 144);
        }

        let mut decoder = VideoDecoder::new(codec).expect("video decoder");
        let mut decoded = 0;
        let mut encoded = 0;
        let deadline = Instant::now() + Duration::from_secs(15);
        while encoded == 0 && Instant::now() < deadline {
            match frames_rx.recv_timeout(Duration::from_millis(250)) {
                Ok(stripes) => {
                    if output.is_some() {
                        assert!(stripes.iter().any(|stripe| {
                            let data = stripe.data.as_ref();
                            u16::from_be_bytes(data[6..8].try_into().unwrap()) == 256
                                && u16::from_be_bytes(data[8..10].try_into().unwrap()) == 144
                        }));
                    }
                    for stripe in stripes {
                        encoded += 1;
                        if decoder
                            .decode(&stripe.data[VIDEO_HEADER_LEN..])
                            .expect("encoded access unit")
                        {
                            decoded += 1;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => panic!("capture frame channel ended: {error}"),
            }
        }
        controls.stop.store(true, Ordering::Relaxed);
        let result = capture.join().expect("capture thread panicked");
        assert!(result.is_ok(), "capture failed: {result:?}");
        assert!(encoded > 0, "no frames arrived before the deadline");
        assert!(decoded > 0, "none of the {encoded} frames decoded");
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn software_capture_streams_h264_from_the_desktop() {
        desktop_capture_smoke(true, None, Codec::H264);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and an NVIDIA GPU"]
    fn nvenc_capture_streams_h264_from_the_desktop() {
        desktop_capture_smoke(false, None, Codec::H264);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and an NVIDIA GPU with BGRA video scaling"]
    fn nvenc_scales_native_capture_to_the_browser_output_size() {
        desktop_capture_smoke(false, Some((256, 192)), Codec::H264);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn software_scales_native_capture_to_the_browser_output_size() {
        desktop_capture_smoke(true, Some((256, 192)), Codec::H264);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and an NVIDIA GPU"]
    fn nvenc_capture_streams_hevc_from_the_desktop() {
        desktop_capture_smoke(false, None, Codec::H265);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and an NVIDIA GPU"]
    fn nvenc_capture_streams_av1_from_the_desktop() {
        desktop_capture_smoke(false, None, Codec::Av1);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn software_capture_streams_hevc_from_the_desktop() {
        desktop_capture_smoke(true, None, Codec::H265);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn software_capture_streams_av1_from_the_desktop() {
        desktop_capture_smoke(true, None, Codec::Av1);
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn software_capture_streams_vp9_from_the_desktop() {
        desktop_capture_smoke(true, None, Codec::Vp9);
    }
}
