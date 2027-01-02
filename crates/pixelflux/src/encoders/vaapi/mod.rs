/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! VA-API hardware sessions on a DRM render node for every video codec, driven through libva
//! directly.
//!
//! The session owns what a hardware encoder needs owned: the surfaces, the parameter buffers,
//! and, for the codecs that take them, the packed headers, so it also owns each picture's
//! reference lists. A frame a client lost is left out of the predictions the way NVENC and
//! libx264 allow (`encoders/reference.rs`): H.264 and HEVC keep the decoded picture buffer
//! the level admits and name the newest surviving frame in the slice header, VP9 and AV1
//! address their eight buffer slots, and VP8 steers its three buffers. A driver that writes its
//! own slice headers predicts from the previous frame alone, so such a session declares a
//! one-frame buffer.
//!
//! Pixels reach the codec on a VA surface -- a Wayland dmabuf imported in place, or a packed
//! host frame uploaded -- and the video processor converts to the surface format on the GPU,
//! so no colorspace conversion happens on the CPU. Chroma follows `video_fullcolor` where the
//! codec carries 4:4:4 (HEVC, and VP9 as profile 1), and the sample depth `video_bit_depth`
//! where the driver encodes the codec's 10-bit profile (HEVC Main 10 and Main 4:4:4 10, VP9
//! profiles 2 and 3, AV1), a session staying at 8 bits where it does not. A 4:4:4 session
//! tries the surface formats
//! the driver allocates and its video processor renders, read through a `VAProfileNone`
//! configuration, until one survives the surface pool, the convert, and the codec open. Every
//! session converts with the BT.709 matrix the sRGB source's own primaries belong
//! to, at limited range, and declares it; VP8 is held to BT.601, the only matrix its bitstream
//! can name, and Intel's i965 converts to a BT.601 of its own, which its H.264, H.265, and AV1
//! sessions declare (`declared_color`). libva itself is loaded at run time, so the host's copy
//! serves the driver it was built for, and a test can put its own functions behind the same
//! table.
//!
//! The constant quantizer runs uncapped where a caller asks for a capped one
//! (`RateSettings::capped`): the rate-control mode is fixed with the session's configuration
//! (`VAConfigAttribRateControl`), so a constant-quantizer session takes no peak, nor goes over
//! to a constant rate while one binds, as NVENC's does, short of a new configuration and the key
//! frame it opens with.

mod av1;
mod h264;
mod h265;
#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
mod session_tests;
mod vp8;
mod vp9;

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::{Arc, OnceLock};

use smithay::backend::allocator::dmabuf::Dmabuf;
use va_sys::*;

use super::codec::{
    Codec, Hardware, VIDEO_HEADER_LEN, av1_is_key, frame_type_from_key, h264_frame_type,
    h265_frame_type, push_video_header, vp8_is_key, vp9_is_key,
};
use super::dmabuf_identity::DmaBufIdentity;
use super::frame_rate::FrameRate;
use super::reference::{
    ANCHORS, Invalidation, REFERENCE_FRAMES, Reference, ReferenceReport, ReferenceSlots,
    ReferenceWindow, SlotPlan,
};
use super::session::{RateSettings, check_host_frame};
use super::sps::{ColorSignal, NoReorder, SRGB_TRANSFER, h264_frame_num_range};
use crate::CaptureSettings;

/// The slices an H.264 picture is cut into, a software decoder threading a frame across them.
/// AMD's VCE is the exception: it codes a picture cut into four slices at less than half its
/// one-slice rate (Radeon Pro VII, 2160p: 44.6 against 20.4 ms a frame, 1080p: 8.7 against 5.7),
/// where every other engine measured here costs nothing for them. The low-power H.264 of Skylake
/// and Broxton is the other (`whole_picture_vdenc`), one slice where a session takes it, which it
/// does only where the driver offers no full entry point. An HEVC picture is one slice: no
/// browser's decoder threads plain ones, and each costs its header and the prediction across its
/// edge.
const SLICES: u32 = 4;
/// The bytes a coded buffer holds: the uncompressed picture and some, an upper bound on any
/// frame.
/// The frame budget, in bits a pixel, under which radeonsi's rate control cannot refine a still
/// screen it says no quantizer of, so the cleanup ends on a key frame (`refines`). 1080p text,
/// pixelflux alone, the cleanup through the rate control at 0.004 / 0.008 / 0.016 / 0.03 / 0.12
/// bits a pixel a frame: H.264 18.0 (60 fps 0.5 Mbit/s) / 30.0-38.2 / 40.1-52.6 / 43.4 / 56.4
/// dB, HEVC 29.1 / - / 46.2 / 33.1 / -, each the full 10 s at the session's rate (2.1 MB at 60
/// fps 2 Mbit/s); a key frame at `HELD_KEY_BITS_PER_PIXEL` came to 51.5 dB (H.264) and 47.1
/// (HEVC) on 0.4-0.55 MB.
const REFINE_BITS_PER_PIXEL: f64 = 0.04;

/// The frame budget, in bits a pixel, a still screen's cleanup is coded at the least on AMD's VCN
/// where its rate control stops short of the picture (`VaapiEncoder::fine`), in H.264 and in HEVC.
/// Until it has settled at a target (`SETTLE_FRAMES`), that refines a still picture only as far as
/// the target goes and codes empty frames from there on. VCN 3.1 (Raphael, Mesa 25.0), a page of text
/// at 60 fps, H.264: 38.4 dB at 0.05 to 0.07 bits a pixel, 40.2 at 0.11, 42.5 at 0.14, 44.6 at 0.22
/// and 45.7 at 0.29, for 0.7 to 1.3 MB at 720p. HEVC comes to 45.5 at 0.08, for 0.5 MB. The key frame
/// VCE's cleanup ends on under `REFINE_BITS_PER_PIXEL` came to 20 to 30 dB there.
const FINE_H264_BITS_PER_PIXEL: f64 = 0.3;
const FINE_H265_BITS_PER_PIXEL: f64 = 0.08;

/// The frames VCN's rate control takes to settle at a new target, a session's first among them.
/// Motion gets three quarters of the target for as long and more than it for some seconds after (720p
/// text at 4 Mbit/s: 38 dB and then 45), so a cleanup sets no new one where the rate control has
/// settled.
const SETTLE_FRAMES: u32 = 241;

/// The share of its target VCN's rate control holds the frames since the last new one to, on average.
/// It makes up for motion that ran over this with empty frames once the screen stands still: a page
/// of text after ten seconds of noise in a sixth of the picture, coded at 1.3 of the target, stayed at
/// 39 dB for 4.5 s.
const SETTLED_SHARE: f64 = 0.95;

/// The frames' worth over `SETTLED_SHARE` up to which the rate control counts as settled. Motion it
/// codes within the target and a page that changes leave 12 at the most, which a cleanup waits out
/// (`FineRate::repaying`).
const SETTLED_OVER_FRAMES: f64 = 20.0;

/// The bits a pixel a held key frame of a constant rate is given at least (`held_key_bits`):
/// VCE spends a frame's budget down the picture and codes the rows it runs out on at its
/// coarsest, so a key frame short of what the picture needs at the paint-over quality comes
/// out sharp at the top and smeared below: 1080p text in 0.8 bits a pixel came to 271 kB at
/// 25.5 dB (H.264, 52 dB in the top rows, 18 in the bottom ones) and 307 kB at 39.0 (HEVC), in
/// 1.6 to 463 kB at 51.5 and 380 kB at 47.1. The driver's best quality level for the key frame
/// changed nothing.
const HELD_KEY_BITS_PER_PIXEL: f64 = 1.6;

/// Whether a constant rate of `bps` at `fps` gives a `width` x `height` frame the budget
/// radeonsi's rate control refines a still screen in (`REFINE_BITS_PER_PIXEL`).
fn refines(bps: u32, fps: f64, width: u32, height: u32) -> bool {
    let pixels = f64::from(width) * f64::from(height);
    f64::from(bps) / fps.max(1.0) >= REFINE_BITS_PER_PIXEL * pixels.max(1.0)
}

/// The bits a key frame held at a constant rate of `bps` is given for a `width` x `height`
/// picture: `HELD_KEY_BUDGET_S` of the rate, and at least `HELD_KEY_BITS_PER_PIXEL`, the
/// maintainer's rule that a key frame is capped only where the cap leaves the picture good.
fn held_key_bits(bps: u32, width: u32, height: u32) -> f64 {
    let pixels = f64::from(width) * f64::from(height);
    (f64::from(bps) * crate::encoders::HELD_KEY_BUDGET_S).max(HELD_KEY_BITS_PER_PIXEL * pixels)
}

fn coded_buffer_size(width: u32, height: u32) -> u32 {
    3 * width * height + (1 << 16)
}

/// The libva of this process, loaded once, or why it could not be.
fn libva() -> Result<VaApi, String> {
    static LIBVA: OnceLock<Result<Libva, String>> = OnceLock::new();
    LIBVA
        .get_or_init(|| unsafe { Libva::load() })
        .as_ref()
        .map(|lib| lib.api)
        .map_err(Clone::clone)
}

/// How frames reach a session: a Wayland DRM-PRIME dmabuf, or packed host pixels in B,G,R,A
/// (`rgba: false`) or R,G,B,A (`rgba: true`) byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Dmabuf,
    Host { rgba: bool },
}

/// The 8-bit 4:4:4 surface formats a session tries, in order. The order only breaks a tie
/// on a driver whose video processor renders both: every frame reaches either through the
/// convert, so neither is nearer the host.
const FULLCOLOR_FOURCCS: [u32; 2] = [VA_FOURCC_444P, VA_FOURCC_XYUV];

/// The surface formats a session of this chroma and sample depth tries, in order.
fn surface_fourccs(fullcolor: bool, bit_depth: u32) -> &'static [u32] {
    match (fullcolor, bit_depth) {
        (false, 10) => &[VA_FOURCC_P010],
        (true, 10) => &[VA_FOURCC_Y410],
        (true, _) => &FULLCOLOR_FOURCCS,
        (false, _) => &[VA_FOURCC_NV12],
    }
}

/// The render target format of a chroma and sample depth.
fn rt_format(fullcolor: bool, bit_depth: u32) -> u32 {
    match (fullcolor, bit_depth) {
        (false, 10) => VA_RT_FORMAT_YUV420_10,
        (true, 10) => VA_RT_FORMAT_YUV444_10,
        (true, _) => VA_RT_FORMAT_YUV444,
        (false, _) => VA_RT_FORMAT_YUV420,
    }
}

/// The name of a surface format, for the session log.
pub(crate) fn fourcc_name(fourcc: u32) -> String {
    match fourcc {
        VA_FOURCC_NV12 => "nv12".into(),
        VA_FOURCC_P010 => "p010".into(),
        VA_FOURCC_Y410 => "y410".into(),
        VA_FOURCC_444P => "yuv444p".into(),
        VA_FOURCC_XYUV => "vuyx".into(),
        VA_FOURCC_BGRA => "bgra".into(),
        VA_FOURCC_RGBA => "rgba".into(),
        other => String::from_utf8_lossy(&other.to_le_bytes())
            .trim()
            .to_string(),
    }
}

unsafe extern "C" fn log_error(_user: *mut c_void, message: *const c_char) {
    if !message.is_null() {
        eprintln!(
            "[vaapi] {}",
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .trim_end()
        );
    }
}

unsafe extern "C" fn log_info(_user: *mut c_void, message: *const c_char) {
    if !message.is_null() {
        crate::log::debug!(
            "[vaapi] {}",
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .trim_end()
        );
    }
}

/// What bounds the frames of a constant-rate session, by what the driver's rate control does
/// with each bound.
///
/// A buffer of `vbv_bits` (a frame and a half) with every frame capped at it is the tightest,
/// and the default. Intel's iHD stops coding under it: measured on Intel Arc at 1080p and
/// 60 fps, its H.264 and HEVC rate controls skip every block and pad the frame with zeros up
/// to the target once the buffer or the cap binds, and its AV1 one spends a third of the
/// target, so a scroll sat at 19 to 20 dB at 2, 8, and 30 Mbit/s alike and a still screen was
/// never refined. So on that driver H.264 and HEVC run with no bound of their own, where a
/// still screen of text at 2 Mbit/s reaches 46 to 51 dB, and AV1, which takes no cap, in a
/// buffer of `IHD_AV1_BUFFER_S`, which halved its largest frame. The driver's low-delay frame
/// tolerance holds an H.264 frame to three budgets, but leaves a still screen of dense text
/// at 27 dB, every block skipped; a cap of six budgets cost HEVC 3 dB. Its VP9 refines in
/// the default buffer and keeps it.
///
/// Intel's i965 codes the H.264 of the parts before Skylake (`reencodes_against_its_buffer`)
/// through a rate control that codes a frame again, at a quantizer it predicts, for as long as
/// the frame overflows or underflows the buffer, stopping only at the quantizer's bounds. A
/// still screen's frame is a few skips at the quantizer the picture was coded at and a
/// refinement of many budgets below it, so the frame overflows the buffer at one quantizer and
/// underflows it at the next one tried, and the driver codes it forever: on Haswell at 1080p
/// and 60 fps, 17.6 and 156 kbit at 51 and 46, alternating, at 8 Mbit/s in a buffer of a frame
/// and a half, and a buffer of eight frames hung the same at 2 Mbit/s. A buffer of no size is
/// one the driver checks no frame against, so there its rate control codes each frame once, at
/// the quantizer the frames before it predict: one pass a frame at 2 to 20 Mbit/s, 17 ms at
/// worst.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ConstantRate {
    /// The session's buffer, and the frame cap where the driver takes one.
    Buffer,
    /// No buffer and no cap.
    Unbounded,
    /// A buffer of no size, which i965 checks no frame against, and no cap.
    Unchecked,
    /// A buffer of this many seconds of the target and no cap.
    Seconds(f64),
}

/// Seconds of the target iHD's AV1 rate control is given as a buffer (`ConstantRate`).
const IHD_AV1_BUFFER_S: f64 = 0.1;

/// The buffer, and the fullness it starts at, in seconds of the new target, that a target
/// changed within a sequence brings an unbounded session's rate control
/// (`ConstantRate::Unbounded`, `rate_control_at`). iHD's H.264 and HEVC rate control bounds
/// nothing past such a change: it codes the next frame at any size, banks what a still screen's
/// frames leave of the target, and spends the bank on the first frame that moves. At 2560x1280
/// and 12 Mbit/s, Arc's HEVC coded a cleanup frame of 723 kB on a change of 8 kbit/s and the
/// first moving frame after a still screen at 795 kB, 32 budgets; under this buffer they came
/// to 262 and 10 kB, the still screen to the same picture within 0.5 dB and motion after it
/// within 0.5 dB. The sequence's own key frame starts unbounded, which a buffer from there
/// starves.
const RESET_BUFFER_S: f64 = 1.0;
/// The fullness, in seconds of the new target, the buffer `RESET_BUFFER_S` starts at.
const RESET_FULLNESS_S: f64 = 0.05;

/// The rows a reconstruction is compared with its source on (`VaapiEncoder::last_psnr`): one
/// in this many.
const PSNR_ROW_STEP: usize = 8;

/// The PSNR under which a reconstruction is no picture of its source (`picture_psnr`): the
/// coarsest quantizer leaves a screen of text near 19 dB.
const UNREADABLE_DB: f32 = 12.0;

/// Drop the zero bytes a driver's constant rate pads an H.264 or HEVC frame with (iHD fills a
/// frame up to the target after the last slice): trailing zero bytes are no part of a NAL
/// unit, whose last byte carries the stop bit.
fn strip_zero_padding(out: &mut Vec<u8>, from: usize) {
    let end = out[from..]
        .iter()
        .rposition(|&b| b != 0)
        .map_or(from, |i| from + i + 1);
    out.truncate(end);
}

/// A VA display opened on a render node, terminated with the device.
pub(crate) struct Device {
    api: VaApi,
    display: VADisplay,
    _fd: OwnedFd,
    vendor: String,
    /// Whether the device encodes H.264 on AMD's VCE (`amd_vce`).
    vce: bool,
    /// Whether the device's low-power H.264 encoder codes a picture as one slice only
    /// (`whole_picture_vdenc`).
    whole_picture_vdenc: bool,
}

/// Whether the render node `fd` is an Intel part whose low-power H.264 encoder walks a picture
/// once, top to bottom, wherever its slices are cut: Skylake and Broxton, told by the PCI
/// device the kernel names, since their drivers list the entry point, and iHD a slice
/// structure, as they do for the later parts that code the cut. A picture of four slices came
/// out corrupt below the first there (HD 530), and whole from the full entry point.
fn whole_picture_vdenc(fd: c_int) -> bool {
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return false;
    }
    let id = |name: &str| {
        let path = format!(
            "/sys/dev/char/{}:{}/device/{name}",
            libc::major(stat.st_rdev),
            libc::minor(stat.st_rdev)
        );
        let text = std::fs::read_to_string(path).ok()?;
        u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
    };
    id("vendor") == Some(0x8086) && id("device").is_some_and(skylake_or_broxton)
}

/// Whether an Intel PCI device id is a Skylake or a Broxton part's.
fn skylake_or_broxton(device: u32) -> bool {
    matches!(
        device,
        0x1900..=0x19ff | 0x0a84 | 0x1a84 | 0x1a85 | 0x5a84 | 0x5a85
    )
}

/// Whether the render node `fd` is an amdgpu device whose video encoder is VCE rather than VCN.
/// The kernel reports the video blocks a device carries (`AMDGPU_INFO_HW_IP_COUNT`, the query
/// Mesa reads to pick its encoder): a VCE-generation part answers for VCE and refuses the
/// query for VCN's encoder. Any other driver is not asked.
fn amd_vce(fd: c_int) -> bool {
    #[repr(C)]
    struct Version {
        major: c_int,
        minor: c_int,
        patch: c_int,
        name_len: usize,
        name: *mut c_char,
        date_len: usize,
        date: *mut c_char,
        desc_len: usize,
        desc: *mut c_char,
    }
    #[repr(C)]
    struct Info {
        return_pointer: u64,
        return_size: u32,
        query: u32,
        ip_type: u32,
        ip_instance: u32,
        reserved: [u32; 2],
    }
    const DRM_IOCTL_VERSION: u64 = 0xc040_6400;
    const DRM_IOCTL_AMDGPU_INFO: u64 = 0x4020_6445;
    const AMDGPU_INFO_HW_IP_COUNT: u32 = 0x03;
    const AMDGPU_HW_IP_VCE: u32 = 4;
    const AMDGPU_HW_IP_VCN_ENC: u32 = 7;
    let mut name = [0u8; 16];
    let mut version = Version {
        major: 0,
        minor: 0,
        patch: 0,
        name_len: name.len(),
        name: name.as_mut_ptr() as *mut c_char,
        date_len: 0,
        date: ptr::null_mut(),
        desc_len: 0,
        desc: ptr::null_mut(),
    };
    if unsafe { libc::ioctl(fd, DRM_IOCTL_VERSION as _, &mut version as *mut Version) } != 0
        || name[..version.name_len.min(name.len())] != *b"amdgpu"
    {
        return false;
    }
    let engines = |ip_type: u32| {
        let mut count: u32 = 0;
        let mut info = Info {
            return_pointer: &mut count as *mut u32 as u64,
            return_size: 4,
            query: AMDGPU_INFO_HW_IP_COUNT,
            ip_type,
            ip_instance: 0,
            reserved: [0; 2],
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_AMDGPU_INFO as _, &mut info as *mut Info) } != 0 {
            0
        } else {
            count
        }
    };
    engines(AMDGPU_HW_IP_VCE) > 0 && engines(AMDGPU_HW_IP_VCN_ENC) == 0
}

/// The display is used from the one thread that holds the session.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { (self.api.vaTerminate)(self.display) };
    }
}

impl Device {
    /// Open the render node behind `encode_node_index` (`renderD128` when none is named) and
    /// initialize the driver on it.
    pub(crate) fn open(api: &VaApi, encode_node_index: i32) -> Result<Self, String> {
        let render_node = crate::render_node_path(encode_node_index.max(0));
        // NVIDIA's VA driver only decodes, and its constructor calls cuInit under the loader's
        // lock, while a cuInit in another thread loads libraries under CUDA's: each would wait
        // for the other.
        if crate::render_node::get_gpu_driver(encode_node_index.max(0)).contains("nvidia") {
            return Err(format!(
                "{render_node} is NVIDIA's, whose VA driver encodes nothing"
            ));
        }
        let path = CString::new(render_node.clone()).unwrap();
        let raw = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(format!(
                "{render_node}: {}",
                std::io::Error::last_os_error()
            ));
        }
        Self::on(api, unsafe { OwnedFd::from_raw_fd(raw) }, &render_node)
    }

    /// Initialize the driver on the open render node `fd`, with its messages routed to the
    /// log; `render_node` names it in errors.
    pub(crate) fn on(api: &VaApi, fd: OwnedFd, render_node: &str) -> Result<Self, String> {
        let display = unsafe { (api.vaGetDisplayDRM)(fd.as_raw_fd()) };
        if display.is_null() {
            return Err(format!("{render_node} carries no VA display"));
        }
        unsafe {
            (api.vaSetErrorCallback)(display, Some(log_error), ptr::null_mut());
            (api.vaSetInfoCallback)(display, Some(log_info), ptr::null_mut());
        }
        let (mut major, mut minor) = (0 as c_int, 0 as c_int);
        let status = unsafe { (api.vaInitialize)(display, &mut major, &mut minor) };
        if status != VA_STATUS_SUCCESS as VAStatus {
            return Err(format!(
                "{render_node}: no VA driver initialized ({})",
                error_text(api, status)
            ));
        }
        let vendor = unsafe {
            let text = (api.vaQueryVendorString)(display);
            if text.is_null() {
                String::new()
            } else {
                CStr::from_ptr(text).to_string_lossy().into_owned()
            }
        };
        let vce = amd_vce(fd.as_raw_fd());
        let whole_picture_vdenc = whole_picture_vdenc(fd.as_raw_fd());
        Ok(Self {
            api: *api,
            display,
            _fd: fd,
            vendor,
            vce,
            whole_picture_vdenc,
        })
    }

    /// Whether the driver's video processor, converting to 4:2:0, reads a linear surface at a
    /// pitch rounded up to 64 bytes rather than the one its import declares, as Intel's does:
    /// such a surface converts sheared unless its pitch is already a multiple of 64.
    fn rounds_linear_pitch(&self) -> bool {
        self.vendor.contains("Intel")
    }

    /// The quantizer curve the driver's sessions read: Intel's has its own where its encoders
    /// were measured apart from AMD's.
    fn hardware(&self) -> Hardware {
        if self.vendor.contains("Intel") {
            Hardware::VaapiIntel
        } else {
            Hardware::Vaapi
        }
    }

    /// Whether the device encodes on AMD's VCN, through Mesa's radeonsi.
    fn vcn(&self) -> bool {
        self.vendor.contains("radeonsi") && !self.vce
    }

    /// Whether an H.264 picture of `entrypoint` is left as one slice (`SLICES`): on AMD's VCE,
    /// and on a low-power encoder that codes no other cut.
    fn one_slice_h264(&self, entrypoint: VAEntrypoint) -> bool {
        self.vce || (self.whole_picture_vdenc && entrypoint == VAEntrypointEncSliceLP)
    }

    /// Whether the HEVC picture and slice headers enable loop filtering across slice edges.
    ///
    /// Intel's Gen9 HEVC encoder (`iHD` on `VAEntrypointEncSlice`, reporting no
    /// `VAConfigAttribEncHEVCBlockSizes`) hardcodes `SliceLoopFilterAcrossSlicesEnabledFlag = 0`
    /// in its PAK slice state (`MhwVdboxHcpInterfaceG9` and `MhwVdboxHcpInterfaceG9Kbl`), so
    /// its reconstructed DPB never filters across slice edges regardless of what the PPS or slice
    /// parameters ask for. On Gen11+ (`VAEntrypointEncSliceLP`, and `VAEntrypointEncSlice`
    /// reporting block sizes) and other drivers, filtering across slice edges matches the PPS.
    fn hevc_loop_filter_across_slices(
        &self,
        entrypoint: VAEntrypoint,
        block_sizes: Option<u32>,
    ) -> bool {
        !(self.vendor.contains("iHD")
            && entrypoint == VAEntrypointEncSlice
            && block_sizes.is_none())
    }

    /// Whether a session keeps anchors (`ReferenceWindow::with_anchors`): the driver codes a
    /// picture from the reference it is named, as radeonsi's VCE (H.264) and UVD (H.265) were
    /// measured to (`vaapi_predicts_past_a_lost_frame`, `vaapi_predicts_from_an_anchor`); others
    /// are not yet. H.264 keeps one, long-term; H.265 keeps two, listed as short-term pictures in
    /// every reference picture set, as NVENC's are.
    fn keeps_anchors(&self) -> bool {
        self.vendor.contains("radeonsi")
    }

    /// Whether a frame's reconstructed-picture surface holds its reconstruction, so that a
    /// session can read it back (`VaapiEncoder::measure`). Mesa's drivers give no such
    /// reading. An encoder that keeps its reconstructions in a buffer of its own, as
    /// radeonsi's does before VCN 5, leaves the surface without storage, and `vaDeriveImage`
    /// has Mesa allocate some: no picture of the frame, and storage Mesa 25.0 can lose when
    /// it drops the surface from its reference list. A buffer lost that way, the size of a
    /// picture, stays mapped past the session and its display until the process ends.
    fn reads_reconstructions(&self) -> bool {
        !self.vendor.contains("Mesa Gallium")
    }

    /// Whether the driver's rate control stops coding in a buffer of a frame or two, as Intel's
    /// iHD does (`ConstantRate`).
    fn starves_in_a_small_buffer(&self) -> bool {
        self.vendor.contains("iHD")
    }

    /// Whether the driver's H.264 rate control codes a frame again until it fits the buffer
    /// (`ConstantRate::Unchecked`): i965 on the parts it encodes through its own rate control,
    /// named in its vendor string, Sandy Bridge to Broadwell and CherryView. From Skylake on it
    /// runs the rate control in a GPU kernel that codes a frame once.
    fn reencodes_against_its_buffer(&self) -> bool {
        self.vendor.contains("i965")
            && [
                "Sandybridge",
                "Ivybridge",
                "Bay Trail",
                "Haswell",
                "Broadwell",
                "CherryView",
            ]
            .iter()
            .any(|part| self.vendor.contains(part))
    }

    /// The highest H.264 `level_idc` the driver's sequence parameters may name
    /// (`Negotiated::h264_driver_level`). iHD's level table ends at 5.2: above it its rate
    /// control is handed a maximum frame size of 0 (`GetProfileLevelMaxFrameSize`), and every
    /// constant-rate picture after the key frame comes out undecodable past its first rows a
    /// slice (29 of 30 at 2160p and 75 fps on an Arc A750,
    /// `vaapi_h264_constant_rate_decodes_above_level_5_2`), where a constant quantizer, which
    /// runs no rate control, decodes clean. Told 5.2, its frame cap stays above any frame.
    fn h264_driver_level(&self) -> u32 {
        if self.vendor.contains("iHD") {
            52
        } else {
            u32::MAX
        }
    }

    fn check(&self, status: VAStatus, what: &str) -> Result<(), String> {
        if status == VA_STATUS_SUCCESS as VAStatus {
            Ok(())
        } else {
            Err(format!("{what}: {}", error_text(&self.api, status)))
        }
    }

    /// The profiles the driver lists.
    fn profiles(&self) -> Result<Vec<VAProfile>, String> {
        let mut profiles = vec![
            0 as VAProfile;
            unsafe { (self.api.vaMaxNumProfiles)(self.display) }.max(0) as usize
        ];
        let mut listed: c_int = 0;
        self.check(
            unsafe {
                (self.api.vaQueryConfigProfiles)(self.display, profiles.as_mut_ptr(), &mut listed)
            },
            "vaQueryConfigProfiles",
        )?;
        profiles.truncate(listed.max(0) as usize);
        Ok(profiles)
    }

    /// The encode entry points of `profile`, the low-power one first, since recent Intel
    /// generations expose it as the only one for HEVC, VP9, and AV1 and it is the shorter path
    /// where both exist; a session the low-power one cannot serve, such as a constant-rate one
    /// where it runs constant quantizer only, takes the full one. Empty where the profile
    /// encodes on neither. H.264 on a part whose low-power encoder codes one slice a picture
    /// takes the full one first instead (`on_device`).
    fn encode_entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        let mut entrypoints = vec![
            0 as VAEntrypoint;
            unsafe { (self.api.vaMaxNumEntrypoints)(self.display) }.max(0)
                as usize
        ];
        let mut listed: c_int = 0;
        let status = unsafe {
            (self.api.vaQueryConfigEntrypoints)(
                self.display,
                profile,
                entrypoints.as_mut_ptr(),
                &mut listed,
            )
        };
        if status != VA_STATUS_SUCCESS as VAStatus {
            return Vec::new();
        }
        let listed = &entrypoints[..listed.max(0) as usize];
        [VAEntrypointEncSliceLP, VAEntrypointEncSlice]
            .into_iter()
            .filter(|e| listed.contains(e))
            .collect()
    }

    /// One configuration attribute of a profile and entry point, None where the driver does
    /// not report it.
    fn attribute(
        &self,
        profile: VAProfile,
        entrypoint: VAEntrypoint,
        kind: VAConfigAttribType,
    ) -> Option<u32> {
        let mut attrib = VAConfigAttrib {
            type_: kind,
            value: 0,
        };
        let status = unsafe {
            (self.api.vaGetConfigAttributes)(self.display, profile, entrypoint, &mut attrib, 1)
        };
        (status == VA_STATUS_SUCCESS as VAStatus && attrib.value != VA_ATTRIB_NOT_SUPPORTED)
            .then_some(attrib.value)
    }

    /// The surface attributes a configuration reports, asked for the way libva wants: once
    /// for the count, once for the values. Empty where the driver reports none.
    fn surface_attributes(&self, config: VAConfigID) -> Vec<VASurfaceAttrib> {
        let mut count: c_uint = 0;
        let mut attribs: Vec<VASurfaceAttrib> = Vec::new();
        for pass in 0..2 {
            let list = if pass == 0 {
                ptr::null_mut()
            } else {
                attribs.as_mut_ptr()
            };
            if unsafe {
                (self.api.vaQuerySurfaceAttributes)(self.display, config, list, &mut count)
            } != VA_STATUS_SUCCESS as VAStatus
            {
                return Vec::new();
            }
            attribs.resize(count as usize, unsafe { std::mem::zeroed() });
        }
        attribs
    }

    /// The surface formats a configuration renders into, empty where it constrains none.
    fn surface_fourccs(&self, config: VAConfigID) -> Vec<u32> {
        self.surface_attributes(config)
            .iter()
            .filter(|a| a.type_ == VASurfaceAttribPixelFormat)
            .map(|a| unsafe { a.value.value.i } as u32)
            .collect()
    }

    /// The memory types a configuration's surfaces may be created over
    /// (`VA_SURFACE_ATTRIB_MEM_TYPE_*`), None where it lists none.
    fn memory_types(&self, config: VAConfigID) -> Option<u32> {
        self.surface_attributes(config)
            .iter()
            .find(|a| a.type_ == VASurfaceAttribMemoryType)
            .map(|a| unsafe { a.value.value.i } as u32)
    }

    /// The surface alignment a configuration asks for, as `(width, height)`, one where it
    /// asks none.
    fn surface_alignment(&self, config: VAConfigID) -> (u32, u32) {
        self.surface_attributes(config)
            .iter()
            .find(|a| a.type_ == VASurfaceAttribAlignmentSize)
            .map(|a| {
                let v = unsafe { a.value.value.i } as u32;
                (1 << (v & 0xf), 1 << ((v & 0xf0) >> 4))
            })
            .unwrap_or((1, 1))
    }

    /// Surfaces of `fourcc` at `width` x `height`, `count` of them, on the driver's own memory.
    fn create_surfaces(
        &self,
        rt_format: u32,
        fourcc: u32,
        width: u32,
        height: u32,
        count: usize,
    ) -> Result<Vec<VASurfaceID>, String> {
        let mut attrib: VASurfaceAttrib = unsafe { std::mem::zeroed() };
        attrib.type_ = VASurfaceAttribPixelFormat;
        attrib.flags = VA_SURFACE_ATTRIB_SETTABLE;
        attrib.value.type_ = VAGenericValueTypeInteger;
        attrib.value.value.i = fourcc as i32;
        let mut surfaces = vec![VA_INVALID_SURFACE; count];
        self.check(
            unsafe {
                (self.api.vaCreateSurfaces)(
                    self.display,
                    rt_format,
                    width,
                    height,
                    surfaces.as_mut_ptr(),
                    count as c_uint,
                    &mut attrib,
                    1,
                )
            },
            &format!(
                "this VA-API driver allocates no {} surfaces",
                fourcc_name(fourcc)
            ),
        )?;
        Ok(surfaces)
    }

    fn destroy_surfaces(&self, surfaces: &mut [VASurfaceID]) {
        if !surfaces.is_empty() {
            unsafe {
                (self.api.vaDestroySurfaces)(
                    self.display,
                    surfaces.as_mut_ptr(),
                    surfaces.len() as c_int,
                )
            };
        }
    }

    fn create_buffer(
        &self,
        context: VAContextID,
        kind: VABufferType,
        data: &[u8],
    ) -> Result<VABufferID, String> {
        self.create_buffer_raw(
            context,
            kind,
            data.len() as c_uint,
            data.as_ptr() as *mut c_void,
        )
    }

    /// A buffer the driver fills, created without initial data: iHD refuses a coded buffer
    /// handed any.
    fn create_output_buffer(
        &self,
        context: VAContextID,
        kind: VABufferType,
        size: u32,
    ) -> Result<VABufferID, String> {
        self.create_buffer_raw(context, kind, size as c_uint, ptr::null_mut())
    }

    fn create_buffer_raw(
        &self,
        context: VAContextID,
        kind: VABufferType,
        size: c_uint,
        data: *mut c_void,
    ) -> Result<VABufferID, String> {
        let mut id = VA_INVALID_ID;
        self.check(
            unsafe {
                (self.api.vaCreateBuffer)(self.display, context, kind, size, 1, data, &mut id)
            },
            &format!("vaCreateBuffer(type {kind})"),
        )?;
        Ok(id)
    }
}

fn error_text(api: &VaApi, status: VAStatus) -> String {
    let text = unsafe { (api.vaErrorStr)(status) };
    if text.is_null() {
        format!("VA status {status}")
    } else {
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    }
}

/// The video codecs the VA-API driver of the render node behind `encode_node_index` encodes:
/// those one of whose profiles the driver lists with an encode entry point, which is what
/// `vainfo` reports and what a session checks first. The device is opened the way a session
/// opens it and released. An error names the step that failed: no such node, no VA driver on
/// it, or a libva the probe cannot reach.
pub(crate) fn probe_codecs(encode_node_index: i32) -> Result<Vec<Served>, String> {
    probe_codecs_on(&Device::open(&libva()?, encode_node_index)?)
}

/// A codec a device encodes, with the formats it encodes the codec in.
pub(crate) type Served = (Codec, super::Formats);

/// `probe_codecs` on an open device: each codec a profile of its 8-bit 4:2:0 ladder encodes,
/// and whether the profile each other format's session opens under encodes and renders that
/// format's surfaces too.
pub(crate) fn probe_codecs_on(device: &Device) -> Result<Vec<Served>, String> {
    let profiles = device.profiles()?;
    let entrypoints = |profile: VAProfile| {
        if profiles.contains(&profile) {
            device.encode_entrypoints(profile)
        } else {
            Vec::new()
        }
    };
    Ok(Codec::VIDEO
        .into_iter()
        .filter(|&codec| {
            profile_ladder(codec, false, 8)
                .into_iter()
                .any(|p| !entrypoints(p).is_empty())
        })
        .map(|codec| {
            let carries = |fullcolor: bool, bit_depth: u32| {
                profile_ladder(codec, fullcolor, bit_depth)
                    .into_iter()
                    .any(|p| {
                        entrypoints(p).into_iter().any(|e| {
                            device
                                .attribute(p, e, VAConfigAttribRTFormat)
                                .is_none_or(|f| f & rt_format(fullcolor, bit_depth) != 0)
                        })
                    })
            };
            (
                codec,
                super::Formats {
                    fullcolor: carries(true, 8),
                    ten_bit: [carries(false, 10), carries(true, 10)],
                    constant_rate_streams: codec == Codec::H264
                        && device.reencodes_against_its_buffer(),
                },
            )
        })
        .collect())
}

/// The VA profiles a session opens under, in order of preference: for 8-bit 4:2:0, the ones
/// such a session comes up as; for 4:4:4 or 10 bits, the profile that carries the format, or
/// nothing where the codec has none the session serves. AV1's main profile carries both of
/// its depths, told apart by the surface format.
fn profile_ladder(codec: Codec, fullcolor: bool, bit_depth: u32) -> Vec<VAProfile> {
    match (codec, fullcolor, bit_depth) {
        (Codec::H264, false, 8) => vec![
            VAProfileH264High,
            VAProfileH264Main,
            VAProfileH264ConstrainedBaseline,
        ],
        (Codec::H265, false, 8) => vec![VAProfileHEVCMain],
        (Codec::H265, false, 10) => vec![VAProfileHEVCMain10],
        (Codec::H265, true, 8) => vec![VAProfileHEVCMain444],
        (Codec::H265, true, 10) => vec![VAProfileHEVCMain444_10],
        (Codec::Vp8, false, 8) => vec![VAProfileVP8Version0_3],
        (Codec::Vp9, false, 8) => vec![VAProfileVP9Profile0],
        (Codec::Vp9, true, 8) => vec![VAProfileVP9Profile1],
        (Codec::Vp9, false, 10) => vec![VAProfileVP9Profile2],
        (Codec::Vp9, true, 10) => vec![VAProfileVP9Profile3],
        (Codec::Av1, false, 8 | 10) => vec![VAProfileAV1Profile0],
        _ => Vec::new(),
    }
}

/// The parameter buffers of one picture, in the order they are rendered.
pub(super) struct Buffers {
    entries: Vec<(VABufferType, Vec<u8>)>,
}

impl Buffers {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// One parameter structure as a buffer of its type.
    pub(super) fn push<T: Copy>(&mut self, kind: VABufferType, value: &T) {
        let bytes = unsafe {
            std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>())
        };
        self.entries.push((kind, bytes.to_vec()));
    }

    /// One miscellaneous parameter, behind the header naming its type.
    pub(super) fn push_misc<T: Copy>(&mut self, kind: VAEncMiscParameterType, value: &T) {
        let mut bytes = kind.to_ne_bytes().to_vec();
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>())
        });
        self.entries.push((VAEncMiscParameterBufferType, bytes));
    }

    /// One packed header: its parameter buffer, then its bytes.
    pub(super) fn push_packed(&mut self, kind: u32, bytes: &[u8], bit_length: u32) {
        let param = VAEncPackedHeaderParameterBuffer {
            type_: kind,
            bit_length,
            has_emulation_bytes: 1,
            va_reserved: [0; 4],
        };
        self.push(VAEncPackedHeaderParameterBufferType, &param);
        self.entries
            .push((VAEncPackedHeaderDataBufferType, bytes.to_vec()));
    }

    /// One packed slice header (`VAEncPackedHeaderSlice`): unescaped RBSP behind the start code
    /// and NAL header (`has_emulation_bytes = 0`) where the driver's hardware packetizer escapes
    /// slice headers itself (`Negotiated::unescaped_slice_headers`), and pre-escaped
    /// (`has_emulation_bytes = 1`) elsewhere. Intel's iHD driver implements `has_emulation_bytes`
    /// on `VAEncPackedHeaderSlice` by loading the whole header's byte length into the hardware
    /// packetizer's four-bit `SkipEmulationByteCount` field (`0..=15`) instead of turning
    /// hardware emulation-prevention insertion off: any slice header past 15 bytes (such as H.264
    /// slice 1 at 1440p once `idr_pic_id` reaches 127, or an HEVC slice carrying a full reference
    /// picture set) overflows that four-bit skip count, double-escaping `0x00 0x00 0x03` on
    /// `VAEntrypointEncSliceLP` and escaping the `0x00 0x00 0x00 0x01` start code itself into
    /// `0x00 0x00 03 00 01` on `VAEntrypointEncSlice`. Handed `has_emulation_bytes = 0`, iHD
    /// counts only the start code (`4` bytes here, always within `0..=15`) into
    /// `SkipEmulationByteCount` and lets the packetizer escape the rest of the header.
    pub(super) fn push_packed_slice(
        &mut self,
        nal_header: &[u8],
        rbsp: &[u8],
        rbsp_bits: u32,
        unescaped: bool,
    ) {
        if unescaped {
            let mut bytes = Vec::with_capacity(4 + nal_header.len() + rbsp.len());
            bytes.extend_from_slice(&[0, 0, 0, 1]);
            bytes.extend_from_slice(nal_header);
            bytes.extend_from_slice(rbsp);
            let bits = 8 * (4 + nal_header.len() as u32) + rbsp_bits;
            let param = VAEncPackedHeaderParameterBuffer {
                type_: VAEncPackedHeaderSlice,
                bit_length: bits,
                has_emulation_bytes: 0,
                va_reserved: [0; 4],
            };
            self.push(VAEncPackedHeaderParameterBufferType, &param);
            self.entries.push((VAEncPackedHeaderDataBufferType, bytes));
        } else {
            let header = super::bits::nal_unit(nal_header, rbsp);
            let bits = 8 * (header.len() as u32 - rbsp.len() as u32) + rbsp_bits;
            self.push_packed(VAEncPackedHeaderSlice, &header, bits);
        }
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &[(VABufferType, Vec<u8>)] {
        &self.entries
    }
}

/// What the session negotiated at open, which the codec arms read.
#[derive(Clone, Copy)]
pub(super) struct Negotiated {
    pub profile: VAProfile,
    pub entrypoint: VAEntrypoint,
    /// The packed headers the driver takes, `VA_ENC_PACKED_HEADER_*` bits.
    pub packed: u32,
    /// Whether `VAEncPackedHeaderSlice` buffers are handed to the driver without emulation
    /// prevention bytes (`has_emulation_bytes = 0`, on Intel's iHD).
    pub unescaped_slice_headers: bool,
    /// The rate-control mode, `VA_RC_CQP` or `VA_RC_CBR`.
    pub rc_mode: u32,
    pub width: u32,
    pub height: u32,
    pub fps: FrameRate,
    pub bits_per_second: u32,
    /// The reference frames the decoded picture buffer holds.
    pub dpb: u32,
    /// The level the decoded picture buffer was sized for, the lowest an H.264 or HEVC
    /// sequence declares.
    pub dpb_level: u32,
    pub fullcolor: bool,
    pub bit_depth: u32,
    /// The quantizer bounds of a constant-rate session in the codec's own domain, 0 for none.
    pub min_qp: u32,
    pub max_qp: u32,
    /// The finest quantizer the entry point codes a constant-quantizer picture at
    /// (`h265::INTEL_LOW_POWER_MIN_QP` on Intel's low-power HEVC encoder, 1 elsewhere).
    pub qp_floor: u32,
    /// Whether the driver's rate control codes its quantizer in every coding unit as a delta
    /// from the slice's (Intel's full HEVC encoder), which the slice's quantizer then has to keep
    /// within the syntax's range (`h265::Arm::configure`).
    pub unit_qp_deltas: bool,
    /// The highest H.264 level the driver is told (`Device::h264_driver_level`); the
    /// packed SPS still declares the level the stream needs.
    pub h264_driver_level: u32,
    /// The regions of interest a frame may name with a quantizer delta
    /// (`VAConfigAttribEncROI`), 0 where the driver takes none, or none under its rate control
    /// at a constant rate.
    pub roi_regions: u32,
}

/// One frame as the codec arms see it: what it is, where its reconstruction and coded output
/// go, and what it may predict from.
pub(super) struct Frame<'a> {
    pub key: bool,
    /// The session's count of encoded frames.
    pub pts: u64,
    /// The count at the last key frame, where a codec's own counters restart.
    pub key_pts: u64,
    pub recon: VASurfaceID,
    pub coded: VABufferID,
    /// The frame predicted from, by timestamp and reconstruction surface.
    pub reference: Option<(u64, VASurfaceID)>,
    /// Every frame the decoder holds, oldest first, with the surface each was reconstructed
    /// into and whether a client lost it.
    pub held: &'a [(u64, VASurfaceID, bool)],
    /// Whether the session keeps long-term anchors, its key frame the first.
    pub anchored: bool,
    /// The long-term index the frame is marked under, an anchor (`ReferenceWindow::plan_anchor`).
    pub anchor: Option<u8>,
    /// The anchors among `held`, by timestamp, with the long-term index each is marked under.
    pub long_term: &'a [(u64, u8)],
    /// The quantizer, in the codec's domain, of a constant-quantizer session.
    pub qp: u32,
    /// VP8's buffer plan.
    pub slots: SlotPlan,
    /// The surface each VP8 buffer holds, LAST, GOLDEN, ALTREF.
    pub slot_surfaces: [VASurfaceID; 3],
}

impl Frame<'_> {
    /// The frame a predicted picture searches after its reference, as AV1's and VP9's GOLDEN:
    /// the newest the decoder holds from before the one it predicts from, since its key frame
    /// and not lost, which every client that decoded the reference decoded too, since the window
    /// forgets every frame after a loss. A window that keeps anchors or reads acknowledgments
    /// holds frames some client may lack, so a session that keeps either must not name this one.
    /// Intel's motion search (Arc A750) against the reference alone codes a desktop scrolling
    /// under a still panel poorly, every other frame two to three times the size of the one
    /// before; searching the frame before as well took a 1080p scroll from 31.4 to 12.2 kB a
    /// frame at 0.8 dB more on AV1, as FFmpeg's AV1 encoder over the same driver codes it
    /// (11.1 kB), and from 47.6 to 24.7 kB at 0.5 dB more on VP9 (Alder Lake-N, whose search
    /// copes with the panel, 18.8 to 17.7), at the same encode time. `None` for a key frame and
    /// a frame with no such frame to search.
    pub fn golden(&self) -> Option<(u64, VASurfaceID)> {
        let (reference, _) = self.reference.filter(|_| !self.key)?;
        self.held
            .iter()
            .rev()
            .find(|&&(pts, _, lost)| !lost && pts >= self.key_pts && pts < reference)
            .map(|&(pts, surface, _)| (pts, surface))
    }
}

/// The codec arm of a session.
enum Arm {
    H264(Box<h264::Arm>),
    H265(h265::Arm),
    Vp8(vp8::Arm),
    Vp9(vp9::Arm),
    Av1(av1::Arm),
}

impl Arm {
    /// The surface alignment the codec's blocks want.
    fn alignment(&self) -> (u32, u32) {
        match self {
            Arm::H264(_) | Arm::Vp8(_) => (16, 16),
            Arm::H265(a) => a.alignment(),
            Arm::Vp9(_) => (64, 64),
            Arm::Av1(a) => a.alignment(),
        }
    }

    /// The packed headers the codec writes itself.
    fn wanted_packed(&self) -> u32 {
        match self {
            Arm::H264(_) | Arm::H265(_) => {
                VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_SLICE
            }
            Arm::Av1(_) => VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE,
            Arm::Vp8(_) | Arm::Vp9(_) => 0,
        }
    }

    /// Whether the session can name what a frame predicts from and leave a lost one out: the
    /// codecs whose headers the session writes need the driver to take them, since a driver
    /// writing its own slice headers names the references it chooses.
    fn tracks_references(&self, packed: u32) -> bool {
        match self {
            Arm::H264(_) | Arm::H265(_) => packed & VA_ENC_PACKED_HEADER_SLICE != 0,
            Arm::Av1(_) => packed & VA_ENC_PACKED_HEADER_PICTURE != 0,
            Arm::Vp8(_) | Arm::Vp9(_) => true,
        }
    }

    fn sequence(&mut self, negotiated: &Negotiated, out: &mut Buffers) {
        match self {
            Arm::H264(a) => a.sequence(negotiated, out),
            Arm::H265(a) => a.sequence(negotiated, out),
            Arm::Vp8(a) => a.sequence(negotiated, out),
            Arm::Vp9(a) => a.sequence(negotiated, out),
            Arm::Av1(a) => a.sequence(negotiated, out),
        }
    }

    /// The level the codec's sequence names for the configured geometry and rate, zero for a
    /// codec that names none.
    fn level(&self) -> u32 {
        match self {
            Arm::H264(a) => a.level(),
            Arm::H265(a) => a.level(),
            Arm::Av1(a) => a.level(),
            Arm::Vp8(_) | Arm::Vp9(_) => 0,
        }
    }

    fn picture(
        &mut self,
        negotiated: &Negotiated,
        frame: &Frame,
        out: &mut Buffers,
    ) -> Result<(), String> {
        match self {
            Arm::H264(a) => a.picture(negotiated, frame, out),
            Arm::H265(a) => a.picture(negotiated, frame, out),
            Arm::Vp8(a) => a.picture(negotiated, frame, out),
            Arm::Vp9(a) => a.picture(negotiated, frame, out),
            Arm::Av1(a) => a.picture(negotiated, frame, out),
        }
    }
}

/// The references a session keeps: a decoded picture buffer, or VP8's three buffers.
enum References {
    Window(ReferenceWindow),
    Slots(ReferenceSlots),
}

/// The host frame's way onto a surface: through the surface's own image where the driver
/// derives one, else through an image the driver copies in.
struct HostUpload {
    surface: VASurfaceID,
    fourcc: u32,
    derive: bool,
    image: Option<VAImage>,
}

/// The dmabuf imports a zero-copy session keeps, past the few buffers any capture cycles.
const DMABUF_IMPORTS: usize = 8;

/// Quality index steps finer than the paint-over one a refined block is coded at
/// (`VaapiEncoder::refines`): on Intel's iHD (N97) 1080p H.264 text beside a video went from
/// 41.3 dB to 44.1, 45.4, and 47.1 at a constant quantizer at 0, 3, and 6 steps finer, where the
/// driver's cleanup of the still screen reaches 46.2; at a constant rate, held to `REFINE_REACH`,
/// from 31.0 to 33.3 at 8 Mbit/s and from 19.0 to 21.1 at 2, the video unchanged.
const REFINE_FINER: u32 = 3;

/// The most quantizer steps off the frame's own a region refined at a constant rate is coded at
/// (`VaapiEncoder::refines`): on Intel's iHD (N97, H.264 on the low-power entry point, 3 Mbit/s
/// CBR at 1080p60) a region 10 finer came out at a quantizer 7 under the rest with the rate held,
/// 25 finer at 20 under it at 54 Mbit/s, the rate control lost; 5 finer, a delta the driver
/// codes natively, moved nothing.
const REFINE_REACH: u32 = 10;

/// The zones Intel's low-power H.264 encoder codes regions of interest in natively.
const INTEL_VDENC_NATIVE_ROI: u32 = 3;

/// The regions of interest a frame may name (`Negotiated::roi_regions`), from the driver's
/// `VAConfigAttribEncROI`: none where it reports none, or at a constant rate whose rate control
/// takes no quantizer deltas (bit 9). On Intel's low-power entry point at a constant quantizer
/// no more than `INTEL_VDENC_NATIVE_ROI`: iHD's VDEnc from Gen9 to Gen12 copies the delta of
/// every region it is handed into a stack array of three when they share at most three deltas,
/// which one refinement always does, so a fourth region writes past it and a frame naming a
/// dozen aborted the process on `__stack_chk_fail` inside `vaEndPicture` (N97, a window dragged
/// at 144 fps). Its rate control hands the regions to the firmware instead.
fn roi_regions(
    attribute: Option<u32>,
    hardware: Hardware,
    entrypoint: VAEntrypoint,
    cbr: bool,
) -> u32 {
    let Some(v) = attribute else {
        return 0;
    };
    let qp_deltas_under_rate_control = v & (1 << 9) != 0;
    if cbr && !qp_deltas_under_rate_control {
        return 0;
    }
    let regions = v & 0xff;
    if !cbr && hardware == Hardware::VaapiIntel && entrypoint == VAEntrypointEncSliceLP {
        regions.min(INTEL_VDENC_NATIVE_ROI)
    } else {
        regions
    }
}

/// One VA-API encoder session, hardware, for one capture.
pub struct VaapiEncoder {
    codec: Codec,
    input: Input,
    device: Arc<Device>,
    config: VAConfigID,
    context: VAContextID,
    vpp_config: VAConfigID,
    vpp_context: VAContextID,
    /// The color standard the video processor is told to convert from and to.
    vpp_standards: (VAProcColorStandardType, VAProcColorStandardType),
    /// The color the session declares and asks its video processor for (`declared_color`).
    color: ColorDescription,
    negotiated: Negotiated,
    fourcc: u32,
    rt_format: u32,
    surface_width: u32,
    surface_height: u32,
    low_power: bool,
    /// The most frames its settings let an H.264 or H.265 session keep for reference
    /// (`reference_frames`), as it opened or was last asked to deepen (`deepen_references`).
    reference_cap: u32,
    /// The reconstruction surfaces, one more than the frames the decoder holds.
    recon: Vec<VASurfaceID>,
    /// The converted picture the encoder reads.
    converted: Vec<VASurfaceID>,
    host: Option<HostUpload>,
    /// The surface over each dmabuf a zero-copy session encoded, by fd, oldest first, at most
    /// `DMABUF_IMPORTS` (`dmabuf_surface`).
    imports: Vec<(i32, DmaBufIdentity, VASurfaceID)>,
    /// Whether a dmabuf is imported through the PRIME 2 descriptor (`import_dmabuf`): where the
    /// video processor's configuration lists that memory type, or lists none at all.
    imports_prime2: bool,
    coded: VABufferID,
    arm: Arm,
    references: Option<References>,
    /// The frames encoded and the count at the last key frame, which a session that tracks no
    /// references keeps itself; a tracked one keeps both in its references.
    frame_count: u64,
    key_count: u64,
    /// The surface each held frame was reconstructed into, by timestamp.
    surfaces_of: HashMap<u64, VASurfaceID>,
    last_reference: Reference,
    rate: RateSettings,
    qp: u32,
    /// The quantizer the next frame is held at (`hold_quantizer`).
    held: Option<u32>,
    /// The blocks the next frame of the rate control's refines (`refine_blocks`), and the
    /// regions of interest of the frame being issued (`roi_parameter`).
    refinement: Option<crate::ledger::Refinement>,
    roi: Vec<VAEncROI>,
    /// Whether the driver caps each coded frame at the size a constant-rate session names.
    frame_cap: bool,
    /// The bytes of the last coded frame, padding aside.
    last_bytes: Option<usize>,
    /// The rate the next frame is coded at, a cleanup frame's (`cap`), where it differs from the session's.
    cleanup_bps: Option<u32>,
    /// The rate the driver last coded a frame at, told by a sequence or a cleanup frame, and the
    /// frames coded at it since and their bytes (`settled`). A key frame at the same rate leaves the
    /// rate control where it is.
    sent_bps: u32,
    sent_frames: u32,
    sent_bytes: usize,
    /// The quality index of the average quantizer the driver reported for it.
    last_quality: Option<u32>,
    /// Whether the next frame is measured, the last measurement (`last_psnr`), and whether
    /// the driver's surfaces have been readable so far (`measures`).
    measure: bool,
    last_psnr: Option<f32>,
    measures: bool,
    /// The quality level asked of the driver: the highest it takes, its fastest, where libva's
    /// level 1 is the best quality and the slowest; None where it reports none.
    quality_level: Option<u32>,
    /// Whether the next frame opens a sequence: a key frame carrying the sequence parameters
    /// and the rate control.
    sequence_start: bool,
    /// The level the last sequence named (`Arm::level`), which a constant-rate target taken
    /// with a picture has to stay within.
    declared_level: u32,
    omit_headers: bool,
    fresh: bool,
    /// The reorder bound the H.264 stream is held to. A driver may write its own sequence
    /// parameter set in place of the session's (radeonsi's VCE did before Mesa 25.0, declaring no
    /// restriction or a depth of three), and the session submits every picture in the order it
    /// is shown, so the bound is written whatever the driver's picture order count. Such a set is
    /// written to allow gaps in `frame_num` too, as the session's own does.
    reorder: NoReorder,
}

unsafe impl Send for VaapiEncoder {}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        let api = self.device.api;
        let display = self.device.display;
        unsafe {
            if self.coded != VA_INVALID_ID {
                (api.vaDestroyBuffer)(display, self.coded);
            }
            if let Some(host) = &self.host
                && let Some(image) = host.image
            {
                (api.vaDestroyImage)(display, image.image_id);
            }
            if self.vpp_context != VA_INVALID_ID {
                (api.vaDestroyContext)(display, self.vpp_context);
            }
            if self.context != VA_INVALID_ID {
                (api.vaDestroyContext)(display, self.context);
            }
            let mut surfaces = self.recon.clone();
            surfaces.extend(&self.converted);
            surfaces.extend(self.host.iter().map(|h| h.surface));
            surfaces.extend(self.imports.iter().map(|i| i.2));
            self.device.destroy_surfaces(&mut surfaces);
            if self.vpp_config != VA_INVALID_ID {
                (api.vaDestroyConfig)(display, self.vpp_config);
            }
            if self.config != VA_INVALID_ID {
                (api.vaDestroyConfig)(display, self.config);
            }
        }
    }
}

impl VaapiEncoder {
    /// Stand up a session for `codec` on the render node the settings select, fed through
    /// `input`, with the libva of this process.
    pub fn new(settings: &CaptureSettings, codec: Codec, input: Input) -> Result<Self, String> {
        if !codec.is_video() {
            return Err("JPEG has no VA-API encoder".into());
        }
        Self::on_device(
            Arc::new(Device::open(&libva()?, settings.encode_node_index)?),
            settings,
            codec,
            input,
        )
    }

    /// `new` on an open device.
    pub(crate) fn on_device(
        device: Arc<Device>,
        settings: &CaptureSettings,
        codec: Codec,
        input: Input,
    ) -> Result<Self, String> {
        let fullcolor = settings.video_fullcolor && codec.fullcolor();
        let depths: &[u32] = if settings.video_bit_depth >= 10 && codec.high_bit_depth() {
            &[10, 8]
        } else {
            &[8]
        };
        let listed = device.profiles()?;
        let mut last = None;
        for &bit_depth in depths {
            let served = profile_ladder(codec, fullcolor, bit_depth)
                .into_iter()
                .filter(|p| listed.contains(p))
                .map(|p| (p, device.encode_entrypoints(p)))
                .find(|(_, entrypoints)| !entrypoints.is_empty());
            let Some((profile, mut entrypoints)) = served else {
                last.get_or_insert_with(|| {
                    format!(
                        "this VA-API driver encodes no {} {} at {bit_depth} bits",
                        codec.display(),
                        super::chroma_name(fullcolor)
                    )
                });
                continue;
            };
            if codec == Codec::H264 && device.whole_picture_vdenc {
                entrypoints.sort_by_key(|&e| e == VAEntrypointEncSliceLP);
                crate::log::debug!(
                    "[vaapi] This device's low-power H.264 encoder codes one slice a picture: {}",
                    if entrypoints[0] == VAEntrypointEncSliceLP {
                        "the driver offers no full entry point, so the session codes one slice."
                    } else {
                        "H.264 tries the full entry point first."
                    }
                );
            }
            for entrypoint in entrypoints {
                for &fourcc in surface_fourccs(fullcolor, bit_depth) {
                    match Self::open(
                        &device, settings, codec, input, profile, entrypoint, fourcc, fullcolor,
                        bit_depth,
                    ) {
                        Ok(session) => return Ok(session),
                        Err(e) => last = Some(e),
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| "no VA-API surface format to try".into()))
    }

    /// One bring-up on `fourcc` surfaces: the encode configuration and its attributes, the
    /// surfaces, the encode and processing contexts, and the codec arm.
    #[allow(clippy::too_many_arguments)]
    fn open(
        device: &Arc<Device>,
        settings: &CaptureSettings,
        codec: Codec,
        input: Input,
        profile: VAProfile,
        entrypoint: VAEntrypoint,
        fourcc: u32,
        fullcolor: bool,
        bit_depth: u32,
    ) -> Result<Self, String> {
        let api = device.api;
        let rate = RateSettings::new(settings).uncapped();
        let rc_mode = if rate.cbr { VA_RC_CBR } else { VA_RC_CQP };
        let rt_format = rt_format(fullcolor, bit_depth);
        let width = settings.width.max(1) as u32;
        let height = settings.height.max(1) as u32;
        let fps = rate.fps;
        let bits_per_second = if rate.cbr {
            rate.bps().min(u64::from(u32::MAX)) as u32
        } else {
            0
        };

        let mut attribs = Vec::new();
        if let Some(formats) = device.attribute(profile, entrypoint, VAConfigAttribRTFormat) {
            if formats & rt_format == 0 {
                return Err(format!(
                    "the {} entry point renders no {} {bit_depth}-bit surfaces",
                    fourcc_name(fourcc),
                    super::chroma_name(fullcolor)
                ));
            }
            attribs.push(VAConfigAttrib {
                type_: VAConfigAttribRTFormat,
                value: rt_format,
            });
        }
        match device.attribute(profile, entrypoint, VAConfigAttribRateControl) {
            Some(modes) if modes & rc_mode != 0 => attribs.push(VAConfigAttrib {
                type_: VAConfigAttribRateControl,
                value: rc_mode,
            }),
            Some(_) => {
                return Err(format!(
                    "this VA-API driver has no {} rate control for {}",
                    if rate.cbr {
                        "constant-rate"
                    } else {
                        "constant-quantizer"
                    },
                    codec.display()
                ));
            }
            None if rate.cbr => {
                return Err("this VA-API driver reports no rate control modes".into());
            }
            None => {}
        }
        let ref_l0 = device
            .attribute(profile, entrypoint, VAConfigAttribEncMaxRefFrames)
            .map_or(0, |v| v & 0xffff);
        if ref_l0 < 1 {
            return Err("this VA-API driver takes no reference frames".into());
        }
        let level_bitrate = u64::from(bits_per_second);
        let dpb_level = match codec {
            Codec::H264 => super::codec::h264_level(width, height, fps.ceil(), level_bitrate),
            Codec::H265 => super::codec::h265_level(width, height, fps.ceil(), level_bitrate, true),
            _ => 0,
        };
        let dpb = match codec {
            Codec::H264 => super::codec::h264_dpb_frames(dpb_level, width, height)
                .min(super::reference_frames(settings)),
            Codec::H265 => super::codec::h265_dpb_frames(dpb_level, width, height)
                .min(super::reference_frames(settings)),
            _ => REFERENCE_FRAMES,
        };
        let unit_qp_deltas = codec == Codec::H265
            && device.hardware() == Hardware::VaapiIntel
            && entrypoint == VAEntrypointEncSlice;
        let hevc_block_sizes =
            device.attribute(profile, entrypoint, VAConfigAttribEncHEVCBlockSizes);
        let mut arm = match codec {
            Codec::H264 => Arm::H264(Box::new(h264::Arm::new(profile))),
            Codec::H265 => Arm::H265(h265::Arm::new(
                profile,
                device.attribute(profile, entrypoint, VAConfigAttribEncHEVCFeatures),
                hevc_block_sizes,
                device.attribute(profile, entrypoint, VAConfigAttribPredictionDirection),
                unit_qp_deltas,
                device.hevc_loop_filter_across_slices(entrypoint, hevc_block_sizes),
            )),
            Codec::Vp8 => Arm::Vp8(vp8::Arm::new()),
            Codec::Vp9 => Arm::Vp9(vp9::Arm::new()),
            Codec::Av1 => Arm::Av1(av1::Arm::new(
                device.attribute(profile, entrypoint, VAConfigAttribEncAV1),
                device.attribute(profile, entrypoint, VAConfigAttribEncAV1Ext1),
                device
                    .attribute(profile, entrypoint, VAConfigAttribEncAV1Ext2)
                    .ok_or("this VA-API driver reports no AV1 encoder attributes")?,
            )),
            Codec::Jpeg => unreachable!(),
        };
        let packed = device
            .attribute(profile, entrypoint, VAConfigAttribEncPackedHeaders)
            .map_or(0, |v| v & arm.wanted_packed());
        if packed != 0 {
            attribs.push(VAConfigAttrib {
                type_: VAConfigAttribEncPackedHeaders,
                value: packed,
            });
        }
        let dpb = if arm.tracks_references(packed) {
            dpb
        } else {
            1
        };
        let quality_range = device.attribute(profile, entrypoint, VAConfigAttribEncQualityRange);
        let slice_caps = (
            device.attribute(profile, entrypoint, VAConfigAttribEncMaxSlices),
            device.attribute(profile, entrypoint, VAConfigAttribEncSliceStructure),
        );

        let mut config = VA_INVALID_ID;
        device.check(
            unsafe {
                (api.vaCreateConfig)(
                    device.display,
                    profile,
                    entrypoint,
                    attribs.as_mut_ptr(),
                    attribs.len() as c_int,
                    &mut config,
                )
            },
            &format!(
                "no VA-API encode configuration for {} on {} surfaces",
                codec.display(),
                fourcc_name(fourcc)
            ),
        )?;
        let mut me = Self {
            codec,
            input,
            device: Arc::clone(device),
            config,
            context: VA_INVALID_ID,
            vpp_config: VA_INVALID_ID,
            vpp_context: VA_INVALID_ID,
            vpp_standards: (VAProcColorStandardNone, VAProcColorStandardNone),
            color: declared_color(&device.vendor, codec),
            negotiated: Negotiated {
                profile,
                entrypoint,
                packed,
                unescaped_slice_headers: device.vendor.contains("iHD"),
                rc_mode,
                width,
                height,
                fps,
                bits_per_second,
                dpb,
                dpb_level,
                fullcolor,
                bit_depth,
                min_qp: codec.hardware_quantizer_bound(device.hardware(), rate.min_qp),
                max_qp: codec.hardware_quantizer_bound(device.hardware(), rate.max_qp),
                qp_floor: if codec == Codec::H265
                    && device.hardware() == Hardware::VaapiIntel
                    && entrypoint == VAEntrypointEncSliceLP
                {
                    h265::INTEL_LOW_POWER_MIN_QP
                } else {
                    1
                },
                unit_qp_deltas,
                h264_driver_level: device.h264_driver_level(),
                roi_regions: roi_regions(
                    device.attribute(profile, entrypoint, VAConfigAttribEncROI),
                    device.hardware(),
                    entrypoint,
                    rate.cbr,
                ),
            },
            fourcc,
            rt_format,
            surface_width: 0,
            surface_height: 0,
            low_power: entrypoint == VAEntrypointEncSliceLP,
            reference_cap: super::reference_frames(settings),
            recon: Vec::new(),
            converted: Vec::new(),
            host: None,
            coded: VA_INVALID_ID,
            arm: Arm::Vp8(vp8::Arm::new()),
            references: None,
            frame_count: 0,
            key_count: 0,
            surfaces_of: HashMap::new(),
            imports: Vec::new(),
            imports_prime2: true,
            last_reference: Reference::Untracked,
            rate,
            qp: codec.hardware_quantizer(device.hardware(), settings.video_crf),
            held: None,
            refinement: None,
            roi: Vec::new(),
            frame_cap: false,
            last_bytes: None,
            cleanup_bps: None,
            sent_bps: 0,
            sent_frames: 0,
            sent_bytes: 0,
            last_quality: None,
            measure: false,
            last_psnr: None,
            measures: device.reads_reconstructions(),
            quality_level: None,
            sequence_start: true,
            declared_level: 0,
            omit_headers: settings.omit_stripe_headers,
            fresh: true,
            reorder: NoReorder::new("The VA-API driver", true).with_gaps(),
        };
        let (align_w, align_h) = {
            let (aw, ah) = arm.alignment();
            let (dw, dh) = device.surface_alignment(config);
            (aw.max(dw), ah.max(dh))
        };
        me.surface_width = width.div_ceil(align_w) * align_w;
        me.surface_height = height.div_ceil(align_h) * align_h;
        let rendered = device.surface_fourccs(config);
        if !rendered.is_empty() && !rendered.contains(&fourcc) {
            return Err(format!(
                "the {} encoder takes no {} surfaces",
                codec.display(),
                fourcc_name(fourcc)
            ));
        }
        let wanted_slices = match arm {
            Arm::H264(_) if !device.one_slice_h264(entrypoint) => SLICES,
            _ => 1,
        };
        let slices = match (&arm, slice_caps) {
            (Arm::H264(_) | Arm::H265(_), (Some(max), Some(structure))) => Some(slice_layout(
                structure,
                max,
                me.surface_height.div_ceil(arm_block(&arm)),
                wanted_slices,
            )?),
            (Arm::H264(_) | Arm::H265(_), _) => {
                Some((1, me.surface_height.div_ceil(arm_block(&arm))))
            }
            _ => None,
        };
        let color = me.color.signal();
        match &mut arm {
            Arm::H264(a) => a.configure(
                &me.negotiated,
                me.surface_width,
                me.surface_height,
                slices.unwrap(),
                color,
            ),
            Arm::H265(a) => a.configure(
                &me.negotiated,
                me.surface_width,
                me.surface_height,
                slices.unwrap(),
                color,
            ),
            Arm::Vp8(a) => a.configure(&me.negotiated),
            Arm::Vp9(a) => a.configure(&me.negotiated),
            Arm::Av1(a) => {
                a.configure(&me.negotiated, me.surface_width, me.surface_height, color)?
            }
        }
        me.arm = arm;
        me.references = me.arm.tracks_references(packed).then(|| match me.arm {
            Arm::Vp8(_) => References::Slots(ReferenceSlots::new()),
            Arm::H264(_) if me.device.keeps_anchors() && dpb >= 3 => {
                let mut w = ReferenceWindow::with_anchors(dpb, 1);
                if settings.acknowledge_references {
                    w.set_acknowledged();
                }
                References::Window(w)
            }
            Arm::H265(_) if me.device.keeps_anchors() && dpb as usize >= ANCHORS + 2 => {
                let mut w = ReferenceWindow::with_anchors(dpb, ANCHORS);
                if settings.acknowledge_references {
                    w.set_acknowledged();
                }
                References::Window(w)
            }
            _ => References::Window(ReferenceWindow::new(dpb)),
        });
        if let Some(References::Window(w)) = &mut me.references
            && let Arm::H264(a) = &me.arm
        {
            w.set_frame_num_range(a.frame_num_range());
        }
        me.quality_level = quality_range;
        me.frame_cap = device
            .attribute(profile, entrypoint, VAConfigAttribMaxFrameSize)
            .is_some_and(|v| v & 1 != 0);

        let recon_count = match me.arm {
            Arm::Vp8(_) => 4,
            _ => dpb as usize + 1,
        };
        me.recon = device.create_surfaces(
            rt_format,
            fourcc,
            me.surface_width,
            me.surface_height,
            recon_count,
        )?;
        me.converted =
            device.create_surfaces(rt_format, fourcc, me.surface_width, me.surface_height, 1)?;
        let mut render_targets = me.recon.clone();
        render_targets.extend(&me.converted);
        device.check(
            unsafe {
                (api.vaCreateContext)(
                    device.display,
                    config,
                    me.surface_width as c_int,
                    me.surface_height as c_int,
                    VA_PROGRESSIVE as c_int,
                    render_targets.as_mut_ptr(),
                    render_targets.len() as c_int,
                    &mut me.context,
                )
            },
            "no VA-API encode context",
        )?;
        me.coded = device.create_output_buffer(
            me.context,
            VAEncCodedBufferType,
            coded_buffer_size(me.surface_width, me.surface_height),
        )?;
        me.open_vpp(device, input)?;
        Ok(me)
    }
}

/// The block a codec's slices are counted in: a macroblock, or the coding tree unit.
fn arm_block(arm: &Arm) -> u32 {
    match arm {
        Arm::H265(a) => a.ctu_size(),
        _ => 16,
    }
}

/// How many slices a picture of `rows` block rows is cut into and how many rows each
/// takes, for `wanted` slices under the driver's slice structure and at most `max_slices`:
/// arbitrary rows as asked, equal rows with a shorter last slice where the driver wants them
/// equal (iHD's H.264), a power of two of rows where that is all it takes, one row each
/// where it takes only that. A slice a row is 68 slices at 1080p, none predicting from the
/// row above and each restarting the entropy coder: on Intel Arc a scroll of text at one
/// quantizer cost 12.4 kB a frame so cut and 8.6 kB in four slices, at the same PSNR.
fn slice_layout(
    structure: u32,
    max_slices: u32,
    rows: u32,
    wanted: u32,
) -> Result<(u32, u32), String> {
    let max_slices = max_slices.max(1);
    let wanted = wanted.min(rows).min(max_slices).max(1);
    let (count, size) = if structure
        & (VA_ENC_SLICE_STRUCTURE_ARBITRARY_ROWS | VA_ENC_SLICE_STRUCTURE_ARBITRARY_MACROBLOCKS)
        != 0
    {
        (wanted, rows / wanted)
    } else if structure & VA_ENC_SLICE_STRUCTURE_POWER_OF_TWO_ROWS != 0 {
        let mut k = 1;
        while (wanted > 1 && 2 * k * (wanted - 1) + 1 < rows) || rows.div_ceil(k) > max_slices {
            k *= 2;
        }
        (rows.div_ceil(k), k)
    } else if structure & VA_ENC_SLICE_STRUCTURE_EQUAL_MULTI_ROWS != 0 {
        let size = rows.div_ceil(wanted);
        (rows.div_ceil(size), size)
    } else if structure & VA_ENC_SLICE_STRUCTURE_EQUAL_ROWS != 0 {
        (rows, 1)
    } else {
        return Err(format!(
            "this VA-API driver supports no usable slice structure ({structure:#x})"
        ));
    };
    if count > max_slices {
        return Err(format!(
            "this VA-API driver encodes at most {max_slices} slices, not {count}"
        ));
    }
    Ok((count, size))
}

impl VaapiEncoder {
    /// The video processor: a configuration and a context on the converted surface, and the
    /// color standards it is told to convert between, chosen the way libavfilter's `scale_vaapi`
    /// chooses them: explicit color properties where the driver takes them, else the standard
    /// nearest to the matrix and range asked for.
    fn open_vpp(&mut self, device: &Device, input: Input) -> Result<(), String> {
        let api = device.api;
        device.check(
            unsafe {
                (api.vaCreateConfig)(
                    device.display,
                    VAProfileNone,
                    VAEntrypointVideoProc,
                    ptr::null_mut(),
                    0,
                    &mut self.vpp_config,
                )
            },
            "no VA-API video processing configuration",
        )?;
        let rendered = device.surface_fourccs(self.vpp_config);
        if !rendered.is_empty() && !rendered.contains(&self.fourcc) {
            return Err(format!(
                "this VA-API driver's video processor renders no {} surfaces",
                fourcc_name(self.fourcc)
            ));
        }
        device.check(
            unsafe {
                (api.vaCreateContext)(
                    device.display,
                    self.vpp_config,
                    self.surface_width as c_int,
                    self.surface_height as c_int,
                    VA_PROGRESSIVE as c_int,
                    self.converted.as_mut_ptr(),
                    self.converted.len() as c_int,
                    &mut self.vpp_context,
                )
            },
            "no VA-API video processing context",
        )?;
        let mut caps: VAProcPipelineCaps = unsafe { std::mem::zeroed() };
        device.check(
            unsafe {
                (api.vaQueryVideoProcPipelineCaps)(
                    device.display,
                    self.vpp_context,
                    ptr::null_mut(),
                    0,
                    &mut caps,
                )
            },
            "vaQueryVideoProcPipelineCaps",
        )?;
        let standards =
            |list: *mut VAProcColorStandardType, count: u32| -> Vec<VAProcColorStandardType> {
                if list.is_null() {
                    Vec::new()
                } else {
                    unsafe { std::slice::from_raw_parts(list, count as usize) }.to_vec()
                }
            };
        let input_standards = standards(caps.input_color_standards, caps.num_input_color_standards);
        let output_standards =
            standards(caps.output_color_standards, caps.num_output_color_standards);
        self.vpp_standards = (
            color_standard(&input_standards, ColorDescription::SRGB_SOURCE),
            color_standard(&output_standards, self.color),
        );
        self.imports_prime2 = device
            .memory_types(self.vpp_config)
            .is_none_or(|types| types & VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 != 0);
        if let Input::Host { rgba } = input {
            let fourcc = if rgba { VA_FOURCC_RGBA } else { VA_FOURCC_BGRA };
            let surface = device.create_surfaces(
                VA_RT_FORMAT_RGB32,
                fourcc,
                self.negotiated.width,
                self.negotiated.height,
                1,
            )?[0];
            let mut derived: VAImage = unsafe { std::mem::zeroed() };
            let derive = unsafe { (api.vaDeriveImage)(device.display, surface, &mut derived) }
                == VA_STATUS_SUCCESS as VAStatus
                && {
                    let same = derived.format.fourcc == fourcc;
                    unsafe { (api.vaDestroyImage)(device.display, derived.image_id) };
                    same
                };
            let host = self.host.insert(HostUpload {
                surface,
                fourcc,
                derive,
                image: None,
            });
            if !derive {
                let mut format = image_format(device, fourcc).ok_or_else(|| {
                    format!(
                        "this VA-API driver has no {} image format",
                        fourcc_name(fourcc)
                    )
                })?;
                let mut image: VAImage = unsafe { std::mem::zeroed() };
                device.check(
                    unsafe {
                        (api.vaCreateImage)(
                            device.display,
                            &mut format,
                            self.negotiated.width as c_int,
                            self.negotiated.height as c_int,
                            &mut image,
                        )
                    },
                    "vaCreateImage",
                )?;
                host.image = Some(image);
            }
        }
        Ok(())
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Whether this session negotiated 4:4:4 chroma.
    pub fn is_fullcolor(&self) -> bool {
        self.negotiated.fullcolor
    }

    /// The bits per sample the session opened at.
    pub fn bit_depth(&self) -> u32 {
        self.negotiated.bit_depth
    }

    /// The name of the surface format frames reach the codec in, for the session log.
    pub fn surface_format_name(&self) -> String {
        fourcc_name(self.fourcc)
    }

    /// Whether the session declares full range (`declared_color`).
    pub fn is_full_range(&self) -> bool {
        self.color.full_range
    }

    /// The driver behind the session, as libva names it.
    pub fn vendor(&self) -> &str {
        &self.device.vendor
    }

    /// Whether the codec runs on the low-power entry point.
    pub fn low_power(&self) -> bool {
        self.low_power
    }

    /// The frame the last encoded frame predicted from.
    pub fn last_reference(&self) -> Reference {
        self.last_reference
    }

    /// Apply what the consumers say of a frame: a loss as `invalidate_reference`, a frame every
    /// one of them holds or was sent (`ReferenceWindow::acknowledge`, `ReferenceSlots::acknowledge`).
    pub fn take_report(&mut self, report: ReferenceReport) -> bool {
        let (frame_id, held) = match report {
            ReferenceReport::Lost(frame_id) | ReferenceReport::Withheld(frame_id) => {
                return self.invalidate_reference(frame_id);
            }
            ReferenceReport::Held(frame_id) => (frame_id, true),
            ReferenceReport::Sent(frame_id) => (frame_id, false),
        };
        match &mut self.references {
            Some(References::Window(w)) => {
                w.acknowledge(frame_id, held);
            }
            Some(References::Slots(s)) => {
                s.acknowledge(frame_id, held);
            }
            None => {}
        }
        true
    }

    /// Leave frame `frame_id` and every frame after it out of the predictions. False where the
    /// session tracks none, and the caller codes a key frame instead.
    pub fn invalidate_reference(&mut self, frame_id: u16) -> bool {
        match &mut self.references {
            Some(References::Window(w)) => {
                w.invalidate(frame_id);
                true
            }
            Some(References::Slots(s)) => {
                s.invalidate(frame_id);
                true
            }
            None => false,
        }
    }

    /// Keep as many reference frames as `settings` ask for (`video_reference_frames`) where that is
    /// more than an H.264 or H.265 session opened with. A session has the buffer it opened with
    /// for its life, so another opens on the same device and takes its place, starting on a key
    /// frame. Until it has coded that, it says the size and the quantizer of this one's last frame:
    /// a still screen's cleanup is cut to a few frames on an encoder that says no size
    /// (`EncoderQuality::converges`), and ends on a key frame at a low rate on one that says no
    /// quantizer with it (`ends_cleanup_on_key`). This one goes on where none opens, where the
    /// driver keeps track of one frame alone, and at a shallower depth asked for.
    pub fn deepen_references(&mut self, settings: &CaptureSettings) {
        let asked = super::reference_frames(settings);
        if asked <= self.reference_cap
            || self.references.is_none()
            || !matches!(self.arm, Arm::H264(_) | Arm::H265(_))
        {
            return;
        }
        match Self::on_device(self.device.clone(), settings, self.codec, self.input) {
            Ok(mut session) => {
                session.last_bytes = self.last_bytes;
                session.last_quality = self.last_quality;
                *self = session;
            }
            Err(e) => {
                self.reference_cap = asked;
                eprintln!(
                    "[vaapi] The session keeps its {} reference frame(s); one of {asked} did not open: {e}",
                    self.negotiated.dpb
                );
            }
        }
    }

    /// Take a rate or frame-rate change. A constant-rate target that moved alone goes out with
    /// the next picture's rate control, as a still screen's cleanup rate does (`encode`), so
    /// congestion control steering the target costs no key frame. Any other change, or a target
    /// the declared level does not admit, opens a sequence with the new rate control, as a key
    /// frame: the decoder learns a level only from a sequence header.
    pub fn reconfigure_rate(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        let Some(rate) = self.rate.changed(settings) else {
            return Ok(());
        };
        let target_only = rate.cbr
            && RateSettings {
                bitrate_kbps: rate.bitrate_kbps,
                ..self.rate
            } == rate;
        self.rate = rate;
        self.negotiated.fps = rate.fps;
        self.negotiated.bits_per_second = if rate.cbr {
            rate.bps().min(u64::from(u32::MAX)) as u32
        } else {
            0
        };
        self.negotiated.min_qp = self
            .codec
            .hardware_quantizer_bound(self.device.hardware(), rate.min_qp);
        self.negotiated.max_qp = self
            .codec
            .hardware_quantizer_bound(self.device.hardware(), rate.max_qp);
        let color = self.color.signal();
        match &mut self.arm {
            Arm::H264(a) => a.configure(
                &self.negotiated,
                self.surface_width,
                self.surface_height,
                a.slices(),
                color,
            ),
            Arm::H265(a) => a.configure(
                &self.negotiated,
                self.surface_width,
                self.surface_height,
                a.slices(),
                color,
            ),
            Arm::Vp8(a) => a.configure(&self.negotiated),
            Arm::Vp9(a) => a.configure(&self.negotiated),
            Arm::Av1(a) => a.configure(
                &self.negotiated,
                self.surface_width,
                self.surface_height,
                color,
            )?,
        }
        if !target_only {
            (self.sent_frames, self.sent_bytes) = (0, 0);
        }
        if !target_only || self.arm.level() > self.declared_level {
            self.sequence_start = true;
        }
        Ok(())
    }

    /// Whether the session runs a constant rate.
    pub fn is_cbr(&self) -> bool {
        self.rate.cbr
    }

    /// The bytes of the last frame coded, the driver's padding aside: what tells a
    /// constant-rate cleanup the rate control has nothing left to refine.
    pub fn last_size(&self) -> Option<usize> {
        self.last_bytes
    }

    /// The quality index the rate control last coded a frame at: for H.264 and HEVC where the
    /// driver reports a picture's average quantizer with its coded buffer (iHD does), for AV1
    /// and VP9 the `base_q_idx` it wrote into the frame header. A picture that is mostly skipped
    /// blocks reports near the quantizer its slices open at, so the figure is trusted for
    /// having reached a quality, never for the lack of it.
    pub fn last_quality(&self) -> Option<u32> {
        self.last_quality
    }

    /// Whether `measure` yields a measurement: where the driver's surfaces hold the
    /// reconstruction (`Device::reads_reconstructions`), until one turns out unreadable, as
    /// the reconstruction of iHD's packed 4:4:4 does, kept at another geometry than its source.
    pub fn measures(&self) -> bool {
        self.measures
    }

    /// Measure the next frame's reconstruction against its source (`last_psnr`), where the
    /// session measures (`measures`): a surface that gave no reading is not read again.
    pub fn measure(&mut self) {
        self.measure = self.measures;
    }

    /// The luma PSNR, in dB, of the last frame measured: its reconstruction against the
    /// converted picture it was coded from, both read back on every `PSNR_ROW_STEP`th row.
    /// What tells a constant-rate cleanup whether the driver's rate control is still refining
    /// a still screen, whatever the driver says of its quantizer; None where a surface cannot
    /// be read as the picture's rows.
    pub fn last_psnr(&self) -> Option<f32> {
        self.last_psnr
    }

    /// The sampled luma rows of `surface`, as 8-bit samples (the high eight bits of a 10-bit
    /// one), with the format and the rows the driver keeps it in.
    fn luma_rows(&self, surface: VASurfaceID) -> Option<(u32, u16, Vec<u8>)> {
        let api = self.device.api;
        let display = self.device.display;
        let mut image: VAImage = unsafe { std::mem::zeroed() };
        if unsafe { (api.vaDeriveImage)(display, surface, &mut image) }
            != VA_STATUS_SUCCESS as VAStatus
        {
            return None;
        }
        let fourcc = image.format.fourcc;
        let (bytes, luma) = match fourcc {
            VA_FOURCC_NV12 | VA_FOURCC_444P => (1, 0),
            VA_FOURCC_P010 => (2, 1),
            VA_FOURCC_XYUV | VA_FOURCC_Y410 => (4, 2),
            _ => (0, 0),
        };
        let mut address: *mut c_void = ptr::null_mut();
        let mut rows = None;
        if bytes > 0
            && u32::from(image.height) >= self.negotiated.height
            && unsafe { (api.vaMapBuffer)(display, image.buf, &mut address) }
                == VA_STATUS_SUCCESS as VAStatus
        {
            let width = (self.negotiated.width as usize).min(image.width as usize);
            let height = self.negotiated.height as usize;
            let (offset, pitch) = (image.offsets[0] as usize, image.pitches[0] as usize);
            let mut out = Vec::with_capacity(width * height.div_ceil(PSNR_ROW_STEP));
            for y in (0..height).step_by(PSNR_ROW_STEP) {
                let row = unsafe {
                    std::slice::from_raw_parts(
                        (address as *const u8).add(offset + y * pitch),
                        width * bytes,
                    )
                };
                if fourcc == VA_FOURCC_Y410 {
                    out.extend(
                        row.as_chunks::<4>()
                            .0
                            .iter()
                            .map(|p| ((u32::from_le_bytes(*p) >> 12) & 0xff) as u8),
                    );
                } else {
                    out.extend(row.iter().skip(luma).step_by(bytes));
                }
            }
            unsafe { (api.vaUnmapBuffer)(display, image.buf) };
            rows = Some((fourcc, image.height, out));
        }
        unsafe { (api.vaDestroyImage)(display, image.image_id) };
        rows
    }

    /// The luma PSNR of `recon` against the converted picture, over the sampled rows; None
    /// where the driver keeps the reconstruction in another layout than the source, which
    /// would read as noise: iHD's of 10-bit HEVC and VP9 reports `P016` for `p010`, its packed
    /// 4:4:4 one fewer rows, and either measured under `UNREADABLE_DB`.
    fn picture_psnr(&self, recon: VASurfaceID) -> Option<f32> {
        let (format, rows, source) = self.luma_rows(self.converted[0])?;
        let (coded_format, coded_rows, coded) = self.luma_rows(recon)?;
        if (format, rows) != (coded_format, coded_rows) || source.is_empty() {
            return None;
        }
        let sse: u64 = source
            .iter()
            .zip(&coded)
            .map(|(&a, &b)| {
                let d = i64::from(a) - i64::from(b);
                (d * d) as u64
            })
            .sum();
        let mse = (sse as f64 / source.len() as f64).max(1e-3);
        Some((10.0 * (255.0 * 255.0 / mse).log10()) as f32).filter(|&db| db >= UNREADABLE_DB)
    }

    /// How this driver's rate control is bounded (`ConstantRate`).
    fn constant_rate(&self) -> ConstantRate {
        if matches!(self.arm, Arm::H264(_)) && self.device.reencodes_against_its_buffer() {
            return ConstantRate::Unchecked;
        }
        if !self.device.starves_in_a_small_buffer() {
            return ConstantRate::Buffer;
        }
        match self.arm {
            Arm::H264(_) | Arm::H265(_) => ConstantRate::Unbounded,
            Arm::Av1(_) => ConstantRate::Seconds(IHD_AV1_BUFFER_S),
            Arm::Vp8(_) | Arm::Vp9(_) => ConstantRate::Buffer,
        }
    }

    /// Whether a constant-rate cleanup ends on a key frame held at the paint-over quantizer
    /// (`FrameEncoder::ends_cleanup_on_key`): where the driver says no quantizer of its H.264 or
    /// HEVC frames (radeonsi) and the session's frame budget is under
    /// `REFINE_BITS_PER_PIXEL` (`refines`).
    pub fn ends_cleanup_on_key(&self) -> bool {
        self.rate.cbr
            && matches!(self.arm, Arm::H264(_) | Arm::H265(_))
            && self.last_bytes.is_some()
            && self.last_quality.is_none()
            && !refines(
                self.negotiated.bits_per_second,
                self.negotiated.fps.fps(),
                self.negotiated.width,
                self.negotiated.height,
            )
    }

    /// Whether VCN's rate control has settled at the rate it was last told (`SETTLE_FRAMES`) and has
    /// made up for what it took over it (`SETTLED_SHARE`), but for `over` frames' worth.
    fn settled(&self, over: f64) -> bool {
        let budget = f64::from(self.sent_bps) / 8.0 / self.negotiated.fps.fps().max(1.0);
        let held = f64::from(self.sent_frames) + over;
        self.sent_frames >= SETTLE_FRAMES && self.sent_bytes as f64 <= SETTLED_SHARE * budget * held
    }

    /// The least rate a still screen's cleanup is coded at through the rate control
    /// (`FrameEncoder::fine`): at a constant rate on AMD's VCN, `FINE_H264_BITS_PER_PIXEL` or HEVC's.
    /// VCE's goes at the path's, as it was measured (`REFINE_BITS_PER_PIXEL`).
    pub fn fine(&self) -> Option<super::FineRate> {
        let share = match self.arm {
            Arm::H264(_) => FINE_H264_BITS_PER_PIXEL,
            Arm::H265(_) => FINE_H265_BITS_PER_PIXEL,
            _ => return None,
        };
        if !(self.rate.cbr && self.device.vcn()) {
            return None;
        }
        let n = &self.negotiated;
        let pixels = f64::from(n.width) * f64::from(n.height);
        let settled = self.settled(SETTLED_OVER_FRAMES);
        Some(super::FineRate {
            kbps: (share * pixels * n.fps.fps() / 1000.0) as i32,
            // A cleanup's comes from the bytes of its cap, a few bits off.
            settled_kbps: settled.then(|| (self.sent_bps.saturating_add(500) / 1000) as i32),
            repaying: settled && !self.settled(0.0),
        })
    }

    /// Whether a still screen's cleanup frame is coded at the rate its cap runs at (`cap`): at
    /// a constant rate, where the driver takes a new target with a picture.
    pub fn follows_cap(&self) -> bool {
        self.rate.cbr
    }

    /// Code the next frame, a still screen's cleanup, at the rate that spends `bytes` in
    /// `pipeline::CLEANUP_FRAME_S`, and its buffer as long as the session's
    /// (`rate_control_at`); the frame after goes back to the session's rate. The session's own
    /// rate holds a 1080p page at 60 fps 0.5 Mbit/s to frames of 1 kB, which refine nothing
    /// (18 dB), where a cleanup at a 2 Mbit/s path's rate reaches 52 dB.
    pub fn cap(&mut self, bytes: usize) {
        if self.rate.cbr {
            let bps = (bytes as f64 * 8.0 / crate::pipeline::CLEANUP_FRAME_S)
                .min(f64::from(u32::MAX)) as u32;
            self.cleanup_bps = Some(bps.max(self.negotiated.bits_per_second));
        }
    }

    /// Encode the next frame at the quantizer the quality index `crf` selects, and leave the
    /// session's own quantizer for the frame after: the cleanup of a still screen, at a constant
    /// quantizer. A constant-rate session codes the frame under its rate control: radeonsi drops
    /// per-frame quantizer bounds (a key frame held by them came out starved in the session's
    /// small buffer, 26 dB), and a key frame given a budget of its own through a restarted rate
    /// control came out coarser than the picture the driver's rate control refines a still
    /// screen to by itself (51 against 61 dB at 8 Mbit/s), so `FrameEncoder::holds_quantizer`
    /// says no there. A key frame held there, the cleanup of a session whose rate control
    /// cannot refine (`ends_cleanup_on_key`), is coded with the budget `held_key_bits` gives it,
    /// sent with the picture.
    /// How the session refines blocks of a frame of its rate control's (`refine_blocks`): an
    /// H.264 session whose driver takes regions of interest with a quantizer delta, one region a
    /// run of blocks along a row (`Negotiated::roi_regions`), at a constant rate each at most
    /// `REFINE_REACH` steps off the frame's quality. A constant quantizer has no rate control to
    /// lose and takes the delta whole, down to the lowest quantizer a picture is coded at
    /// (`h264::MIN_QP`): held to the reach, a texture beside motion at CRF 35 under a paint-over at
    /// 18 stopped at 37.6 dB on radeonsi, against 47.7. At a constant rate the driver adds the delta
    /// to a quantizer it picks later, and the rate control's own bound at that floor holds the
    /// regions too: on radeonsi none of their blocks came out under it, at 8 to 150 Mbit/s and 720p.
    /// HEVC takes none: on Intel's iHD (N97) refined regions took 1080p text beside a video from
    /// 41.4 dB to 25.4 at 8 Mbit/s and the video from 34.7 to 30.3, and from 47.6 to 44.5 at a
    /// constant quantizer, where the driver's HEVC path carries the regions as a delta map it lays
    /// out wrong.
    pub fn refines(&self) -> Option<crate::ledger::Refiner> {
        (self.codec == Codec::H264 && self.negotiated.roi_regions > 0).then_some(
            crate::ledger::Refiner {
                finer: REFINE_FINER,
                reach: if self.rate.cbr {
                    REFINE_REACH
                } else {
                    u32::MAX
                },
                runs: self.negotiated.roi_regions as usize,
            },
        )
    }

    /// Code the blocks `refinement` names in the next frame of the rate control's at its target
    /// quality, as regions of interest (`roi_parameter`).
    pub fn refine_blocks(&mut self, refinement: &crate::ledger::Refinement) {
        self.refinement = self.refines().map(|_| refinement.clone());
    }

    /// The regions of interest of `refinement` into `out`: a rectangle a run of its blocks
    /// along a row, each spanning whole `BLOCK` x `BLOCK` blocks over the aligned encode surface
    /// (whose margin past the picture the stream crops) at the quantizer delta from the rate
    /// control's last to the target, within its reach, and neither end of it under the lowest
    /// quantizer a picture is coded at (`h264::MIN_QP`): a paint-over quality of 10 or finer has
    /// its target there, and a region ends at the floor. Clamping to the unaligned picture size
    /// instead would hand the driver partial-macroblock rectangles along the right and bottom
    /// edges. The driver reads the rectangles through the parameter's pointer when the picture is
    /// issued, so they live in the session until then.
    fn roi_parameter(&mut self, refinement: &crate::ledger::Refinement, out: &mut Buffers) {
        use crate::ledger::BLOCK;
        let hw = |index: i32| {
            self.codec
                .hardware_quantizer(self.device.hardware(), index)
                .max(h264::MIN_QP) as i32
        };
        let reach = refinement.reach.min(i32::MAX as u32) as i32;
        let delta = (hw(refinement.target) - hw(refinement.from)).clamp(-reach, 0) as i8;
        let plan = &refinement.plan;
        let (width, height) = (self.surface_width as i32, self.surface_height as i32);
        self.roi.clear();
        for row in 0..plan.rows {
            let mut col = 0;
            while col < plan.cols {
                if !plan.refines(col, row) {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < plan.cols && plan.refines(col, row) {
                    col += 1;
                }
                let (x, y) = (start as i32 * BLOCK, row as i32 * BLOCK);
                self.roi.push(VAEncROI {
                    roi_rectangle: VARectangle {
                        x: x as i16,
                        y: y as i16,
                        width: ((col as i32 * BLOCK).min(width) - x) as u16,
                        height: (BLOCK.min(height - y)) as u16,
                    },
                    roi_value: delta,
                });
            }
        }
        self.roi.truncate(self.negotiated.roi_regions as usize);
        let mut parameter: VAEncMiscParameterBufferROI = unsafe { std::mem::zeroed() };
        parameter.num_roi = self.roi.len() as u32;
        parameter.max_delta_qp = 51;
        parameter.min_delta_qp = -51;
        parameter.roi = self.roi.as_mut_ptr();
        unsafe { parameter.roi_flags.bits.set_roi_value_is_qp_delta(1) };
        out.push_misc(VAEncMiscParameterTypeROI, &parameter);
    }

    pub fn hold_quantizer(&mut self, crf: u32) {
        self.held = Some(
            self.codec
                .hardware_quantizer(self.device.hardware(), crf as i32),
        );
    }

    /// The rate control of a sequence: the target, buffer, and frame rate a constant-rate
    /// session holds, with no filler data up to the target and each frame capped at the buffer
    /// where the driver takes a cap and codes under one (`ConstantRate`), and the frame rate
    /// and quality level of any. A target changed within the sequence (`changed`) gives an
    /// unbounded session the buffer `RESET_BUFFER_S` from `RESET_FULLNESS_S`.
    fn rate_control_at(&self, out: &mut Buffers, bps: u32, changed: bool) {
        if self.rate.cbr {
            // The session's buffer spans the same time at a cleanup frame's rate.
            let vbv = (u64::from(self.rate.vbv()) * u64::from(bps)
                / u64::from(self.negotiated.bits_per_second.max(1)))
            .min(u64::from(u32::MAX)) as u32;
            let mut rc: VAEncMiscParameterRateControl = unsafe { std::mem::zeroed() };
            rc.bits_per_second = bps;
            rc.target_percentage = 100;
            rc.window_size = (u64::from(vbv) * 1000 / u64::from(bps.max(1))) as u32;
            rc.initial_qp = 0;
            rc.min_qp = if matches!(self.arm, Arm::H264(_)) {
                self.negotiated.min_qp.max(h264::MIN_QP)
            } else {
                self.negotiated.min_qp
            };
            // Intel's full encoder takes 0 for no bound, under which a coding unit can name a
            // quantizer past 51; its low-power one reads 0 as 51 itself.
            rc.max_qp = if self.negotiated.unit_qp_deltas && self.negotiated.max_qp == 0 {
                51
            } else {
                self.negotiated.max_qp
            };
            rc.basic_unit_size = 0;
            rc.ICQ_quality_factor = 1;
            rc.quality_factor = 0;
            let bound = self.constant_rate();
            unsafe {
                rc.rc_flags.bits.set_mb_rate_control(2);
                rc.rc_flags.bits.set_disable_bit_stuffing(1);
            }
            out.push_misc(VAEncMiscParameterTypeRateControl, &rc);
            let seconds = |s: f64| (f64::from(bps) * s) as u32;
            let buffer = match bound {
                ConstantRate::Buffer => Some((vbv, vbv)),
                ConstantRate::Seconds(s) => Some((seconds(s), seconds(s))),
                ConstantRate::Unbounded if changed => {
                    Some((seconds(RESET_BUFFER_S), seconds(RESET_FULLNESS_S)))
                }
                ConstantRate::Unbounded => None,
                ConstantRate::Unchecked => Some((0, 0)),
            };
            if let Some((size, fullness)) = buffer {
                let hrd = VAEncMiscParameterHRD {
                    initial_buffer_fullness: fullness,
                    buffer_size: size,
                    va_reserved: [0; 4],
                };
                out.push_misc(VAEncMiscParameterTypeHRD, &hrd);
            }
            if self.frame_cap && bound == ConstantRate::Buffer {
                let cap = VAEncMiscParameterBufferMaxFrameSize {
                    type_: VAEncMiscParameterTypeMaxFrameSize,
                    max_frame_size: vbv,
                    va_reserved: [0; 4],
                };
                out.push_misc(VAEncMiscParameterTypeMaxFrameSize, &cap);
            }
        }
        let fps = self.negotiated.fps.within(0xffff);
        let mut frame_rate: VAEncMiscParameterFrameRate = unsafe { std::mem::zeroed() };
        frame_rate.framerate = (fps.den << 16) | fps.num;
        out.push_misc(VAEncMiscParameterTypeFrameRate, &frame_rate);
        if let Some(level) = self.quality_level {
            let quality = VAEncMiscParameterBufferQualityLevel {
                quality_level: level,
                va_reserved: [0; 4],
            };
            out.push_misc(VAEncMiscParameterTypeQualityLevel, &quality);
        }
    }

    /// Encode one packed host frame (`stride` bytes per row, in the byte order the session
    /// was built for) at the quality index `crf`: uploaded straight from the caller's rows
    /// onto the host surface and converted on the GPU.
    pub fn encode_host(
        &mut self,
        pixels: &[u8],
        stride: usize,
        rgba: bool,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let Input::Host { rgba: built } = self.input else {
            return Err("this session takes dmabufs".into());
        };
        if built != rgba {
            return Err("this session was built for the other byte order".into());
        }
        let (width, height) = (
            self.negotiated.width as usize,
            self.negotiated.height as usize,
        );
        check_host_frame(pixels, stride, width, height)?;
        let host = self.host.as_ref().ok_or("no host upload surface")?;
        let api = self.device.api;
        let display = self.device.display;
        unsafe {
            let mut image: VAImage = std::mem::zeroed();
            if host.derive {
                self.device.check(
                    (api.vaDeriveImage)(display, host.surface, &mut image),
                    "vaDeriveImage",
                )?;
            } else {
                image = host.image.unwrap();
            }
            let mut address: *mut c_void = ptr::null_mut();
            let mapped = self.device.check(
                (api.vaMapBuffer)(display, image.buf, &mut address),
                "vaMapBuffer",
            );
            if let Err(e) = mapped {
                if host.derive {
                    (api.vaDestroyImage)(display, image.image_id);
                }
                return Err(e);
            }
            let pitch = image.pitches[0] as usize;
            let dst = (address as *mut u8).add(image.offsets[0] as usize);
            for row in 0..height {
                ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(row * stride),
                    dst.add(row * pitch),
                    width * 4,
                );
            }
            (api.vaUnmapBuffer)(display, image.buf);
            if host.derive {
                (api.vaDestroyImage)(display, image.image_id);
            } else {
                self.device.check(
                    (api.vaPutImage)(
                        display,
                        host.surface,
                        image.image_id,
                        0,
                        0,
                        width as c_uint,
                        height as c_uint,
                        0,
                        0,
                        width as c_uint,
                        height as c_uint,
                    ),
                    "vaPutImage",
                )?;
            }
        }
        let surface = host.surface;
        let size = (self.negotiated.width, self.negotiated.height);
        self.encode_surface(surface, size, frame_number, crf, force_idr)
    }

    /// Encode one Wayland DRM-PRIME dmabuf: imported as a VA surface in place for the frame and
    /// converted on the GPU.
    pub fn encode_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let desc = super::dmabuf::DmabufDesc::from(dmabuf);
        self.encode_dmabuf_desc(&desc, frame_number, crf, force_idr)
    }

    /// Encode one Linux DRM-PRIME DMA-BUF described by [`super::DmabufDesc`]: imported as a VA
    /// surface in place and converted on the GPU.
    pub fn encode_dmabuf_desc(
        &mut self,
        dmabuf: &super::dmabuf::DmabufDesc,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        if self.input != Input::Dmabuf {
            return Err("this session takes host frames".into());
        }
        let surface = self.dmabuf_surface(dmabuf)?;
        let result = self.encode_surface(
            surface,
            (dmabuf.width, dmabuf.height),
            frame_number,
            crf,
            force_idr,
        );
        if result.is_err() {
            self.forget_import(surface);
        }
        result
    }

    /// The VA surface over `dmabuf`, imported once and kept while its fd names the same buffer
    /// (`DmaBufIdentity`). A capture cycles a few buffers, and a surface made anew each frame
    /// costs the driver a fresh bind of the buffer into the GPU's address space on every
    /// submission: on a discrete Arc at 1080p and 240 fps, a quarter of the capture thread's CPU
    /// and 0.3 ms of each encode. The surface holds its own reference to the buffer, so a dropped
    /// capture buffer is released once its entry is evicted or the session ends.
    fn dmabuf_surface(
        &mut self,
        dmabuf: &super::dmabuf::DmabufDesc,
    ) -> Result<VASurfaceID, String> {
        let fd = dmabuf
            .planes()
            .first()
            .map(|p| p.fd)
            .ok_or("the dmabuf carries no object")?;
        let identity = DmaBufIdentity::probe(fd, dmabuf);
        if let Some(at) = self.imports.iter().position(|i| i.0 == fd) {
            if self.imports[at].1 == identity {
                return Ok(self.imports[at].2);
            }
            let (_, _, stale) = self.imports.remove(at);
            self.device.destroy_surfaces(&mut [stale]);
        }
        let surface = self.import_dmabuf(dmabuf)?;
        if self.imports.len() == DMABUF_IMPORTS {
            let (_, _, oldest) = self.imports.remove(0);
            self.device.destroy_surfaces(&mut [oldest]);
        }
        self.imports.push((fd, identity, surface));
        Ok(surface)
    }

    /// Release the import behind `surface`, which a failed encode leaves in doubt.
    fn forget_import(&mut self, surface: VASurfaceID) {
        if let Some(at) = self.imports.iter().position(|i| i.2 == surface) {
            self.imports.remove(at);
            self.device.destroy_surfaces(&mut [surface]);
        }
    }

    /// Whether a dmabuf reaches the driver with its format modifier (`imports_prime2`): the
    /// older descriptor carries none, and the driver takes the layout from what the kernel says
    /// of the object, which is nothing for a buffer a client allocated with an explicit
    /// modifier, such as the Y-tiled swapchain images of Mesa's Haswell Vulkan driver.
    pub fn imports_modifiers(&self) -> bool {
        self.imports_prime2
    }

    /// The layouts the session's driver reads as laid out.
    pub fn dmabuf_reader(&self) -> DmabufReader {
        DmabufReader::of_vaapi(&self.device.vendor)
    }

    /// A VA surface over a dmabuf: through the PRIME 2 descriptor, which carries the format
    /// modifier, else the older external-buffer one where it reads the buffer as laid out
    /// (`legacy_descriptor_reads`). Modifiers the active driver accepts yet misreads are refused
    /// ahead of `vaCreateSurfaces` ([`DmabufReader`]). The PRIME 2 descriptor is tried
    /// only where the driver lists it (`imports_prime2`): Intel's i965 lists it for no
    /// configuration, yet answers an import through it with a new blank surface rather than an
    /// error, which a Haswell session encodes as black frames; the older descriptor reads the
    /// buffer's tiling from the kernel there. The surface has the buffer's own size, which the
    /// convert scales to the session's where the two differ.
    fn import_dmabuf(&mut self, dmabuf: &super::dmabuf::DmabufDesc) -> Result<VASurfaceID, String> {
        let api = self.device.api;
        let display = self.device.display;
        let (width, height) = (dmabuf.width, dmabuf.height);
        // One fd a plane; the planes of one buffer (a compressed layout's metadata beside its
        // pixels, as radeonsi's DCC modifiers make) come as fds of the same object, which the
        // descriptor names once.
        let mut objects: Vec<(i32, (u64, u64), u32)> = Vec::new();
        let mut plane_object: Vec<u32> = Vec::new();
        for plane in dmabuf.planes() {
            let fd = plane.fd;
            let id = object_identity(fd).ok_or("a dmabuf plane's object cannot be read")?;
            let at = match objects.iter().position(|o| o.1 == id) {
                Some(at) => at,
                None => {
                    let size = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
                    if size <= 0 {
                        return Err("the dmabuf object reports no size".into());
                    }
                    objects.push((fd, id, size as u32));
                    objects.len() - 1
                }
            };
            plane_object.push(at as u32);
        }
        if plane_object.is_empty() || plane_object.len() > 4 {
            return Err(format!(
                "VA-API maps a dmabuf of one to four planes, not {}",
                plane_object.len()
            ));
        }
        let drm_format = dmabuf.drm_format;
        let fourcc = match drm_format {
            0x34325241 => VA_FOURCC_BGRA,
            0x34325258 => VA_FOURCC_BGRX,
            0x34324241 => VA_FOURCC_RGBA,
            0x34324258 => VA_FOURCC_RGBX,
            other => return Err(format!("DRM format {other:#x} is not one VA-API maps")),
        };
        let planes: Vec<(u32, u32)> = dmabuf
            .planes()
            .iter()
            .map(|p| (p.stride, p.offset))
            .collect();
        let modifier = dmabuf.modifier;
        if !self.dmabuf_reader().reads(modifier) {
            return Err(format!(
                "this VA-API driver does not read a dmabuf of modifier {modifier:#x} as laid out"
            ));
        }
        if modifier == DRM_FORMAT_MOD_LINEAR
            && !self.negotiated.fullcolor
            && self.device.rounds_linear_pitch()
            && !planes[0].0.is_multiple_of(64)
        {
            return Err(format!(
                "this VA-API driver reads a linear surface at a 64-byte pitch, not the {} of this dmabuf",
                planes[0].0
            ));
        }
        let mut surface = VA_INVALID_SURFACE;
        let mut attribs: [VASurfaceAttrib; 2] = unsafe { std::mem::zeroed() };
        attribs[0].type_ = VASurfaceAttribMemoryType;
        attribs[0].flags = VA_SURFACE_ATTRIB_SETTABLE;
        attribs[0].value.type_ = VAGenericValueTypeInteger;
        attribs[1].type_ = VASurfaceAttribExternalBufferDescriptor;
        attribs[1].flags = VA_SURFACE_ATTRIB_SETTABLE;
        attribs[1].value.type_ = VAGenericValueTypePointer;
        let mut prime2 = None;
        if modifier != DRM_FORMAT_MOD_INVALID && self.imports_prime2 {
            let mut desc: VADRMPRIMESurfaceDescriptor = unsafe { std::mem::zeroed() };
            desc.fourcc = fourcc;
            desc.width = width;
            desc.height = height;
            desc.num_objects = objects.len() as u32;
            for (i, &(fd, _, size)) in objects.iter().enumerate() {
                desc.objects[i].fd = fd;
                desc.objects[i].size = size;
                desc.objects[i].drm_format_modifier = modifier;
            }
            desc.num_layers = 1;
            desc.layers[0].drm_format = drm_format;
            desc.layers[0].num_planes = planes.len() as u32;
            for (i, &(pitch, offset)) in planes.iter().enumerate().take(4) {
                desc.layers[0].object_index[i] = plane_object[i];
                desc.layers[0].offset[i] = offset;
                desc.layers[0].pitch[i] = pitch;
            }
            attribs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32;
            attribs[1].value.value.p = &mut desc as *mut VADRMPRIMESurfaceDescriptor as *mut c_void;
            let status = unsafe {
                (api.vaCreateSurfaces)(
                    display,
                    VA_RT_FORMAT_RGB32,
                    width,
                    height,
                    &mut surface,
                    1,
                    attribs.as_mut_ptr(),
                    2,
                )
            };
            if status == VA_STATUS_SUCCESS as VAStatus {
                return Ok(surface);
            }
            prime2 = Some(status);
        }
        if let Some(status) = prime2
            && !legacy_descriptor_reads(modifier, prime2)
        {
            return Err(format!(
                "this VA-API driver does not import a dmabuf of modifier {modifier:#x}: {}",
                error_text(&api, status)
            ));
        }
        // The older descriptor carries one object.
        if objects.len() != 1 {
            return Err("this VA-API driver maps no dmabuf of several objects".into());
        }
        let (fd, _, size) = objects[0];
        let mut handle = fd as usize;
        let mut desc: VASurfaceAttribExternalBuffers = unsafe { std::mem::zeroed() };
        desc.pixel_format = fourcc;
        desc.width = width;
        desc.height = height;
        desc.data_size = size;
        desc.buffers = &mut handle;
        desc.num_buffers = 1;
        desc.num_planes = planes.len() as u32;
        for (i, &(pitch, offset)) in planes.iter().enumerate().take(4) {
            desc.pitches[i] = pitch;
            desc.offsets[i] = offset;
        }
        attribs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME as i32;
        attribs[1].value.value.p = &mut desc as *mut VASurfaceAttribExternalBuffers as *mut c_void;
        self.device.check(
            unsafe {
                (api.vaCreateSurfaces)(
                    display,
                    VA_RT_FORMAT_RGB32,
                    width,
                    height,
                    &mut surface,
                    1,
                    attribs.as_mut_ptr(),
                    2,
                )
            },
            "no VA surface over the dmabuf",
        )?;
        Ok(surface)
    }

    /// Convert `source` (`src_size`) onto the encoder's surface: BT.709 primaries and transfer in,
    /// full range, the declared matrix out at limited range, chroma sited at the center of each
    /// block, which is where the software convert puts it. The picture lands at the origin of the
    /// aligned surface, whose margin past it the stream crops. A source one pixel wider or taller
    /// than the session, the odd column or row an even-sized session leaves of a display's mode,
    /// is cropped to it as the import at the session's size once did; a source of another size
    /// (an application's frame at its own size) is scaled onto it in the same pass,
    /// with the driver's fast scaler for an upscale of 2x or more on either axis and its
    /// high-quality one otherwise.
    fn convert(&mut self, source: VASurfaceID, src_size: (u32, u32)) -> Result<(), String> {
        let api = self.device.api;
        let display = self.device.display;
        let (neg_w, neg_h) = (self.negotiated.width, self.negotiated.height);
        let trimmed = (src_size.0.saturating_sub(neg_w) <= 1 && src_size.0 >= neg_w)
            && (src_size.1.saturating_sub(neg_h) <= 1 && src_size.1 >= neg_h);
        let src_size = if trimmed { (neg_w, neg_h) } else { src_size };
        let src_region = VARectangle {
            x: 0,
            y: 0,
            width: src_size.0 as u16,
            height: src_size.1 as u16,
        };
        let dst_region = VARectangle {
            x: 0,
            y: 0,
            width: self.negotiated.width as u16,
            height: self.negotiated.height as u16,
        };
        let scaling = src_size.0 != self.negotiated.width || src_size.1 != self.negotiated.height;
        let doubled = scaling
            && (self.negotiated.width >= src_size.0.saturating_mul(2)
                || self.negotiated.height >= src_size.1.saturating_mul(2));
        let mut params: VAProcPipelineParameterBuffer = unsafe { std::mem::zeroed() };
        params.surface = source;
        params.surface_region = &src_region;
        params.output_region = &dst_region;
        params.output_background_color = 0xff00_0000;
        params.pipeline_flags = 0;
        params.filter_flags = if doubled {
            VA_FRAME_PICTURE | VA_FILTER_SCALING_FAST
        } else if scaling {
            VA_FRAME_PICTURE | VA_FILTER_SCALING_HQ
        } else {
            VA_FRAME_PICTURE
        };
        params.rotation_state = VA_ROTATION_NONE;
        params.mirror_state = VA_MIRROR_NONE;
        params.surface_color_standard = self.vpp_standards.0;
        params.output_color_standard = self.vpp_standards.1;
        params.input_color_properties = ColorDescription::SRGB_SOURCE.properties();
        params.output_color_properties = self.color.properties();
        let buffer = self.device.create_buffer(
            self.vpp_context,
            VAProcPipelineParameterBufferType,
            unsafe {
                std::slice::from_raw_parts(
                    &params as *const VAProcPipelineParameterBuffer as *const u8,
                    std::mem::size_of::<VAProcPipelineParameterBuffer>(),
                )
            },
        )?;
        let mut buffers = [buffer];
        let result = (|| {
            self.device.check(
                unsafe { (api.vaBeginPicture)(display, self.vpp_context, self.converted[0]) },
                "vaBeginPicture (video processing)",
            )?;
            let rendered = self.device.check(
                unsafe {
                    (api.vaRenderPicture)(display, self.vpp_context, buffers.as_mut_ptr(), 1)
                },
                "vaRenderPicture (video processing)",
            );
            let ended = self.device.check(
                unsafe { (api.vaEndPicture)(display, self.vpp_context) },
                "vaEndPicture (video processing)",
            );
            rendered.and(ended)
        })();
        unsafe { (api.vaDestroyBuffer)(display, buffer) };
        result
    }

    /// Encode the picture on `source`: convert it, then issue the frame with its parameter
    /// buffers and packed headers, wait for it, and frame the coded bytes for the wire.
    fn encode_surface(
        &mut self,
        source: VASurfaceID,
        src_size: (u32, u32),
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        if !self.rate.cbr {
            self.qp = self
                .codec
                .hardware_quantizer(self.device.hardware(), crf as i32);
        }
        let held_qp = self.held.take();
        self.convert(source, src_size)?;
        let frame_id = frame_number as u16;
        let has_reference = match &self.references {
            Some(References::Window(w)) => w.has_reference(),
            Some(References::Slots(s)) => s.has_reference(),
            None => !self.fresh,
        };
        let owed = if self.sequence_start {
            Some(crate::report::KeyFrameCause::Reconfigure)
        } else {
            force_idr.then_some(crate::report::KeyFrameCause::Requested)
        };
        match (&mut self.references, owed) {
            (Some(References::Window(w)), Some(cause)) => w.owe_key(cause),
            (Some(References::Slots(s)), Some(cause)) => s.owe_key(cause),
            _ => {}
        }
        let mut key = force_idr || self.sequence_start || !has_reference;
        let (mut anchor, mut shared) = (None, false);
        if let Some(References::Window(w)) = &mut self.references
            && w.anchored()
        {
            if !key && w.plan_anchor(false).is_some() && w.settle() == Some(Invalidation::KeyFrame)
            {
                key = true;
            }
            if !key && w.forget_stale() == Some(Invalidation::KeyFrame) {
                key = true;
            }
            anchor = w.plan_anchor(key);
            shared = w.acknowledging() && w.predicts_from_shared();
        }
        let pts = match &self.references {
            Some(References::Window(w)) => w.next_pts(),
            Some(References::Slots(s)) => s.next_pts(),
            None => self.frame_count,
        };
        let held: Vec<(u64, VASurfaceID, bool)> = match &self.references {
            Some(References::Window(w)) => w
                .held()
                .filter_map(|(_, p, lost)| self.surfaces_of.get(&p).map(|&s| (p, s, lost)))
                .collect(),
            _ => Vec::new(),
        };
        let (anchored, long_term): (bool, Vec<(u64, u8)>) = match &self.references {
            Some(References::Window(w)) if w.anchored() => (
                true,
                held.iter()
                    .filter_map(|h| w.anchor_slot(h.0).map(|slot| (h.0, slot)))
                    .collect(),
            ),
            _ => (false, Vec::new()),
        };
        let (reference, key_pts, slots, slot_surfaces) = match &self.references {
            Some(References::Window(w)) => (
                if key {
                    None
                } else {
                    w.newest_valid()
                        .and_then(|(_, p)| self.surfaces_of.get(&p).map(|&s| (p, s)))
                },
                if key { pts } else { w.key_pts() },
                SlotPlan::KEY,
                [VA_INVALID_SURFACE; 3],
            ),
            Some(References::Slots(s)) => {
                let plan = s.plan(key);
                let surfaces = [1u8, 2, 4].map(|slot| {
                    s.slot(slot)
                        .and_then(|(_, p, _)| self.surfaces_of.get(&p).copied())
                        .unwrap_or(VA_INVALID_SURFACE)
                });
                let reference = (plan.predict_from != 0)
                    .then(|| s.slot(plan.predict_from))
                    .flatten()
                    .and_then(|(_, p, _)| self.surfaces_of.get(&p).map(|&surf| (p, surf)));
                (reference, 0, plan, surfaces)
            }
            None => (
                if key {
                    None
                } else {
                    self.surfaces_of.get(&(pts - 1)).map(|&s| (pts - 1, s))
                },
                if key { pts } else { self.key_count },
                SlotPlan::KEY,
                [VA_INVALID_SURFACE; 3],
            ),
        };
        let recon = match &self.references {
            Some(References::Slots(_)) => *self
                .recon
                .iter()
                .find(|s| !slot_surfaces.contains(s))
                .ok_or("no VP8 reconstruction surface is free")?,
            Some(References::Window(_)) => *self
                .recon
                .iter()
                .find(|s| !held.iter().any(|h| h.1 == **s))
                .ok_or("no reconstruction surface is free")?,
            None => self.recon[(pts % self.recon.len() as u64) as usize],
        };
        let qp = if self.rate.cbr {
            self.qp
        } else {
            held_qp.unwrap_or(self.qp)
        };
        let frame = Frame {
            key,
            pts,
            key_pts,
            recon,
            coded: self.coded,
            reference,
            held: &held,
            anchored,
            anchor,
            long_term: &long_term,
            qp,
            slots,
            slot_surfaces,
        };
        let mut out = Buffers::new();
        let mut bps = self
            .cleanup_bps
            .take()
            .unwrap_or(self.negotiated.bits_per_second);
        if self.rate.cbr && key && held_qp.is_some() {
            // A held key frame's budget, as one frame's of a rate sent with it.
            let fps = self.negotiated.fps.fps().max(1.0);
            let bits = held_key_bits(
                self.negotiated.bits_per_second,
                self.negotiated.width,
                self.negotiated.height,
            );
            bps = (bits * fps).min(f64::from(u32::MAX)) as u32;
        }
        let told = key || (self.rate.cbr && bps != self.sent_bps);
        if key {
            self.arm.sequence(&self.negotiated, &mut out);
            self.declared_level = self.arm.level();
        }
        if told {
            // radeonsi's VCE takes a new target with a picture, no new sequence.
            self.rate_control_at(&mut out, bps, !key);
        }
        self.arm.picture(&self.negotiated, &frame, &mut out)?;
        let refinement = self.refinement.take().filter(|_| !key && held_qp.is_none());
        if let Some(refinement) = &refinement {
            self.roi_parameter(refinement, &mut out);
        }
        let header_len = if self.omit_headers {
            0
        } else {
            VIDEO_HEADER_LEN
        };
        let mut output = vec![0; header_len];
        self.issue(&out, &mut output)?;
        if told && bps != self.sent_bps {
            (self.sent_bps, self.sent_frames, self.sent_bytes) = (bps, 0, 0);
        }
        self.sent_frames = self.sent_frames.saturating_add(1);
        self.sent_bytes = self.sent_bytes.saturating_add(output.len() - header_len);
        if std::mem::take(&mut self.measure) {
            self.last_psnr = self.picture_psnr(recon);
            self.measures = self.last_psnr.is_some();
        }
        if key
            && self.codec == Codec::H264
            && let Some(bounded) = self.reorder.apply(&output[header_len..])
        {
            output.truncate(header_len);
            output.extend_from_slice(&bounded);
        }
        self.fresh = false;
        self.sequence_start = false;
        self.surfaces_of.insert(pts, recon);
        let coded = &output[header_len..];
        let frame_type = match self.codec {
            Codec::H264 => h264_frame_type(coded),
            Codec::H265 => h265_frame_type(coded),
            Codec::Vp8 => frame_type_from_key(vp8_is_key(coded)),
            Codec::Vp9 => frame_type_from_key(vp9_is_key(coded)),
            _ => frame_type_from_key(av1_is_key(coded)),
        };
        let is_key = frame_type != super::codec::FRAME_DELTA;
        if is_key
            && self.codec == Codec::H264
            && let Some(References::Window(w)) = &mut self.references
            && let Some(range) = h264_frame_num_range(coded)
        {
            w.set_frame_num_range(range);
        }
        self.last_reference = match &mut self.references {
            Some(References::Window(w)) => w.record_marked(frame_id, is_key, anchor),
            Some(References::Slots(s)) => {
                let plan = if is_key { s.plan(true) } else { slots };
                s.record(frame_id, plan)
            }
            None => {
                self.frame_count = pts + 1;
                if is_key {
                    self.key_count = pts;
                }
                Reference::Untracked
            }
        };
        match &self.references {
            Some(References::Slots(s)) => {
                let held: Vec<u64> = [1u8, 2, 4]
                    .iter()
                    .filter_map(|&slot| s.slot(slot).map(|(_, p, _)| p))
                    .collect();
                self.surfaces_of.retain(|p, _| held.contains(p));
            }
            Some(References::Window(w)) => {
                let held: Vec<u64> = w.held().map(|(_, p, _)| p).collect();
                self.surfaces_of.retain(|p, _| held.contains(p));
            }
            None => self
                .surfaces_of
                .retain(|&p, _| p + self.recon.len() as u64 > pts),
        }
        if !self.omit_headers {
            let mut header = Vec::with_capacity(VIDEO_HEADER_LEN);
            let anchor_flag = if anchor.is_some() && !is_key && shared {
                super::codec::FRAME_ANCHOR
            } else {
                0
            };
            push_video_header(
                &mut header,
                self.codec,
                frame_type | anchor_flag,
                frame_id,
                0,
                self.negotiated.width as u16,
                self.negotiated.height as u16,
                self.last_reference,
            );
            output[..VIDEO_HEADER_LEN].copy_from_slice(&header);
        }
        Ok(output)
    }

    /// Render `buffers` as one picture on the encode context, wait for it, and append the
    /// coded bytes to `out`.
    fn issue(&mut self, buffers: &Buffers, out: &mut Vec<u8>) -> Result<(), String> {
        let api = self.device.api;
        let display = self.device.display;
        let mut ids = Vec::with_capacity(buffers.entries.len());
        let mut created = Ok(());
        for (kind, bytes) in &buffers.entries {
            match self.device.create_buffer(self.context, *kind, bytes) {
                Ok(id) => ids.push(id),
                Err(e) => {
                    created = Err(e);
                    break;
                }
            }
        }
        let result = created.and_then(|()| {
            self.device.check(
                unsafe { (api.vaBeginPicture)(display, self.context, self.converted[0]) },
                "vaBeginPicture",
            )?;
            let rendered = self.device.check(
                unsafe {
                    (api.vaRenderPicture)(
                        display,
                        self.context,
                        ids.as_mut_ptr(),
                        ids.len() as c_int,
                    )
                },
                "vaRenderPicture",
            );
            let ended = self.device.check(
                unsafe { (api.vaEndPicture)(display, self.context) },
                "vaEndPicture",
            );
            rendered.and(ended)
        });
        for id in ids {
            unsafe { (api.vaDestroyBuffer)(display, id) };
        }
        result?;
        let synced = match api.vaSyncBuffer {
            Some(sync) => {
                let status = unsafe { sync(display, self.coded, u64::MAX) };
                if status == VA_STATUS_ERROR_UNIMPLEMENTED as VAStatus {
                    None
                } else {
                    Some(self.device.check(status, "vaSyncBuffer"))
                }
            }
            None => None,
        };
        match synced {
            Some(result) => result?,
            None => self.device.check(
                unsafe { (api.vaSyncSurface)(display, self.converted[0]) },
                "vaSyncSurface",
            )?,
        }
        let mut list: *mut c_void = ptr::null_mut();
        self.device.check(
            unsafe { (api.vaMapBuffer)(display, self.coded, &mut list) },
            "vaMapBuffer (coded)",
        )?;
        let segments = || {
            std::iter::successors(
                unsafe { (list as *const VACodedBufferSegment).as_ref() },
                |s| unsafe { (s.next as *const VACodedBufferSegment).as_ref() },
            )
            .filter(|s| !s.buf.is_null())
        };
        let from = out.len();
        let average_qp = segments()
            .next()
            .map_or(0, |s| s.status & VA_CODED_BUF_STATUS_PICTURE_AVE_QP_MASK);
        out.reserve(segments().map(|s| s.size as usize).sum());
        for s in segments() {
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(s.buf as *const u8, s.size as usize)
            });
        }
        unsafe { (api.vaUnmapBuffer)(display, self.coded) };
        if self.rate.cbr && matches!(self.arm, Arm::H264(_) | Arm::H265(_)) {
            strip_zero_padding(out, from);
        }
        self.last_bytes = Some(out.len() - from);
        let quantizer = match &self.arm {
            Arm::H264(_) | Arm::H265(_) => Some(average_qp).filter(|&q| q > 0),
            Arm::Av1(a) => a.coded_qindex(&out[from..]),
            Arm::Vp9(_) => super::codec::vp9_base_q_idx(&out[from..]),
            Arm::Vp8(_) => None,
        };
        self.last_quality = quantizer
            .filter(|_| self.rate.cbr)
            .map(|q| self.codec.hardware_quality_index(self.device.hardware(), q));
        Ok(())
    }
}

/// A color description as the video processor is told it: the ISO/IEC 23091-2 code points
/// and the range, and whether the picture is RGB, whose matrix is fixed.
#[derive(Clone, Copy)]
struct ColorDescription {
    primaries: u8,
    transfer: u8,
    matrix: u8,
    full_range: bool,
    rgb: bool,
}

impl ColorDescription {
    /// The sRGB desktop picture every session starts from, at full range, as the video processor
    /// is told it ([`Self::properties`]).
    const SRGB_SOURCE: Self = Self {
        primaries: 1,
        transfer: 1,
        matrix: 0,
        full_range: true,
        rgb: true,
    };

    /// The color as a stream's headers declare it, whose transfer is always sRGB's. The video
    /// processor is told BT.709's on both sides of a conversion instead, so that no driver sees
    /// two curves to convert between.
    fn signal(self) -> ColorSignal {
        ColorSignal {
            full_range: self.full_range,
            primaries: self.primaries,
            transfer: SRGB_TRANSFER,
            matrix: self.matrix,
        }
    }

    fn properties(self) -> VAProcColorProperties {
        VAProcColorProperties {
            chroma_sample_location: (VA_CHROMA_SITING_VERTICAL_CENTER
                | VA_CHROMA_SITING_HORIZONTAL_CENTER) as u8,
            color_range: if self.full_range {
                VA_SOURCE_RANGE_FULL
            } else {
                VA_SOURCE_RANGE_REDUCED
            } as u8,
            colour_primaries: self.primaries,
            transfer_characteristics: self.transfer,
            matrix_coefficients: self.matrix,
            reserved: [0; 3],
        }
    }
}

/// The color a `codec` session on the driver `vendor` names declares, which its headers, its
/// reported range, and what its video processor is asked for all read: the BT.709
/// matrix and the primaries the sRGB desktop source already carries, at limited range. VP8 is held to
/// BT.601, the only matrix its keyframe header's one color-space bit can name.
///
/// Intel's i965 reads none of the color a conversion is handed: the BT.601 coefficients are
/// constants of its RGB to NV12 shaders, so H.264, H.265, and AV1 declare what those produce,
/// limited range on Sandy Bridge and full range on every later part. Haswell's was measured (an
/// HD 4400 on 2.4.1, luma and chroma); Sandy Bridge's, Ivy Bridge's, Bay Trail's, Broadwell's,
/// CherryView's, and Skylake's and later come from the shaders of 2.4.1, the driver's last
/// release, and how browsers show BT.601 at limited range, Sandy Bridge's, is untested. VP8
/// and VP9 keep theirs, which the RTP color-space extension fixes for each codec.
///
/// The driver is named rather than the part, since Broadwell and later also run iHD, which
/// converts to what it is asked for, and rather than measured, since reading a conversion back
/// would slow every session's open, a resize's included, on drivers that do as they are asked.
fn declared_color(vendor: &str, codec: Codec) -> ColorDescription {
    let fixed = vendor.contains("i965") && !matches!(codec, Codec::Vp8 | Codec::Vp9);
    ColorDescription {
        primaries: 1,
        transfer: 1,
        matrix: if fixed || codec == Codec::Vp8 { 6 } else { 1 },
        full_range: fixed && !vendor.contains("Sandybridge"),
        rgb: false,
    }
}

/// The color standard a video processor is told for `wanted`: the explicit one where the
/// driver takes it, since the properties then say everything; else the standard whose
/// matrix, transfer, and primaries come closest, weighted four, two, and one, or none when
/// nothing matches at all.
fn color_standard(
    offered: &[VAProcColorStandardType],
    wanted: ColorDescription,
) -> VAProcColorStandardType {
    if offered.contains(&VAProcColorStandardExplicit) {
        return VAProcColorStandardExplicit;
    }
    const TABLE: [(VAProcColorStandardType, u8, u8, u8); 12] = [
        (VAProcColorStandardBT601, 5, 6, 5),
        (VAProcColorStandardBT601, 6, 6, 6),
        (VAProcColorStandardBT709, 1, 1, 1),
        (VAProcColorStandardBT470M, 4, 4, 4),
        (VAProcColorStandardBT470BG, 5, 5, 5),
        (VAProcColorStandardSMPTE170M, 6, 6, 6),
        (VAProcColorStandardSMPTE240M, 7, 7, 7),
        (VAProcColorStandardGenericFilm, 8, 1, 1),
        (VAProcColorStandardSRGB, 1, 13, 0),
        (VAProcColorStandardXVYCC601, 1, 11, 5),
        (VAProcColorStandardXVYCC709, 1, 11, 1),
        (VAProcColorStandardBT2020, 9, 14, 9),
    ];
    let matrix_counts = !wanted.rgb;
    let worst = 4 * u32::from(matrix_counts) + 2 + 1;
    let mut best = (worst, VAProcColorStandardNone);
    for &standard in offered {
        for &(_, primaries, transfer, matrix) in TABLE.iter().filter(|t| t.0 == standard) {
            let score = 4 * u32::from(matrix_counts && wanted.matrix != matrix)
                + 2 * u32::from(wanted.transfer != transfer)
                + u32::from(wanted.primaries != primaries);
            if score < best.0 {
                best = (score, standard);
            }
        }
    }
    best.1
}

/// The driver's image format of `fourcc`, with the masks it wants an image created with.
fn image_format(device: &Device, fourcc: u32) -> Option<VAImageFormat> {
    let api = device.api;
    let mut formats: Vec<VAImageFormat> = vec![
        unsafe { std::mem::zeroed() };
        unsafe { (api.vaMaxNumImageFormats)(device.display) }.max(0)
            as usize
    ];
    let mut count: c_int = 0;
    if unsafe { (api.vaQueryImageFormats)(device.display, formats.as_mut_ptr(), &mut count) }
        != VA_STATUS_SUCCESS as VAStatus
    {
        return None;
    }
    formats[..count.max(0) as usize]
        .iter()
        .find(|f| f.fourcc == fourcc)
        .copied()
}

/// The DRM format modifier of a buffer laid out as its allocator chose, unnamed.
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The DRM format modifier of rows packed one after another.
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Intel Gen 9-11 Yf-tiled layout (4 KB tile swizzle distinct from legacy Y-tiling).
const I915_FORMAT_MOD_YF_TILED: u64 = 0x0100_0000_0000_0003;
/// Intel Gen 12 render-compressed Y-tiled layout (2 planes, software aux table).
const I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS: u64 = 0x0100_0000_0000_0006;
/// Intel Gen 12 media-compressed Y-tiled layout (2 planes, software aux table).
const I915_FORMAT_MOD_Y_TILED_GEN12_MC_CCS: u64 = 0x0100_0000_0000_0007;
/// Intel Meteor Lake / Arrow Lake render-compressed Tile 4 layout (2 planes, software aux table).
const I915_FORMAT_MOD_4_TILED_MTL_RC_CCS: u64 = 0x0100_0000_0000_000d;
/// Intel Meteor Lake / Arrow Lake media-compressed Tile 4 layout (2 planes, software aux table).
const I915_FORMAT_MOD_4_TILED_MTL_MC_CCS: u64 = 0x0100_0000_0000_000e;
/// Intel Meteor Lake / Arrow Lake render-compressed Tile 4 layout with a clear-color plane
/// (3 planes, software aux table).
const I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC: u64 = 0x0100_0000_0000_000f;
/// Intel Lunar Lake / Panther Lake compressed Tile 4 layout (1 plane, compression state outside the
/// buffer).
const I915_FORMAT_MOD_4_TILED_LNL_CCS: u64 = 0x0100_0000_0000_0010;
/// Intel Battlemage discrete GPU compressed Tile 4 layout (1 plane, FlatCCS compression state
/// outside the buffer).
const I915_FORMAT_MOD_4_TILED_BMG_CCS: u64 = 0x0100_0000_0000_0011;

/// `DRM_FORMAT_MOD_VENDOR_AMD`, the top byte of every AMD modifier.
const DRM_FORMAT_MOD_VENDOR_AMD: u64 = 0x02;
/// `AMD_FMT_MOD_DCC_SHIFT`: the bit of an AMD modifier that says its layout is DCC-compressed,
/// the same bit on every generation from GFX8 on.
const AMD_FMT_MOD_DCC_SHIFT: u32 = 13;

/// Whether `modifier` is one of AMD's with Delta Color Compression, its fields read as
/// `drm_fourcc.h` lays them out: AMD's vendor byte in bits 63:56 and the DCC bit set.
fn amd_dcc(modifier: u64) -> bool {
    modifier >> 56 == DRM_FORMAT_MOD_VENDOR_AMD && (modifier >> AMD_FMT_MOD_DCC_SHIFT) & 1 == 1
}

/// Which dmabuf layouts a hardware session reads as they are laid out, by the driver behind
/// it: the modifiers a host compositor is offered for the session's frames, and those its
/// import refuses ahead of `vaCreateSurfaces` rather than accept and misread.
///
/// Intel's iHD refuses Gen 9's CCS modifiers (`I915_FORMAT_MOD_Y_TILED_CCS`,
/// `I915_FORMAT_MOD_Yf_TILED_CCS`), Gen 12's clear-color modifier
/// (`I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS_CC`), and all three Arc DG2 CCS modifiers
/// (`I915_FORMAT_MOD_4_TILED_DG2_RC_CCS`, `I915_FORMAT_MOD_4_TILED_DG2_MC_CCS`,
/// `I915_FORMAT_MOD_4_TILED_DG2_RC_CCS_CC`) via `SetSurfaceParameterFromModifier`'s default case
/// (`VA_STATUS_ERROR_INVALID_PARAMETER`), so `legacy_descriptor_reads` already keeps them off
/// direct scanout. For Meteor Lake / Arrow Lake's `I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC` and the
/// multi-plane software-aux-table CCS modifiers, iHD's `SetSurfaceParameterFromModifier` returns
/// success, yet its external-surface GMM setup drops the third clear-color plane, leaves
/// `Surf.MmcMode` disabled (`GMM_MMC_DISABLED`), and leaves `BaseHeight` unaligned, so VPP
/// converts the buffer into striped corruption (or hangs on 10-bit surfaces). The same switch
/// also collapses `I915_FORMAT_MOD_Yf_TILED` onto plain `TILING_Y` without setting
/// `Flags.Info.TiledYf`, reading Yf tiles with the wrong swizzle. Lunar Lake / Panther Lake's
/// `I915_FORMAT_MOD_4_TILED_LNL_CCS` and Battlemage's `I915_FORMAT_MOD_4_TILED_BMG_CCS` share one
/// case in `SetSurfaceParameterFromModifier`, and `CreateExternalSurface` assigns
/// `GMM_RESOURCE_USAGE_STAGING` (1-way coherent). In `gmmlib`'s Xe2 PAT table
/// (`GmmXe2_LPGCachePolicy`), every standard compressed entry is non-coherent and the 1-way
/// coherent compressed entry is disabled below Panther Lake (`IGFX_PTL`), so on Lunar Lake and
/// Battlemage `PATIdxCompressed` stays `GMM_PAT_ERROR` and `CachePolicyGetPATIndex` silently falls
/// back to an uncompressed PAT index; `mos_vm_bind_sync_xe` then binds the FlatCCS surface without
/// `LosslessCompressionEn`, and VPP converts the compressed bytes into noise (Panther Lake's
/// `I915_FORMAT_MOD_4_TILED_LNL_CCS` converts into noise as well).
///
/// Mesa's radeonsi imports AMD's DCC modifiers, then reads the compressed bytes as plain pixels
/// where it converts the frame off the shader cores: on VCN's own converter (EFC, VCN 2 and
/// later but Renoir's) from Mesa 22.1 through 24.2.0, and on the VPE block of the APUs that have
/// one from 24.0 through 24.3. Later Mesa tells DCC by its metadata plane (`meta_offset`) and
/// converts on the shader cores instead, but a GFX12 buffer compresses without one, which no
/// check of Mesa's sees.
///
/// A buffer of a refused layout reaches the encoder through the GLES renderer, whose Mesa
/// importers (`iris`, `radeonsi`) read every plane into an uncompressed target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum DmabufReader {
    /// Every layout the import takes is read as laid out (NVENC, and other VA-API drivers).
    #[default]
    Any,
    /// Intel's iHD: no Yf tiling, no multi-plane software-aux-table CCS, and no Xe2 single-plane
    /// CCS (`LNL_CCS`, `BMG_CCS`).
    IntelIhd,
    /// Mesa's radeonsi: no DCC.
    Radeonsi,
}

impl DmabufReader {
    /// The reader of the VA-API driver libva names `vendor`.
    pub fn of_vaapi(vendor: &str) -> Self {
        if vendor.contains("iHD") {
            Self::IntelIhd
        } else if vendor.contains("radeonsi") {
            Self::Radeonsi
        } else {
            Self::Any
        }
    }

    /// The reader `byte` carries, as `self as u8` gives it to an atomic.
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::IntelIhd,
            2 => Self::Radeonsi,
            _ => Self::Any,
        }
    }

    /// Whether the driver reads a DRM PRIME 2 dmabuf of `modifier` as it is laid out.
    pub fn reads(self, modifier: u64) -> bool {
        match self {
            Self::Any => true,
            Self::IntelIhd => !matches!(
                modifier,
                I915_FORMAT_MOD_YF_TILED
                    | I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS
                    | I915_FORMAT_MOD_Y_TILED_GEN12_MC_CCS
                    | I915_FORMAT_MOD_4_TILED_MTL_RC_CCS
                    | I915_FORMAT_MOD_4_TILED_MTL_MC_CCS
                    | I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC
                    | I915_FORMAT_MOD_4_TILED_LNL_CCS
                    | I915_FORMAT_MOD_4_TILED_BMG_CCS
            ),
            Self::Radeonsi => !amd_dcc(modifier),
        }
    }
}

/// Whether the external-buffer descriptor reads a dmabuf of `modifier` as it is laid out, once
/// the PRIME 2 descriptor answered `prime2` (None where it was not tried).
///
/// That descriptor carries no modifier: the driver takes the layout from what the kernel says of
/// the object, which is nothing for a buffer in a discrete GPU's local memory and never a
/// compression. A buffer whose modifier is unnamed or linear reads as laid out there, as does any
/// on a driver that does not know the PRIME 2 memory type at all. A buffer of another modifier
/// the driver refused through PRIME 2 does not: iHD refuses Arc's compressed Tile 4 layouts, and
/// read as linear they encode as noise.
fn legacy_descriptor_reads(modifier: u64, prime2: Option<VAStatus>) -> bool {
    matches!(modifier, DRM_FORMAT_MOD_INVALID | DRM_FORMAT_MOD_LINEAR)
        || prime2 == Some(VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE as VAStatus)
}

/// The dma-buf object `fd` names, as its device and inode: two fds of one buffer give the same.
fn object_identity(fd: i32) -> Option<(u64, u64)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some((st.st_dev, st.st_ino))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1080p frame is refined from a twenty-fifth of a bit a pixel on: 60 fps at 5 Mbit/s,
    /// 8 fps at 0.7, not 60 fps at 2 Mbit/s or 8 fps at 0.5.
    #[test]
    fn radeonsi_refines_from_a_twenty_fifth_of_a_bit_a_pixel() {
        assert!(refines(5_000_000, 60.0, 1920, 1080));
        assert!(refines(700_000, 8.0, 1920, 1080));
        assert!(!refines(2_000_000, 60.0, 1920, 1080));
        assert!(!refines(500_000, 8.0, 1920, 1080));
    }

    /// A compressed Tile 4 buffer PRIME 2 refused is not read again without its layout; an
    /// unnamed or linear one is, and any on a driver without the PRIME 2 memory type.
    #[test]
    fn a_refused_tiled_dmabuf_is_not_imported_without_its_modifier() {
        let dg2_rc_ccs_cc = 0x0100_0000_0000_000c;
        let refused = Some(VA_STATUS_ERROR_INVALID_SURFACE as VAStatus);
        let unknown = Some(VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE as VAStatus);
        assert!(!legacy_descriptor_reads(dg2_rc_ccs_cc, refused));
        assert!(legacy_descriptor_reads(DRM_FORMAT_MOD_LINEAR, refused));
        assert!(legacy_descriptor_reads(DRM_FORMAT_MOD_INVALID, None));
        assert!(legacy_descriptor_reads(dg2_rc_ccs_cc, unknown));
    }

    /// The VA-API vendor strings of the drivers whose readers differ.
    const IHD: &str = "Intel iHD driver for Intel(R) Gen Graphics - 25.2.3 ()";
    const RADEONSI: &str = "Mesa Gallium driver 26.0.8-1ubuntu0.3 for AMD Radeon Pro VII (radeonsi, vega20, ACO, DRM 3.57, 6.8.0-142-generic)";

    /// AMD modifiers as `drm_fourcc.h` composes them: GFX9 64K_S_X, alone and with DCC, retile and
    /// independent 64-byte blocks; GFX10.3 64K_R_X with pipe-aligned DCC of 128-byte blocks; GFX12
    /// 256K_2D, alone and with DCC of 256-byte blocks.
    const GFX9: u64 = 0x0200_0000_0000_1901;
    const GFX9_DCC_RETILE: u64 = 0x0200_0000_0001_7901;
    const GFX10_3_DCC: u64 = 0x0200_0000_0006_bb03;
    const GFX12: u64 = 0x0200_0000_0000_0405;
    const GFX12_DCC: u64 = 0x0200_0000_0008_2405;
    /// NVIDIA's block-linear layout of page kind 0xfe, whose kind sets bit 13 too.
    const NVIDIA_BLOCK_LINEAR: u64 = 0x0300_0000_006f_e014;

    /// DCC is AMD's vendor byte with bit 13 set, on every tile version; bit 13 of another vendor's
    /// modifier, linear and the unnamed layout are not DCC.
    #[test]
    fn amd_dcc_is_the_dcc_bit_of_an_amd_modifier() {
        for dcc in [GFX9_DCC_RETILE, GFX10_3_DCC, GFX12_DCC] {
            assert!(amd_dcc(dcc), "{dcc:#x}");
        }
        for plain in [
            GFX9,
            GFX12,
            NVIDIA_BLOCK_LINEAR,
            DRM_FORMAT_MOD_LINEAR,
            DRM_FORMAT_MOD_INVALID,
        ] {
            assert!(!amd_dcc(plain), "{plain:#x}");
        }
    }

    /// radeonsi refuses AMD's DCC layouts and reads its uncompressed tiled ones, linear and the
    /// unnamed layout; NVENC and iHD keep every AMD layout they are handed.
    #[test]
    fn radeonsi_refuses_dcc_and_reads_every_uncompressed_layout() {
        let radeonsi = DmabufReader::of_vaapi(RADEONSI);
        assert_eq!(radeonsi, DmabufReader::Radeonsi);
        for dcc in [GFX9_DCC_RETILE, GFX10_3_DCC, GFX12_DCC] {
            assert!(!radeonsi.reads(dcc), "{dcc:#x} on radeonsi");
            assert!(DmabufReader::Any.reads(dcc), "{dcc:#x} on NVENC");
            assert!(DmabufReader::IntelIhd.reads(dcc), "{dcc:#x} on iHD");
        }
        for plain in [
            GFX9,
            GFX12,
            NVIDIA_BLOCK_LINEAR,
            DRM_FORMAT_MOD_LINEAR,
            DRM_FORMAT_MOD_INVALID,
        ] {
            assert!(radeonsi.reads(plain), "{plain:#x} on radeonsi");
        }
    }

    /// iHD refuses Intel's Yf-tiled, multi-plane software-aux-table CCS (including Arrow Lake /
    /// Meteor Lake's `I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC`), and Xe2 single-plane CCS
    /// (`I915_FORMAT_MOD_4_TILED_LNL_CCS`, `I915_FORMAT_MOD_4_TILED_BMG_CCS`) modifiers ahead of
    /// `vaCreateSurfaces`, while keeping linear and uncompressed X/Y/Tile-4 layouts, and leaving
    /// other drivers untouched.
    #[test]
    fn ihd_refuses_modifiers_that_it_misimports() {
        let ihd = DmabufReader::of_vaapi(IHD);
        let radeonsi = DmabufReader::of_vaapi(RADEONSI);
        for broken in [
            I915_FORMAT_MOD_YF_TILED,
            I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS,
            I915_FORMAT_MOD_Y_TILED_GEN12_MC_CCS,
            I915_FORMAT_MOD_4_TILED_MTL_RC_CCS,
            I915_FORMAT_MOD_4_TILED_MTL_MC_CCS,
            I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC,
            I915_FORMAT_MOD_4_TILED_LNL_CCS,
            I915_FORMAT_MOD_4_TILED_BMG_CCS,
        ] {
            assert!(!ihd.reads(broken), "{broken:#x} on iHD");
            assert!(radeonsi.reads(broken), "{broken:#x} on non-iHD");
        }
        let x_tiled = 0x0100_0000_0000_0001;
        let y_tiled = 0x0100_0000_0000_0002;
        let tile4 = 0x0100_0000_0000_0009;
        for allowed in [
            DRM_FORMAT_MOD_LINEAR,
            DRM_FORMAT_MOD_INVALID,
            x_tiled,
            y_tiled,
            tile4,
        ] {
            assert!(ihd.reads(allowed), "{allowed:#x} on iHD");
        }
    }

    /// Intel's low-power H.264 encoder is named no more regions than its three native zones at a
    /// constant quantizer, and every region it reports under its rate control.
    #[test]
    fn intel_low_power_constant_quantizer_names_at_most_three_regions() {
        let lp = VAEntrypointEncSliceLP;
        let full = VAEntrypointEncSlice;
        let intel = Hardware::VaapiIntel;
        assert_eq!(roi_regions(Some(0x210), intel, lp, false), 3);
        assert_eq!(roi_regions(Some(0x210), intel, lp, true), 16);
        assert_eq!(roi_regions(Some(0x010), intel, lp, true), 0);
        assert_eq!(roi_regions(Some(0x210), intel, full, false), 16);
        assert_eq!(roi_regions(Some(0x002), intel, lp, false), 2);
        assert_eq!(roi_regions(None, intel, lp, false), 0);
    }

    /// A held key frame gets a second of the rate, and never less than 1.6 bits a pixel.
    #[test]
    fn a_held_key_frame_gets_a_second_of_the_rate_and_enough_for_the_picture() {
        assert_eq!(held_key_bits(500_000, 1920, 1080), 1.6 * 1920.0 * 1080.0);
        assert_eq!(held_key_bits(8_000_000, 1920, 1080), 8_000_000.0);
    }

    /// The planar surface is tried first wherever a device both allocates and renders it, the
    /// packed one after it, and the profile ladder names the 4:4:4 profiles only where a
    /// codec carries them.
    #[test]
    fn surface_and_profile_ladders() {
        assert_eq!(FULLCOLOR_FOURCCS, [VA_FOURCC_444P, VA_FOURCC_XYUV]);
        assert_eq!(fourcc_name(VA_FOURCC_XYUV), "vuyx");
        assert_eq!(fourcc_name(VA_FOURCC_444P), "yuv444p");
        assert!(
            profile_ladder(Codec::H264, true, 8).is_empty(),
            "no 4:4:4 H.264 profile is served"
        );
        assert_eq!(profile_ladder(Codec::H265, true, 8), [VAProfileHEVCMain444]);
        assert_eq!(profile_ladder(Codec::Vp9, true, 8), [VAProfileVP9Profile1]);
        assert!(profile_ladder(Codec::Av1, true, 8).is_empty());
        assert_eq!(
            profile_ladder(Codec::H265, false, 10),
            [VAProfileHEVCMain10]
        );
        assert_eq!(
            profile_ladder(Codec::H265, true, 10),
            [VAProfileHEVCMain444_10]
        );
        assert_eq!(
            profile_ladder(Codec::Vp9, false, 10),
            [VAProfileVP9Profile2]
        );
        assert_eq!(profile_ladder(Codec::Vp9, true, 10), [VAProfileVP9Profile3]);
        assert_eq!(
            profile_ladder(Codec::Av1, false, 10),
            [VAProfileAV1Profile0]
        );
        assert!(profile_ladder(Codec::H264, false, 10).is_empty());
        assert!(profile_ladder(Codec::Vp8, false, 10).is_empty());
        for codec in Codec::VIDEO {
            assert!(!profile_ladder(codec, false, 8).is_empty(), "{codec:?}");
        }
    }

    /// The color standard follows libavfilter's choice: explicit wherever the driver takes
    /// it, else the closest standard by matrix, transfer, and primaries, with an RGB source
    /// scored on transfer and primaries alone and a tie going to the one the driver lists
    /// first.
    #[test]
    fn the_color_standard_is_the_nearest_the_driver_offers() {
        let explicit = [VAProcColorStandardBT601, VAProcColorStandardExplicit];
        assert_eq!(
            color_standard(&explicit, ColorDescription::SRGB_SOURCE),
            VAProcColorStandardExplicit
        );
        let classic = [
            VAProcColorStandardBT601,
            VAProcColorStandardBT709,
            VAProcColorStandardSMPTE170M,
            VAProcColorStandardSRGB,
        ];
        assert_eq!(
            color_standard(&classic, ColorDescription::SRGB_SOURCE),
            VAProcColorStandardBT709
        );
        let bt709 = ColorDescription {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: false,
            rgb: false,
        };
        assert_eq!(color_standard(&classic, bt709), VAProcColorStandardBT709);
        let bt601 = ColorDescription { matrix: 6, ..bt709 };
        assert_eq!(
            color_standard(&classic, bt601),
            VAProcColorStandardBT601,
            "the driver's first of two equal matches"
        );
        assert_eq!(
            color_standard(&classic[2..], bt601),
            VAProcColorStandardSMPTE170M
        );
        assert_eq!(
            color_standard(&[VAProcColorStandardBT2020], bt709),
            VAProcColorStandardNone,
            "a total mismatch names no standard"
        );
    }

    /// Slices follow the driver's structure: as many rows as asked where rows are free, equal
    /// rows where the driver wants them equal, a power of two of rows where that is all it
    /// takes, and one row each where only that is.
    #[test]
    fn slice_layout_follows_the_driver() {
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_ARBITRARY_ROWS, 32, 68, 4),
            Ok((4, 17))
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_POWER_OF_TWO_ROWS, 32, 68, 4),
            Ok((5, 16))
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_EQUAL_ROWS, 128, 68, 4),
            Ok((68, 1))
        );
        assert!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_EQUAL_ROWS, 32, 68, 4).is_err(),
            "more slices than the driver takes"
        );
        assert_eq!(
            slice_layout(
                VA_ENC_SLICE_STRUCTURE_EQUAL_ROWS | VA_ENC_SLICE_STRUCTURE_EQUAL_MULTI_ROWS,
                256,
                68,
                4
            ),
            Ok((4, 17)),
            "equal rows of more than one where the driver offers both"
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_EQUAL_MULTI_ROWS, 32, 68, 4),
            Ok((4, 17))
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_EQUAL_MULTI_ROWS, 32, 67, 4),
            Ok((4, 17)),
            "the last slice is the shorter one"
        );
        assert!(slice_layout(0, 32, 68, 4).is_err());
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_ARBITRARY_ROWS, 32, 2, 4),
            Ok((2, 1)),
            "no more slices than rows"
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_ARBITRARY_ROWS, 2, 68, 4),
            Ok((2, 34)),
            "no more slices than the driver takes"
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_ARBITRARY_ROWS, 1, 68, 4),
            Ok((1, 68))
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_POWER_OF_TWO_ROWS, 4, 68, 4),
            Ok((3, 32))
        );
        assert_eq!(
            slice_layout(VA_ENC_SLICE_STRUCTURE_POWER_OF_TWO_ROWS, 1, 68, 4),
            Ok((1, 128))
        );
    }

    /// Construction either stands a session up or says why it could not; a half-built
    /// encoder must never reach a caller, and a session never quietly changes chroma. Runs
    /// everywhere: a host without a VA-API device exercises the error path.
    #[test]
    fn construction_answers_or_refuses() {
        let mut settings = CaptureSettings {
            width: 128,
            height: 128,
            codec: Codec::H264,
            video_fullcolor: true,
            ..Default::default()
        };
        for codec in Codec::VIDEO {
            settings.codec = codec;
            match VaapiEncoder::new(&settings, codec, Input::Host { rgba: false }) {
                Ok(enc) => assert_eq!(
                    enc.is_fullcolor(),
                    matches!(codec, Codec::H265 | Codec::Vp9),
                    "{codec:?}"
                ),
                Err(e) => assert!(!e.is_empty(), "refusal must carry a reason"),
            }
        }
        settings.video_fullcolor = false;
        match VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false }) {
            Ok(enc) => assert!(!enc.is_fullcolor(), "4:2:0 session reports 4:4:4"),
            Err(e) => assert!(!e.is_empty(), "refusal must carry a reason"),
        }
        assert!(VaapiEncoder::new(&settings, Codec::Jpeg, Input::Host { rgba: false }).is_err());
    }

    /// On a VA-API device (`cargo test vaapi_ -- --ignored --nocapture`): an AMD VCE device is
    /// told from a VCN one by the kernel, and its H.264 key frame is one slice, as a Skylake's
    /// or a Broxton's is on the low-power entry point.
    #[test]
    #[ignore]
    fn vaapi_vce_h264_is_one_slice() {
        let (w, h) = (1920usize, 1080usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let mut enc = VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false })
            .expect("a VA-API H.264 session");
        let frame: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w) as u8, (i / w) as u8, 0x80, 0xff])
            .collect();
        let key = enc
            .encode_host(&frame, w * 4, false, 0, 25, true)
            .expect("encode");
        let slices = super::super::codec::annexb_nals(&key)
            .filter(|n| matches!(n[0] & 0x1f, 1 | 5))
            .count();
        println!(
            "{}: VCE {}, {slices} slice(s) in the key frame",
            enc.vendor(),
            enc.device.vce
        );
        let wanted = if enc.device.one_slice_h264(enc.negotiated.entrypoint) {
            1
        } else {
            SLICES as usize
        };
        assert_eq!(slices, wanted);
    }

    /// On a VA-API device (`cargo test vaapi_color_patches -- --ignored --nocapture`): flat red,
    /// green, and blue patches decode to the Y, Cb, and Cr the declared matrix and range give
    /// them, so the chroma holds the matrix as well as the luma does, whatever the driver.
    #[test]
    #[ignore]
    fn vaapi_color_patches_hold_the_declared_color() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (1280usize, 256usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let mut enc = match VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false }) {
            Ok(enc) => enc,
            Err(e) => {
                println!("H264: {e}");
                return;
            }
        };
        println!(
            "H264 on {}, full range: {}",
            enc.vendor(),
            enc.is_full_range()
        );
        let band = w / 3;
        let mut frame = vec![0u8; w * h * 4];
        for (i, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = i % w;
            let (r, g, b) = if x < band {
                (191u8, 0u8, 0u8)
            } else if x < 2 * band {
                (0u8, 191u8, 0u8)
            } else {
                (0u8, 0u8, 191u8)
            };
            px.copy_from_slice(&[b, g, r, 0xff]);
        }
        let out = enc
            .encode_host(&frame, w * 4, false, 0, 25, true)
            .expect("encode");
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        assert!(dec.decode(&out).expect("decode"));
        let pic = dec.frame().expect("frame");
        let names = ["red", "green", "blue"];
        let declared = enc.color;
        let (kr, kb) = if declared.matrix == 6 {
            (0.299, 0.114)
        } else {
            (0.2126, 0.0722)
        };
        let expected = [(191.0, 0.0, 0.0), (0.0, 191.0, 0.0), (0.0, 0.0, 191.0)].map(
            |(r, g, b): (f64, f64, f64)| {
                let y = kr * r + (1.0 - kr - kb) * g + kb * b;
                let (cb, cr) = ((b - y) / (2.0 * (1.0 - kb)), (r - y) / (2.0 * (1.0 - kr)));
                let (offset, luma, chroma) = if declared.full_range {
                    (0.0, 1.0, 1.0)
                } else {
                    (16.0, 219.0 / 255.0, 224.0 / 255.0)
                };
                (
                    (offset + y * luma).round() as i64,
                    (128.0 + cb * chroma).round() as i64,
                    (128.0 + cr * chroma).round() as i64,
                )
            },
        );
        for (k, name) in names.iter().enumerate() {
            let x0 = k * band + band / 4;
            let x1 = k * band + 3 * band / 4;
            let (mut ya, mut ua, mut va, mut n) = (0i64, 0i64, 0i64, 0i64);
            for yy in 0..h {
                for x in x0..x1 {
                    let i = yy * pic.y_stride + x;
                    ya += i64::from(pic.y[i]);
                    let ci = (yy / 2) * (pic.uv_stride) + (x / 2);
                    ua += i64::from(pic.u[ci]);
                    va += i64::from(pic.v[ci]);
                    n += 1;
                }
            }
            let (y, u, v) = (ya / n, ua / n, va / n);
            let (ey, eu, ev) = expected[k];
            println!("{name}: Y={y} Cb={u} Cr={v}  (expected {ey}/{eu}/{ev})");
            assert!(
                (y - ey).abs() <= 4 && (u - eu).abs() <= 4 && (v - ev).abs() <= 4,
                "{name}: measured ({y},{u},{v}) vs expected ({ey},{eu},{ev})"
            );
        }
    }

    /// On a VA-API device (`cargo test vaapi_declares_the_color -- --ignored --nocapture`): a
    /// gray step wedge decodes to the levels the declared range gives it, and the decoder reads
    /// that range from the stream. No matrix moves a gray, so the range alone is checked.
    #[test]
    #[ignore]
    fn vaapi_declares_the_color_the_video_processor_produces() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (1024usize, 128usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let mut enc = match VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false }) {
            Ok(enc) => enc,
            Err(e) => {
                println!("H264: {e}");
                return;
            }
        };
        let full = enc.is_full_range();
        println!("H264 on {}, full range: {full}", enc.vendor());
        let steps = 16usize;
        let band = w / steps;
        let mut frame = vec![0u8; w * h * 4];
        for (i, px) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let level = ((i % w) / band * 255 / (steps - 1)) as u8;
            px[..3].fill(level);
            px[3] = 0xff;
        }
        let out = enc
            .encode_host(&frame, w * 4, false, 0, 25, true)
            .expect("encode");
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        assert!(dec.decode(&out).expect("decode"));
        let pic = dec.frame().expect("frame");
        assert_eq!(
            pic.full_range, full,
            "the VUI the decoder read names the range the session declared"
        );
        for step in 0..steps {
            let level = (step * 255 / (steps - 1)) as f64;
            let expected = if full {
                level
            } else {
                16.0 + level * 219.0 / 255.0
            };
            let decoded: f64 = (0..h)
                .flat_map(|y| (0..band).map(move |x| y * pic.y_stride + x + step * band))
                .map(|i| f64::from(pic.y[i]))
                .sum::<f64>()
                / (band * h) as f64;
            assert!(
                (decoded - expected).abs() <= 8.0,
                "step {step} drawn {level} decoded {decoded:.1} against {expected:.1}: the \
                 samples the decoder gets must span the range the stream declares"
            );
            println!("step {step}: drawn {level}, decoded {decoded:.1}, expected {expected:.1}");
        }
    }

    /// A 1280x720 BGRA picture that moves: a bar crossing 12 pixels a frame, a checkerboard band
    /// 4, and fresh noise below row 480.
    fn moving_picture(t: usize) -> Vec<u8> {
        let (w, h) = (1280usize, 720usize);
        let noise = |n: usize| {
            let mut x = (n as u64 ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x ^= x >> 31;
            x as u8
        };
        let bar = (t * 12) % (w - 160);
        let mut f = vec![0u8; w * h * 4];
        for (i, px) in f.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let bgr: [u8; 3] = if y >= 480 {
                let n = (t % 4) * w * 240 + (y - 480) * w + x;
                [noise(3 * n), noise(3 * n + 1), noise(3 * n + 2)]
            } else if (96..160).contains(&y) {
                [if ((x + t * 4) / 16 + (y - 96) / 16).is_multiple_of(2) {
                    255
                } else {
                    0
                }; 3]
            } else if y >= 160 && (bar..bar + 160).contains(&x) {
                [0x28, 0x3c, 0xdc]
            } else {
                [0x78, 0x28, 0x1e]
            };
            px[..3].copy_from_slice(&bgr);
            px[3] = 0xff;
        }
        f
    }

    /// Encode `moving_picture` for 120 frames, reporting a loss `depth` frames back every
    /// `every` frames from frame `from`, and decode it twice, once without the frames lost:
    /// the frames predicted past a loss, those from an anchor among them, the key frames after
    /// the first, how far the second decoder's pictures come from the first's at most, the
    /// worst average distance of a picture from its source, and whether the device keeps
    /// anchors (`keeps_anchors`). With `deepened_at` the session opens with one reference frame
    /// and takes its own depth at that frame (`deepen_references`).
    fn predict_past_losses(
        codec: Codec,
        deepened_at: Option<usize>,
        from: usize,
        every: usize,
        depth: usize,
    ) -> Option<(usize, usize, usize, f64, f64, bool)> {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (1280usize, 720usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec,
            target_fps: 60.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 8000,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let opened = CaptureSettings {
            video_reference_frames: u32::from(deepened_at.is_some()),
            ..settings.clone()
        };
        let mut enc = match VaapiEncoder::new(&opened, codec, Input::Host { rgba: false }) {
            Ok(enc) => enc,
            Err(e) => {
                println!("{codec:?}: {e}");
                return None;
            }
        };
        println!("{codec:?} on {}", enc.vendor());
        let (mut whole, mut lossy) = (
            VideoDecoder::new(codec).expect("decoder"),
            VideoDecoder::new(codec).expect("decoder"),
        );
        let reported = |r: usize| r >= from && (r - from).is_multiple_of(every);
        let (mut past, mut anchored, mut keys, mut apart, mut worst) = (0, 0, 0, 0f64, 0f64);
        for t in 0..120usize {
            if deepened_at == Some(t) {
                enc.deepen_references(&settings);
            }
            if reported(t) {
                assert!(enc.invalidate_reference((t - depth) as u16), "{codec:?}");
            }
            let from_anchor = matches!(&enc.references,
                Some(References::Window(win)) if win.predicting_anchor().is_some());
            let src = moving_picture(t);
            let out = enc
                .encode_host(&src, w * 4, false, t as u64, 25, t == 0)
                .expect("encode");
            match enc.last_reference() {
                Reference::None if t > 0 => keys += 1,
                Reference::Frame(r) if r as usize + 1 != t => {
                    past += 1;
                    anchored += usize::from(from_anchor);
                }
                _ => {}
            }
            assert!(whole.decode(&out).expect("decode"), "{codec:?}: frame {t}");
            if (t + 1..=t + depth).any(reported) {
                continue;
            }
            assert!(
                lossy.decode(&out).expect("decode"),
                "{codec:?}: lossy frame {t}"
            );
            let (a, b) = (whole.frame().unwrap(), lossy.frame().unwrap());
            let mut sum = 0f64;
            for y in (0..480).step_by(2) {
                for x in (0..w).step_by(2) {
                    let i = (y * w + x) * 4;
                    let (bb, g, r) = (
                        f64::from(src[i]),
                        f64::from(src[i + 1]),
                        f64::from(src[i + 2]),
                    );
                    let luma = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * bb) * 219.0 / 255.0;
                    let (pa, pb) = (
                        f64::from(a.y[y * a.y_stride + x]),
                        f64::from(b.y[y * b.y_stride + x]),
                    );
                    sum += (pb - luma).abs();
                    apart = apart.max((pa - pb).abs());
                }
            }
            worst = worst.max(sum / (240.0 * (w / 2) as f64));
        }
        println!(
            "{codec:?}: {past} frames predicted past a loss ({anchored} from an anchor), {keys} key frames; the lossy decoder at most {apart:.0} levels from the whole one, {worst:.1} on average from the source at worst"
        );
        Some((
            past,
            anchored,
            keys,
            apart,
            worst,
            enc.device.keeps_anchors(),
        ))
    }

    /// On a VA-API device: every codec it encodes decodes, frame for frame, to the picture the
    /// encoder kept as its reference, over two seconds of `moving_picture` at a constant rate
    /// with the one reference a WebSockets page streams with, since every frame after one the
    /// decoder rebuilds otherwise predicts from the difference until a key frame. Every codec
    /// the device opens has its reconstruction read and compared, where the driver gives a
    /// reading of one (`Device::reads_reconstructions`).
    #[test]
    #[ignore]
    fn vaapi_reconstruction_matches_the_decoder() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (1280usize, 720usize);
        let mut opened = 0;
        for codec in [Codec::H264, Codec::H265, Codec::Vp8, Codec::Vp9, Codec::Av1] {
            let settings = CaptureSettings {
                width: w as i32,
                height: h as i32,
                codec,
                target_fps: 60.0,
                video_cbr_mode: true,
                video_bitrate_kbps: 8000,
                video_reference_frames: 1,
                omit_stripe_headers: true,
                ..Default::default()
            };
            let mut enc = match VaapiEncoder::new(&settings, codec, Input::Host { rgba: false }) {
                Ok(enc) => enc,
                Err(e) => {
                    println!("{codec:?}: {e}");
                    continue;
                }
            };
            opened += 1;
            if !enc.measures() {
                println!("{codec:?} on {}: no reconstruction to read", enc.vendor());
                continue;
            }
            let mut dec = VideoDecoder::new(codec).expect("decoder");
            let (mut compared, mut apart, mut worst) = (0usize, 0usize, 0u8);
            for t in 0..120usize {
                let out = enc
                    .encode_host(&moving_picture(t), w * 4, false, t as u64, 25, t == 0)
                    .expect("encode");
                assert!(dec.decode(&out).expect("decode"), "{codec:?}: frame {t}");
                let frame = dec.frame().expect("frame");
                let recon = enc
                    .surfaces_of
                    .get(&(t as u64))
                    .copied()
                    .unwrap_or_else(|| panic!("{codec:?}: frame {t} kept no reconstruction"));
                let Some((VA_FOURCC_NV12, _, rows)) = enc.luma_rows(recon) else {
                    panic!("{codec:?}: frame {t}'s reconstruction reads back as no NV12 luma");
                };
                for (row, y) in rows.chunks(w).zip((0..h).step_by(PSNR_ROW_STEP)) {
                    for (x, &kept) in row.iter().enumerate() {
                        let shown = frame.y[y * frame.y_stride + x];
                        compared += 1;
                        if shown != kept {
                            apart += 1;
                            worst = worst.max(shown.abs_diff(kept));
                        }
                    }
                }
            }
            println!(
                "{codec:?} on {}: {apart} of {compared} sampled pixels apart, at most {worst} levels",
                enc.vendor()
            );
            assert!(compared > 0, "{codec:?}: nothing compared");
            assert_eq!(
                apart, 0,
                "{codec:?}: the decoder's pictures left the encoder's"
            );
        }
        assert!(opened > 0, "no codec opened on this device");
    }

    /// On a VA-API device (`cargo test vaapi_ -- --ignored --nocapture`): a loss reported every
    /// thirteen frames, four frames deep, is predicted past from the frame before it: a decoder
    /// that never saw the lost frames shows every later picture as one that saw them all does.
    /// So it does in a session that opened with one reference frame, once it has deepened, which
    /// costs the one key frame it starts over on.
    #[test]
    #[ignore]
    fn vaapi_predicts_past_a_lost_frame() {
        for (codec, deepened_at) in [
            (Codec::H264, None),
            (Codec::H265, None),
            (Codec::H264, Some(8)),
            (Codec::H265, Some(8)),
        ] {
            if let Some((past, _, keys, apart, worst, _)) =
                predict_past_losses(codec, deepened_at, 13, 13, 4)
            {
                assert!(past >= 5, "{codec:?}: {past} predicted past a loss");
                assert_eq!(keys, usize::from(deepened_at.is_some()), "{codec:?}");
                assert!(
                    apart < 2.0,
                    "{codec:?}: the decoder without the lost frames is {apart} off"
                );
                assert!(worst < 20.0, "{codec:?}: {worst} off the source");
            }
        }
    }

    /// On a VA-API device that keeps anchors (`keeps_anchors`): a loss older than the recent
    /// frames, twelve frames deep after the anchors at 48 and 96 (H.264; H.265 marks one every
    /// twelve), is predicted past from an anchor, and an H.264 one four frames deep covering the
    /// anchor at 48 from the recent frame before it, the lost anchor listed long-term while held;
    /// either way the decoder that never saw the lost frames shows every later picture as one
    /// that saw them all does. (Deeper, a gap FFmpeg fills would push that frame out of a
    /// browser's decoder, and the window codes a key frame: `forget_stale`.) On one that keeps
    /// none (iHD) the loss older than the recent frames is answered with a key frame, and the
    /// one four frames deep is predicted past from a recent frame, with no key frame.
    #[test]
    #[ignore]
    fn vaapi_predicts_from_an_anchor() {
        for (codec, from, every, depth, want) in [
            (Codec::H264, 70, 40, 12, 2),
            (Codec::H264, 52, 1000, 4, 0),
            (Codec::H265, 70, 40, 12, 2),
        ] {
            if let Some((past, anchored, keys, apart, worst, anchors)) =
                predict_past_losses(codec, None, from, every, depth)
            {
                if anchors {
                    assert!(
                        past >= 1 && anchored == want.min(past),
                        "{codec:?}: {anchored} of {past} from an anchor"
                    );
                    assert_eq!(keys, 0);
                } else if want > 0 {
                    assert!(
                        anchored == 0 && keys >= 1,
                        "{codec:?}: a loss past the recent frames took {keys} key frames"
                    );
                } else {
                    assert!(
                        past >= 1 && keys == 0,
                        "{codec:?}: {past} predicted past the loss, {keys} key frames"
                    );
                }
                assert!(
                    apart < 2.0,
                    "the decoder without the lost frames is {apart} off"
                );
                assert!(worst < 20.0, "{worst} off the source");
            }
        }
    }

    /// A node the kernel answers no DRM query on is not VCE.
    #[test]
    fn a_node_that_is_not_amdgpu_is_not_vce() {
        let node = std::fs::File::open("/dev/null").unwrap();
        assert!(!amd_vce(node.as_raw_fd()));
    }

    /// On a VA-API device (`cargo test vaapi_ -- --ignored --nocapture`): whichever sequence
    /// parameter set the driver writes, the key frame bounds reordering at zero and decodes.
    #[test]
    #[ignore]
    fn vaapi_h264_bounds_reordering_at_zero() {
        use crate::encoders::sps::fixtures::assert_no_reorder;
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (1280usize, 720usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            video_cbr_mode: true,
            video_bitrate_kbps: 4000,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let mut enc = VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false })
            .expect("a VA-API H.264 session");
        let frame: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w) as u8, (i / w) as u8, 0x80, 0xff])
            .collect();
        let key = enc
            .encode_host(&frame, w * 4, false, 0, 25, true)
            .expect("encode");
        assert_no_reorder(&key, enc.vendor());
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        assert!(
            dec.decode(&key).expect("the bounded key frame decodes"),
            "no picture"
        );
    }

    /// On a VA-API device (`cargo test vaapi_ -- --ignored --nocapture`): a constant-rate H.264
    /// session at 2160p decodes close to its source at 60 fps, after a change to 75 fps, and
    /// back, its SPS declaring the level each rate needs (5.2, 6.0, 5.2) whatever level the
    /// driver is told (`h264_driver_level`). OpenH264, the decoder here, refuses an SPS above
    /// 5.2, so the copy it decodes declares 5.2; the pictures are the encoder's.
    #[test]
    #[ignore]
    fn vaapi_h264_constant_rate_decodes_above_level_5_2() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h, tile_w, tile_h) = (3840usize, 2160usize, 1280usize, 720usize);
        let mut settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            target_fps: 60.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 39000,
            omit_stripe_headers: true,
            ..Default::default()
        };
        let mut enc = VaapiEncoder::new(&settings, Codec::H264, Input::Host { rgba: false })
            .expect("a VA-API H.264 session");
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        let mut phases = Vec::new();
        for (phase, fps, level) in [(0usize, 60.0, 52u8), (1, 75.0, 60), (2, 60.0, 52)] {
            if phase > 0 {
                settings.target_fps = fps;
                enc.reconfigure_rate(&settings).expect("reconfigure");
            }
            let (mut declared, mut failed, mut worst) = (None, 0, 0f64);
            for t in phase * 30..phase * 30 + 30 {
                let tile = moving_picture(t);
                let src: Vec<u8> = (0..h)
                    .flat_map(|y| {
                        let row = &tile[(y % tile_h) * tile_w * 4..][..tile_w * 4];
                        [row, row, row].concat()
                    })
                    .collect();
                let out = enc
                    .encode_host(&src, w * 4, false, t as u64, 25, t == 0)
                    .expect("encode");
                let sps = super::super::codec::annexb_nals(&out)
                    .find(|n| n[0] & 0x1f == 7 && n.len() > 3)
                    .map(|n| n.as_ptr() as usize - out.as_ptr() as usize + 3);
                let mut fed = out.clone();
                if let Some(at) = sps {
                    declared = Some(out[at]);
                    fed[at] = fed[at].min(52);
                }
                if !dec.decode(&fed).unwrap_or(false) {
                    failed += 1;
                    continue;
                }
                let p = dec.frame().unwrap();
                let mut sum = 0f64;
                for y in (0..h).step_by(4) {
                    for x in (0..w).step_by(4) {
                        let i = (y * w + x) * 4;
                        let (b, g, r) = (
                            f64::from(src[i]),
                            f64::from(src[i + 1]),
                            f64::from(src[i + 2]),
                        );
                        let luma = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
                        sum += (f64::from(p.y[y * p.y_stride + x]) - luma).abs();
                    }
                }
                worst = worst.max(sum / ((h / 4) * (w / 4)) as f64);
            }
            println!(
                "{} {fps} fps: level {declared:?}, {failed} frames undecodable, {worst:.1} on average from the source at worst",
                enc.vendor()
            );
            phases.push((fps, level, declared, failed, worst));
        }
        for (fps, level, declared, failed, worst) in phases {
            assert_eq!(declared, Some(level), "{fps} fps");
            assert_eq!(failed, 0, "{fps} fps");
            assert!(worst < 20.0, "{fps} fps: {worst} off the source");
        }
    }

    /// On a VA-API device (`cargo test vaapi_ -- --ignored --nocapture`, its render node in
    /// `PIXELFLUX_TEST_RENDER_NODE`, else the one the session opens): a zero-copy session keeps
    /// its import of each recurring dmabuf (`dmabuf_surface`), so a buffer repainted between
    /// frames, with another buffer's frames in between, decodes to what was painted last, never
    /// to the picture it held when it was first imported.
    #[test]
    #[ignore]
    fn vaapi_dmabuf_import_follows_the_buffer() {
        use crate::encoders::nvenc::gpu_tests::{
            assert_painted, block_rect, decoded_means, gpu_render_on, paint_dmabuf, painted_dmabuf,
        };
        use crate::webcam::decode::VideoDecoder;
        let (w, h) = (1280u32, 720u32);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            ..Default::default()
        };
        let Some((gbm, mut renderer)) =
            gpu_render_on(|| crate::render_node_path(settings.encode_node_index.max(0)))
        else {
            return;
        };
        let mut enc = VaapiEncoder::new(&settings, Codec::H264, Input::Dmabuf)
            .expect("a zero-copy VA-API H.264 session");
        let mut dec = VideoDecoder::new(Codec::H264).expect("decoder");
        let (_a_bo, mut a) = painted_dmabuf(&gbm, &mut renderer, w, h, 1);
        let (_b_bo, mut b) = painted_dmabuf(&gbm, &mut renderer, w, h, 2);
        for frame in 0..8u32 {
            let seed = frame + 1;
            let (name, buffer) = if frame % 2 == 0 {
                ("A", &mut a)
            } else {
                ("B", &mut b)
            };
            if frame >= 2 {
                paint_dmabuf(&mut renderer, buffer, w, h, seed);
            }
            let out = enc
                .encode_dmabuf(buffer, u64::from(frame), 25, frame == 0)
                .expect("encode");
            let (block, bg) = decoded_means(&mut dec, &out, block_rect(w, h, seed));
            println!(
                "{} frame {frame} (buffer {name}): block {block:.1?}, background {bg:.1?}",
                enc.vendor()
            );
            assert_painted(&format!("frame {frame}, buffer {name}"), block, bg, 6.0);
        }
        assert_eq!(enc.imports.len(), 2, "one import a buffer");
    }

    /// On an Intel iHD VA-API device (`cargo test vaapi_ -- --ignored --nocapture`): reproduce
    /// iHD's four-bit `SkipEmulationByteCount` overflow on four-slice `2496x1392` and `2508x1402`
    /// H.264 when `VAEncPackedHeaderSlice` is handed pre-escaped (`has_emulation_bytes = 1`,
    /// `unescaped_slice_headers = false`) at `idr_pic_id = 127` (`16`-byte slice 1 header
    /// containing `0x00 0x00 0x03 0x02`) on both `VAEntrypointEncSliceLP` and
    /// `VAEntrypointEncSlice`, and verify that handing iHD unescaped slice RBSP
    /// (`has_emulation_bytes = 0`, `unescaped_slice_headers = true`) encodes four decodable
    /// slices matching the encoder's reconstruction across `15`–`16`-byte headers (`idr_pic_id`
    /// `0..=4094`), zero-copy dmabuf rings, `VAEncROI` sweeps, and reference-loss recovery.
    #[test]
    #[ignore]
    fn vaapi_ihd_four_slice_headers_escape_past_fifteen_bytes() {
        use crate::encoders::FrameEncoder;
        use crate::encoders::nvenc::gpu_tests::gpu_render_on;
        use crate::encoders::software::StripeState;
        use crate::pipeline::{
            Damage, EncoderQuality, decide_hw_fullframe, plan_refinement, refinement_coded,
        };
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        use gbm::{BufferObjectFlags, Format as GbmFormat};
        use smithay::backend::renderer::{Bind, Color32F, Frame as _, Renderer as _};
        use smithay::utils::{Physical, Rectangle, Size, Transform};

        let Some((gbm, mut renderer)) = gpu_render_on(|| crate::render_node_path(0)) else {
            return;
        };
        let probe = Arc::new(Device::open(&libva().expect("libva"), 0).expect("render node"));
        if !probe.vendor.contains("iHD") {
            println!("{}: skipping iHD-specific packed-slice test", probe.vendor);
            return;
        }
        let paint = |renderer: &mut smithay::backend::renderer::gles::GlesRenderer,
                     dmabuf: &mut Dmabuf,
                     w: i32,
                     h: i32,
                     cursor: Option<(i32, i32, i32, i32)>| {
            let mut fb = renderer.bind(dmabuf).expect("bind dmabuf");
            let size: Size<i32, Physical> = (w, h).into();
            let mut frame = renderer
                .render(&mut fb, size, Transform::Normal)
                .expect("render");
            let stripes: [[f32; 3]; 4] = [
                [0.20, 0.28, 0.64],
                [0.70, 0.24, 0.30],
                [0.24, 0.48, 0.62],
                [0.64, 0.46, 0.20],
            ];
            for row in 0..16i32 {
                let c = stripes[(row as usize) % stripes.len()];
                let y0 = (row * h) / 16;
                let y1 = ((row + 1) * h) / 16;
                for col in 0..8i32 {
                    let x0 = (col * w) / 8;
                    let x1 = ((col + 1) * w) / 8;
                    let boost: f32 = if (row + col) % 2 == 0 { 1.12 } else { 0.68 };
                    let rect: Rectangle<i32, Physical> =
                        Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into());
                    frame
                        .draw_solid(
                            rect,
                            &[Rectangle::from_size(rect.size)],
                            Color32F::new(
                                (c[0] * boost).min(0.95_f32),
                                (c[1] * boost).min(0.95_f32),
                                (c[2] * boost).min(0.95_f32),
                                1.0,
                            ),
                        )
                        .expect("draw cell");
                }
            }
            if let Some((cx, cy, cw, ch)) = cursor {
                let rect: Rectangle<i32, Physical> =
                    Rectangle::new((cx, cy).into(), (cw, ch).into());
                frame
                    .draw_solid(
                        rect,
                        &[Rectangle::from_size(rect.size)],
                        Color32F::new(0.92, 0.85, 0.20, 1.0),
                    )
                    .expect("draw cursor");
            }
            let sync = frame.finish().expect("finish");
            let _ = sync.wait();
        };

        let listed = probe.encode_entrypoints(VAProfileH264High);
        for (w, h) in [(2496i32, 1392i32), (2508i32, 1402i32)] {
            let settings = CaptureSettings {
                width: w,
                height: h,
                codec: Codec::H264,
                target_fps: 60.0,
                video_cbr_mode: false,
                video_crf: 20,
                video_paintover_crf: 16,
                video_paintover_burst_frames: 5,
                paint_over_trigger_frames: 4,
                use_paint_over_quality: true,
                keyframe_interval_s: 0.2,
                omit_stripe_headers: true,
                ..Default::default()
            };
            let bo = gbm
                .create_buffer_object::<()>(
                    w as u32,
                    h as u32,
                    GbmFormat::Argb8888,
                    BufferObjectFlags::RENDERING,
                )
                .expect("bo");
            let mut dmabuf = crate::wayland::thread::create_dmabuf_from_bo(&bo);
            paint(&mut renderer, &mut dmabuf, w, h, None);

            for &ep in &[VAEntrypointEncSliceLP, VAEntrypointEncSlice] {
                if !listed.contains(&ep) || probe.one_slice_h264(ep) {
                    continue;
                }
                let ep_name = if ep == VAEntrypointEncSliceLP {
                    "EncSliceLP"
                } else {
                    "EncSlice"
                };

                let mut unpatched = VaapiEncoder::open(
                    &probe,
                    &settings,
                    Codec::H264,
                    Input::Dmabuf,
                    VAProfileH264High,
                    ep,
                    VA_FOURCC_NV12,
                    false,
                    8,
                )
                .expect("open unpatched");
                unpatched.negotiated.unescaped_slice_headers = false;
                if let Arm::H264(arm) = &mut unpatched.arm {
                    arm.set_idr_pic_id(126);
                }
                let ok_126 = unpatched
                    .encode_dmabuf(&dmabuf, 1, 20, true)
                    .expect("encode idr 126");
                let mut dec = VideoDecoder::new(Codec::H264).expect("dec 126");
                assert!(
                    dec.decode(&ok_126).expect("idr 126 decode"),
                    "{w}x{h} {ep_name}: idr_pic_id 126 (14-byte header) still fits 4-bit skip"
                );
                let bad_127 = unpatched
                    .encode_dmabuf(&dmabuf, 2, 20, true)
                    .expect("encode idr 127");
                let slices_127 = super::super::codec::annexb_nals(&bad_127)
                    .filter(|n| (n[0] & 0x1f) == 5)
                    .count();
                let mut dec_bad = VideoDecoder::new(Codec::H264).expect("dec 127");
                let res_127 = dec_bad.decode(&bad_127);
                println!(
                    "reproduced iHD SkipEmulationByteCount overflow {w}x{h} {ep_name} at idr_pic_id=127: slices={slices_127}, decode={res_127:?}"
                );
                assert!(
                    slices_127 < 4
                        || bad_127.windows(4).any(|w| w == [0, 0, 3, 3])
                        || !matches!(res_127, Ok(true)),
                    "{w}x{h} {ep_name}: escaped 16-byte slice 1 header must reproduce iHD corruption when unescaped_slice_headers is false"
                );
                drop(unpatched);

                let mut patched = VaapiEncoder::open(
                    &probe,
                    &settings,
                    Codec::H264,
                    Input::Dmabuf,
                    VAProfileH264High,
                    ep,
                    VA_FOURCC_NV12,
                    false,
                    8,
                )
                .expect("open patched");
                assert!(patched.negotiated.unescaped_slice_headers);
                for (step, id) in [0u16, 1, 126, 127, 128, 255, 512, 2047, 4094]
                    .into_iter()
                    .enumerate()
                {
                    let t = step as u64;
                    if let Arm::H264(arm) = &mut patched.arm {
                        arm.set_idr_pic_id(if t == 0 { id } else { id ^ 1 });
                    }
                    let pkt = patched
                        .encode_dmabuf(&dmabuf, t, 20, true)
                        .expect("encode patched key");
                    let slices = super::super::codec::annexb_nals(&pkt)
                        .filter(|n| (n[0] & 0x1f) == 5)
                        .count();
                    assert_eq!(
                        slices, 4,
                        "{w}x{h} {ep_name} idr_pic_id={id}: expected 4 IDR slices"
                    );
                    let mut fresh = VideoDecoder::new(Codec::H264).expect("fresh dec");
                    assert!(
                        fresh.decode(&pkt).expect("patched key decode"),
                        "{w}x{h} {ep_name} idr_pic_id={id} must decode cleanly"
                    );
                    let vf = fresh.frame().expect("decoded frame");
                    if patched.measures() {
                        let recon = patched.surfaces_of[&t];
                        let Some((VA_FOURCC_NV12, _, rows)) = patched.luma_rows(recon) else {
                            panic!("no NV12 recon");
                        };
                        let uw = w as usize;
                        let mut apart = 0u8;
                        for (row, y) in rows.chunks(uw).zip((0..h as usize).step_by(PSNR_ROW_STEP))
                        {
                            for (x, &kept) in row.iter().enumerate() {
                                apart = apart.max(vf.y[y * vf.y_stride + x].abs_diff(kept));
                            }
                        }
                        assert_eq!(
                            apart, 0,
                            "{w}x{h} {ep_name} idr_pic_id={id}: decoder diverged from reconstruction"
                        );
                    }
                }
                println!(
                    "verified fix {w}x{h} {ep_name}: 4 slices, 0 errors, recon_apart=0 across idr_pic_id 0..=4094"
                );
            }

            let va =
                VaapiEncoder::on_device(Arc::clone(&probe), &settings, Codec::H264, Input::Dmabuf)
                    .expect("default session");
            let mut enc = FrameEncoder::Vaapi(va);
            let mut st = StripeState {
                hash_changed: true,
                ..Default::default()
            };
            let mut stream_dec = VideoDecoder::new(Codec::H264).expect("stream dec");
            let (mut rois, mut idrs) = (0usize, 0usize);
            for t in 0..96usize {
                let dirty = t == 0 || t % 8 >= 4;
                let cursor = dirty.then_some((64 + (t as i32 * 16) % 400, 64, 96, 48));
                paint(&mut renderer, &mut dmabuf, w, h, cursor);
                if t == 40
                    && let FrameEncoder::Vaapi(v) = &mut enc
                {
                    assert!(v.invalidate_reference((t - 2) as u16));
                }
                let damage = if t == 0 {
                    Damage::Area(1.0)
                } else if dirty {
                    Damage::Area(0.01)
                } else {
                    Damage::None
                };
                let rects = [Rectangle::new((64, 64).into(), (512, 64).into())];
                let changed: Option<&[Rectangle<i32, Physical>]> = if t == 0 {
                    None
                } else if dirty {
                    Some(&rects)
                } else {
                    Some(&[])
                };
                let q = EncoderQuality::of(&enc);
                let mut d = decide_hw_fullframe(
                    &mut st,
                    &settings,
                    t as u16,
                    damage,
                    false,
                    t.is_multiple_of(16),
                    q,
                );
                plan_refinement(
                    &mut st,
                    &settings,
                    &mut d,
                    damage,
                    changed,
                    enc.refines(),
                    enc.last_quality(),
                    false,
                );
                if !d.send {
                    continue;
                }
                rois += usize::from(d.refine.is_some());
                d.prepare(&mut enc);
                let FrameEncoder::Vaapi(v) = &mut enc else {
                    unreachable!()
                };
                let pkt = v
                    .encode_dmabuf(&dmabuf, t as u64, d.target_qp, d.force_idr)
                    .expect("pipeline encode");
                let reference = v.last_reference();
                if matches!(reference, Reference::None) {
                    idrs += 1;
                }
                let q_after = EncoderQuality::of(&enc);
                refinement_coded(
                    &mut st,
                    &settings,
                    &d,
                    q_after,
                    (t as u16, reference),
                    pkt.len(),
                    false,
                    false,
                );
                assert!(
                    stream_dec.decode(&pkt).expect("pipeline decode"),
                    "{w}x{h} pipeline frame {t} must decode cleanly"
                );
            }
            println!(
                "verified pipeline {w}x{h}: {idrs} key frames, {rois} ROI-refined frames decoded cleanly"
            );
            assert!(idrs >= 5 && rois >= 1);
        }
    }
}
