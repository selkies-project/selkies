/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Decoders for the client camera uplink, and for the checks that read a session's own output
//! back.
//!
//! Clients send whatever their browser can produce: H.264 (WebCodecs or the WebRTC media track),
//! VP8/VP9/AV1/HEVC (same sources), or MJPEG from the canvas fallback. Every codec lands in the
//! same I420 view so the rest of the pipeline is codec-agnostic. H.264 decodes through Cisco
//! OpenH264, VP8 and VP9 through libvpx, AV1 through dav1d, HEVC through libde265, and MJPEG
//! through TurboJPEG, which pixelflux already uses for its own JPEG stripes. Decoding is
//! software here; a hardware decoder only changes which `Decoder` is constructed.

use std::ffi::{CStr, c_int, c_void};
use std::ptr;

use turbojpeg::{Decompressor, Image, PixelFormat, Subsamp, YuvImage};

use super::convert::{I420Buffer, I420View};

/// Input codecs, by wire id. The ids are part of the Selkies WebSocket framing and are exported to
/// Python as `VirtualCamera.CODEC_*`.
pub use crate::encoders::codec::Codec;
use crate::encoders::codec::{
    FRAME_KEY, annexb_nals, av1_is_key, h264_frame_type, h265_frame_type, vp8_is_key, vp9_is_key,
};
use crate::encoders::sps::{self, SRGB_TRANSFER};

/// Whether an encoded frame is a key frame, read from the bitstream itself: every codec here
/// declares it in its first bytes or NAL types.
pub fn sniff_keyframe(codec: Codec, data: &[u8]) -> Option<bool> {
    Some(match codec {
        Codec::Jpeg => true,
        Codec::H264 => h264_frame_type(data) == FRAME_KEY,
        Codec::H265 => h265_frame_type(data) == FRAME_KEY,
        Codec::Vp8 => vp8_is_key(data),
        Codec::Vp9 => vp9_is_key(data),
        Codec::Av1 => av1_is_key(data),
    })
}

#[derive(Debug)]
pub enum DecodeError {
    /// The packet could not be decoded; the stream needs a keyframe to resynchronize.
    Corrupt(String),
    /// The decoder itself failed and must be recreated.
    Fatal(String),
}

/// The longest encoded frame the decoders take: OpenH264 and libde265 are handed its length as
/// a C int.
pub const MAX_FRAME_LEN: usize = c_int::MAX as usize;

/// The widest or tallest picture a camera's JPEG may claim, far past any webcam, and the side of
/// the largest one the other codecs may, whose decoders size their buffers from the header too:
/// libde265 holds to it itself, and so does the VP9 decoder of our libvpx (`patches/libvpx`) in
/// every frame, of which only a key frame is asked here.
const MAX_SIDE: usize = 8192;

/// A frame's length in the integer type a decoder's C interface takes it in, or the frame
/// refused where it does not fit: cut short, the decoder would read another frame than the one
/// sent.
fn ffi_len<T: TryFrom<usize>>(data: &[u8]) -> Result<T, DecodeError> {
    T::try_from(data.len()).map_err(|_| {
        DecodeError::Corrupt(format!(
            "a frame of {} bytes is past what the decoder takes",
            data.len()
        ))
    })
}

pub trait Decoder {
    fn codec(&self) -> Codec;
    /// Decode one encoded frame. `Ok(true)` when `frame()` now holds a new picture.
    fn decode(&mut self, data: &[u8]) -> Result<bool, DecodeError>;
    fn frame(&self) -> Option<I420View<'_>>;
}

pub fn new_decoder(codec: Codec) -> Result<Box<dyn Decoder>, String> {
    match codec {
        Codec::Jpeg => Ok(Box::new(JpegDecoder::new()?)),
        _ => Ok(Box::new(VideoDecoder::new(codec)?)),
    }
}

/// The color a decoded stream declares: the matrix as ISO/IEC 23091-2 codes it (1 BT.709,
/// 5 BT.470BG, 6 SMPTE 170M, 2 unspecified), the transfer in the same codes (1 BT.709, 13 sRGB,
/// 2 unspecified, as in the two codecs that cannot declare one, VP8 and VP9), and whether the
/// range is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorTags {
    pub matrix: u8,
    pub transfer: u8,
    pub full_range: bool,
}

impl ColorTags {
    pub const BT709_LIMITED: Self = Self {
        matrix: 1,
        transfer: SRGB_TRANSFER,
        full_range: false,
    };
    pub const BT709_FULL: Self = Self {
        matrix: 1,
        transfer: SRGB_TRANSFER,
        full_range: true,
    };
    pub const BT470BG_LIMITED: Self = Self {
        matrix: 5,
        transfer: 2,
        full_range: false,
    };
    pub const BT470BG_FULL: Self = Self {
        matrix: 5,
        transfer: 2,
        full_range: true,
    };
}

/// The chroma sampling of a decoded picture.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chroma {
    C420,
    C422,
    C444,
}

/// One decoded picture as a backend hands it back: borrowed planes, valid until the backend
/// decodes again.
struct Picture {
    width: usize,
    height: usize,
    chroma: Chroma,
    planes: [*const u8; 3],
    strides: [usize; 3],
    tags: Option<ColorTags>,
}

impl Picture {
    unsafe fn plane(&self, i: usize, rows: usize, cols: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.planes[i], self.strides[i] * (rows - 1) + cols) }
    }
}

/// A software decoder for one of the inter-coded codecs.
pub struct VideoDecoder {
    codec: Codec,
    backend: Backend,
    picture: Option<Picture>,
    /// Planar copy of pictures that are not 4:2:0, or that a backend does not keep for us.
    converted: I420Buffer,
    from_converted: bool,
}

unsafe impl Send for VideoDecoder {}

enum Backend {
    H264(H264Backend),
    Vpx(VpxBackend),
    Av1(Box<Dav1dBackend>),
    Hevc(De265Backend),
}

impl VideoDecoder {
    pub fn new(codec: Codec) -> Result<Self, String> {
        let backend = match codec {
            Codec::H264 => Backend::H264(H264Backend::new()?),
            Codec::Vp8 | Codec::Vp9 => Backend::Vpx(VpxBackend::new(codec)?),
            Codec::Av1 => Backend::Av1(Box::new(Dav1dBackend::new()?)),
            Codec::H265 => Backend::Hevc(De265Backend::new()?),
            Codec::Jpeg => return Err("MJPEG decodes through the JPEG decoder".into()),
        };
        Ok(Self {
            codec,
            backend,
            picture: None,
            converted: I420Buffer::new(2, 2),
            from_converted: false,
        })
    }

    /// The color matrix and range the last decoded frame carries, as the bitstream declared
    /// them; unspecified where the codec cannot declare a matrix.
    pub fn color_tags(&self) -> Option<ColorTags> {
        self.picture.as_ref()?.tags
    }

    /// Average a 4:2:2 or 4:4:4 picture's chroma into the I420 copy.
    fn convert(&mut self) {
        let Some(p) = &self.picture else { return };
        let (w, h) = (p.width, p.height);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        self.converted.resize(w, h);
        let y_len = self.converted.y_len();
        let uv_len = self.converted.uv_len();
        let (yp, rest) = self.converted.data.split_at_mut(y_len);
        let (up, vp) = rest.split_at_mut(uv_len);
        let y = unsafe { p.plane(0, h, w) };
        for row in 0..h {
            yp[row * w..row * w + w]
                .copy_from_slice(&y[row * p.strides[0]..row * p.strides[0] + w]);
        }
        let (src_cw, src_ch) = match p.chroma {
            Chroma::C420 => (cw, ch),
            Chroma::C422 => (cw, h),
            Chroma::C444 => (w, h),
        };
        for (i, dst) in [(1usize, &mut *up), (2usize, &mut *vp)] {
            let src = unsafe { p.plane(i, src_ch, src_cw) };
            let s = p.strides[i];
            for row in 0..ch {
                for x in 0..cw {
                    let sum: u32 = match p.chroma {
                        Chroma::C420 => u32::from(src[row * s + x]) * 4,
                        Chroma::C422 => {
                            let (r0, r1) =
                                ((2 * row).min(src_ch - 1), (2 * row + 1).min(src_ch - 1));
                            (u32::from(src[r0 * s + x]) + u32::from(src[r1 * s + x])) * 2
                        }
                        Chroma::C444 => {
                            let (r0, r1) =
                                ((2 * row).min(src_ch - 1), (2 * row + 1).min(src_ch - 1));
                            let (x0, x1) = (2 * x, (2 * x + 1).min(src_cw - 1));
                            u32::from(src[r0 * s + x0])
                                + u32::from(src[r0 * s + x1])
                                + u32::from(src[r1 * s + x0])
                                + u32::from(src[r1 * s + x1])
                        }
                    };
                    dst[row * cw + x] = ((sum + 2) / 4) as u8;
                }
            }
        }
    }
}

impl Decoder for VideoDecoder {
    fn codec(&self) -> Codec {
        self.codec
    }

    fn decode(&mut self, data: &[u8]) -> Result<bool, DecodeError> {
        self.picture = None;
        let picture = match &mut self.backend {
            Backend::H264(b) => b.decode(data)?,
            Backend::Vpx(b) => b.decode(data)?,
            Backend::Av1(b) => b.decode(data)?,
            Backend::Hevc(b) => b.decode(data)?,
        };
        let Some(picture) = picture else {
            return Ok(false);
        };
        self.from_converted = picture.chroma != Chroma::C420;
        self.picture = Some(picture);
        if self.from_converted {
            self.convert();
        }
        Ok(true)
    }

    fn frame(&self) -> Option<I420View<'_>> {
        let p = self.picture.as_ref()?;
        let full_range = p.tags.is_some_and(|t| t.full_range);
        if self.from_converted {
            return Some(self.converted.view(full_range));
        }
        let (w, h) = (p.width, p.height);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        Some(I420View {
            width: w,
            height: h,
            y: unsafe { p.plane(0, h, w) },
            u: unsafe { p.plane(1, ch, cw) },
            v: unsafe { p.plane(2, ch, cw) },
            y_stride: p.strides[0],
            uv_stride: p.strides[1].min(p.strides[2]),
            full_range,
        })
    }
}

/// Cisco OpenH264, driven through its decoder interface: it conceals the blocks a stream
/// lost and hands back every picture it decodes, one behind a gap included, and the picture
/// stays in its own buffer until the next call.
struct H264Backend {
    decoder: *mut openh264_sys2::ISVCDecoder,
    tags: Option<ColorTags>,
}

impl Drop for H264Backend {
    fn drop(&mut self) {
        unsafe {
            if let Some(uninit) = self.api().and_then(|a| a.Uninitialize) {
                uninit(self.decoder);
            }
            openh264_sys2::source::APILoader::WelsDestroyDecoder(self.decoder);
        }
    }
}

impl H264Backend {
    /// The decoder's method table, behind the two pointers OpenH264 hands out.
    fn api(&self) -> Option<&openh264_sys2::ISVCDecoderVtbl> {
        unsafe { self.decoder.as_ref().and_then(|d| d.as_ref()) }
    }

    fn new() -> Result<Self, String> {
        use openh264_sys2::*;
        let mut decoder: *mut ISVCDecoder = ptr::null_mut();
        if unsafe { source::APILoader::WelsCreateDecoder(&mut decoder) } != 0 {
            return Err("OpenH264 created no decoder".into());
        }
        let me = Self {
            decoder,
            tags: None,
        };
        let initialize = me
            .api()
            .and_then(|a| a.Initialize)
            .ok_or("OpenH264 exposes no Initialize")?;
        let mut param: SDecodingParam = unsafe { std::mem::zeroed() };
        param.eEcActiveIdc = ERROR_CON_SLICE_MV_COPY_CROSS_IDR;
        param.sVideoProperty.size = std::mem::size_of::<SVideoProperty>() as u32;
        param.sVideoProperty.eVideoBsType = VIDEO_BITSTREAM_AVC;
        if unsafe { initialize(decoder, &param) } != 0 {
            return Err("OpenH264 refused to initialize".into());
        }
        Ok(me)
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, DecodeError> {
        use openh264_sys2::*;
        // Refused before the NAL scan reads all of it; the units are framed again below, so
        // the length is checked again where it is handed over.
        ffi_len::<c_int>(data)?;
        let mut sps = None;
        let mut scalable = false;
        for nal in annexb_nals(data) {
            match nal[0] & 0x1f {
                7 if sps.is_none() => sps = Some(nal),
                14 | 15 | 20 => scalable = true,
                _ => {}
            }
        }
        if let Some(sps) = sps {
            self.tags = Some(match sps::read_color(sps) {
                Some(signal) => ColorTags {
                    matrix: signal.matrix,
                    transfer: signal.transfer,
                    full_range: signal.full_range,
                },
                None => ColorTags {
                    matrix: 2,
                    transfer: 2,
                    full_range: false,
                },
            });
        }
        // OpenH264 also decodes the scalable extension, and a prefix or extension NAL unit naming
        // a layer above the base turns it to that layer for good, so it hands over no picture
        // again, key frames included. An AVC decoder ignores the extension's units (prefix,
        // subset SPS, extension slice), and so does this one.
        let mut avc = Vec::new();
        let data = if scalable {
            for nal in annexb_nals(data).filter(|n| !matches!(n[0] & 0x1f, 14 | 15 | 20)) {
                avc.extend_from_slice(&[0, 0, 0, 1]);
                avc.extend_from_slice(nal);
            }
            &avc[..]
        } else {
            data
        };
        let len: c_int = ffi_len(data)?;
        let mut dst: [*mut u8; 3] = [ptr::null_mut(); 3];
        let mut info: SBufferInfo = unsafe { std::mem::zeroed() };
        let decode = self
            .api()
            .and_then(|a| a.DecodeFrameNoDelay)
            .ok_or_else(|| DecodeError::Fatal("OpenH264 exposes no DecodeFrameNoDelay".into()))?;
        let mut state = unsafe {
            decode(
                self.decoder,
                data.as_ptr(),
                len,
                dst.as_mut_ptr(),
                &mut info,
            )
        };
        // A profile above baseline has the decoder hold each picture back until the next
        // one arrives, against reordering the stream never does: the held picture is this
        // access unit's, and flushing hands it over now, its buffer back in the pool
        // (`vendor/openh264-sys2`). A Baseline stream is never held.
        if info.iBufferStatus != 1
            && let Some(flush) = self.api().and_then(|a| a.FlushFrame)
        {
            state |= unsafe { flush(self.decoder, dst.as_mut_ptr(), &mut info) };
        }
        if info.iBufferStatus != 1 || dst.iter().any(|p| p.is_null()) {
            if state != dsErrorFree {
                return Err(DecodeError::Corrupt(format!(
                    "OpenH264 decoding state {state:#x}"
                )));
            }
            return Ok(None);
        }
        let system = unsafe { info.UsrData.sSystemBuffer };
        Ok(Some(Picture {
            width: system.iWidth as usize,
            height: system.iHeight as usize,
            chroma: Chroma::C420,
            planes: [dst[0], dst[1], dst[2]],
            strides: [
                system.iStride[0] as usize,
                system.iStride[1] as usize,
                system.iStride[1] as usize,
            ],
            tags: self.tags,
        }))
    }
}

/// libvpx's VP8 and VP9 decoders. VP9 declares its matrix and range in every frame; VP8's
/// keyframe header carries one color-space bit, BT.601 or reserved, and a clamping bit.
struct VpxBackend {
    codec: Codec,
    ctx: codec_sys::vpx::vpx_codec_ctx_t,
    tags: Option<ColorTags>,
}

impl Drop for VpxBackend {
    fn drop(&mut self) {
        unsafe { codec_sys::vpx::vpx_codec_destroy(&mut self.ctx) };
    }
}

/// VP8's `color_space` and `clamping_type` bits, the first two bool-coded fields of a key
/// frame's first partition.
fn vp8_color_bits(frame: &[u8]) -> Option<(bool, bool)> {
    if !vp8_is_key(frame) || frame.len() < 12 {
        return None;
    }
    let data = &frame[10..];
    let mut value = (u32::from(data[0]) << 8) | u32::from(data[1]);
    let mut range = 255u32;
    let mut bit_count = 0;
    let mut at = 2;
    let mut read = || {
        let split = 1 + (((range - 1) * 128) >> 8);
        let big = split << 8;
        let bit = value >= big;
        if bit {
            range -= split;
            value -= big;
        } else {
            range = split;
        }
        while range < 128 {
            value <<= 1;
            range <<= 1;
            bit_count += 1;
            if bit_count == 8 {
                bit_count = 0;
                value |= u32::from(data.get(at).copied().unwrap_or(0));
                at += 1;
            }
        }
        bit
    };
    let color_space = read();
    let clamping = read();
    Some((color_space, clamping))
}

impl VpxBackend {
    fn new(codec: Codec) -> Result<Self, String> {
        use codec_sys::vpx::*;
        let iface = unsafe {
            if codec == Codec::Vp8 {
                vpx_codec_vp8_dx()
            } else {
                vpx_codec_vp9_dx()
            }
        };
        let mut ctx: vpx_codec_ctx_t = unsafe { std::mem::zeroed() };
        if unsafe {
            vpx_codec_dec_init_ver(
                &mut ctx,
                iface,
                ptr::null(),
                0,
                VPX_DECODER_ABI_VERSION as c_int,
            )
        } != VPX_CODEC_OK
        {
            return Err(format!("libvpx opened no {} decoder", codec.name()));
        }
        Ok(Self {
            codec,
            ctx,
            tags: None,
        })
    }

    /// The width and height the header of a frame gives, 0 where it gives none.
    fn claims(&self, data: &[u8]) -> Result<(usize, usize), DecodeError> {
        use codec_sys::vpx::*;
        let mut info = vpx_codec_stream_info_t {
            sz: std::mem::size_of::<vpx_codec_stream_info_t>() as u32,
            ..Default::default()
        };
        let len = ffi_len(data)?;
        unsafe { vpx_codec_peek_stream_info(self.ctx.iface, data.as_ptr(), len, &mut info) };
        Ok((info.w as usize, info.h as usize))
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, DecodeError> {
        use codec_sys::vpx::*;
        // Asked ahead of the decode, which sizes its buffers from it: a distribution's libvpx has
        // no bound of its own.
        let (width, height) = self.claims(data)?;
        if width * height > MAX_SIDE * MAX_SIDE {
            return Err(DecodeError::Corrupt(format!(
                "a {} picture of {width}x{height}",
                self.codec.name()
            )));
        }
        if self.codec == Codec::Vp8
            && let Some((reserved, clamping)) = vp8_color_bits(data)
        {
            self.tags = Some(ColorTags {
                matrix: if reserved { 2 } else { 5 },
                transfer: 2,
                full_range: clamping,
            });
        }
        let len: u32 = ffi_len(data)?;
        let res =
            unsafe { vpx_codec_decode(&mut self.ctx, data.as_ptr(), len, ptr::null_mut(), 0) };
        if res != VPX_CODEC_OK {
            let mut text = unsafe { CStr::from_ptr(vpx_codec_err_to_string(res)) }
                .to_string_lossy()
                .into_owned();
            let detail = unsafe { vpx_codec_error_detail(&self.ctx) };
            if !detail.is_null() {
                let detail = unsafe { CStr::from_ptr(detail) }.to_string_lossy();
                text = format!("{text}: {detail}");
            }
            // The VP9 decoder loses a frame buffer to every damaged key frame before its first
            // whole one (libvpx 1.17.0), and without one it decodes nothing again.
            return Err(if res == VPX_CODEC_MEM_ERROR {
                DecodeError::Fatal(text)
            } else {
                DecodeError::Corrupt(text)
            });
        }
        let mut iter: vpx_codec_iter_t = ptr::null_mut();
        let mut image = None;
        while let Some(next) =
            ptr::NonNull::new(unsafe { vpx_codec_get_frame(&mut self.ctx, &mut iter) })
        {
            image = Some(next);
        }
        let Some(image) = image else { return Ok(None) };
        let img = unsafe { image.as_ref() };
        if img.bit_depth != 8 {
            return Err(DecodeError::Fatal(format!(
                "unsupported libvpx bit depth {}",
                img.bit_depth
            )));
        }
        let chroma = match (img.x_chroma_shift, img.y_chroma_shift) {
            (1, 1) => Chroma::C420,
            (1, 0) => Chroma::C422,
            (0, 0) => Chroma::C444,
            _ => {
                return Err(DecodeError::Fatal(format!(
                    "unsupported libvpx image format {}",
                    img.fmt
                )));
            }
        };
        if self.codec == Codec::Vp9 {
            let matrix = match img.cs {
                VPX_CS_BT_601 => 5,
                VPX_CS_BT_709 => 1,
                VPX_CS_SMPTE_170 => 6,
                VPX_CS_SMPTE_240 => 7,
                VPX_CS_BT_2020 => 9,
                VPX_CS_SRGB => 0,
                _ => 2,
            };
            self.tags = Some(ColorTags {
                matrix,
                transfer: 2,
                full_range: img.range == VPX_CR_FULL_RANGE,
            });
        }
        Ok(Some(Picture {
            width: img.d_w as usize,
            height: img.d_h as usize,
            chroma,
            planes: [img.planes[0], img.planes[1], img.planes[2]],
            strides: [
                img.stride[0] as usize,
                img.stride[1] as usize,
                img.stride[2] as usize,
            ],
            tags: self.tags,
        }))
    }
}

/// dav1d, at the frame delay of one a live uplink wants.
struct Dav1dBackend {
    ctx: *mut codec_sys::dav1d::Dav1dContext,
    picture: codec_sys::dav1d::Dav1dPicture,
    held: bool,
}

impl Drop for Dav1dBackend {
    fn drop(&mut self) {
        unsafe {
            if self.held {
                codec_sys::dav1d::dav1d_picture_unref(&mut self.picture);
            }
            codec_sys::dav1d::dav1d_close(&mut self.ctx);
        }
    }
}

impl Dav1dBackend {
    fn new() -> Result<Self, String> {
        use codec_sys::dav1d::*;
        let mut settings: Dav1dSettings = unsafe { std::mem::zeroed() };
        unsafe { dav1d_default_settings(&mut settings) };
        settings.n_threads = 2;
        settings.max_frame_delay = 1;
        settings.frame_size_limit = (MAX_SIDE * MAX_SIDE) as u32;
        settings.logger.callback = None;
        let mut ctx: *mut Dav1dContext = ptr::null_mut();
        if unsafe { dav1d_open(&mut ctx, &settings) } != 0 || ctx.is_null() {
            return Err("dav1d opened no decoder".into());
        }
        Ok(Self {
            ctx,
            picture: unsafe { std::mem::zeroed() },
            held: false,
        })
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, DecodeError> {
        use codec_sys::dav1d::*;
        const AGAIN: c_int = -(libc::EAGAIN);
        let mut input: Dav1dData = unsafe { std::mem::zeroed() };
        let buffer = unsafe { dav1d_data_create(&mut input, data.len()) };
        if buffer.is_null() {
            return Err(DecodeError::Fatal("dav1d allocated no input buffer".into()));
        }
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len()) };
        let mut got = false;
        loop {
            let sent = unsafe { dav1d_send_data(self.ctx, &mut input) };
            if sent < 0 && sent != AGAIN {
                unsafe { dav1d_data_unref(&mut input) };
                return Err(DecodeError::Corrupt(format!(
                    "dav1d refused the data ({sent})"
                )));
            }
            loop {
                let mut next: Dav1dPicture = unsafe { std::mem::zeroed() };
                let res = unsafe { dav1d_get_picture(self.ctx, &mut next) };
                if res == AGAIN {
                    break;
                }
                if res < 0 {
                    unsafe { dav1d_data_unref(&mut input) };
                    return Err(DecodeError::Corrupt(format!(
                        "dav1d decoded no picture ({res})"
                    )));
                }
                if self.held {
                    unsafe { dav1d_picture_unref(&mut self.picture) };
                }
                self.picture = next;
                self.held = true;
                got = true;
            }
            if sent == 0 {
                break;
            }
        }
        unsafe { dav1d_data_unref(&mut input) };
        if !got {
            return Ok(None);
        }
        let p = &self.picture;
        let chroma = match p.p.layout {
            DAV1D_PIXEL_LAYOUT_I420 => Chroma::C420,
            DAV1D_PIXEL_LAYOUT_I422 => Chroma::C422,
            DAV1D_PIXEL_LAYOUT_I444 => Chroma::C444,
            other => {
                return Err(DecodeError::Fatal(format!(
                    "unsupported dav1d layout {other}"
                )));
            }
        };
        if p.p.bpc != 8 {
            return Err(DecodeError::Fatal(format!(
                "unsupported dav1d bit depth {}",
                p.p.bpc
            )));
        }
        let tags = unsafe { p.seq_hdr.as_ref() }.map(|s| ColorTags {
            matrix: s.mtrx as u8,
            transfer: s.trc as u8,
            full_range: s.color_range != 0,
        });
        Ok(Some(Picture {
            width: p.p.w as usize,
            height: p.p.h as usize,
            chroma,
            planes: [
                p.data[0] as *const u8,
                p.data[1] as *const u8,
                p.data[2] as *const u8,
            ],
            strides: [
                p.stride[0] as usize,
                p.stride[1] as usize,
                p.stride[1] as usize,
            ],
            tags,
        }))
    }
}

/// The worker threads a libde265 of `version` (`de265_get_version_number`, two decimal digits a
/// byte) decodes on. Before 1.1.2 a row decoded beside the one above it (wavefronts, which x265
/// codes) learns of that row's progress from a plain integer, read without the lock it is written
/// under. An ARM core may show it the progress before the context table saved ahead of it, whose
/// reference count then goes wrong: the table is freed twice, or its count written after it is
/// freed. Such a library decodes on the calling thread, at about two thirds of the rate.
fn de265_workers(version: u32) -> c_int {
    if version >= 0x0101_0200 { 2 } else { 0 }
}

/// libde265. Its picture is valid only until the next call into the library, so the planes are
/// copied out as they come.
struct De265Backend {
    ctx: *mut codec_sys::de265::de265_decoder_context,
    planes: Vec<u8>,
}

/// libde265's own picture buffers, refused where the conformance window has a negative offset.
/// Before commit 956cd8c0 libde265 takes a pair of offsets whose sum wraps, and hands out
/// planes that start and end past the picture's own.
unsafe extern "C" fn de265_get_buffer(
    ctx: *mut codec_sys::de265::de265_decoder_context,
    spec: *mut codec_sys::de265::de265_image_spec,
    image: *mut codec_sys::de265::de265_image,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: libde265 passes the picture's description, and its default functions are static.
    unsafe {
        let crop = &*spec;
        if [
            crop.crop_left,
            crop.crop_right,
            crop.crop_top,
            crop.crop_bottom,
        ]
        .iter()
        .any(|&offset| offset < 0)
        {
            return 0;
        }
        let default = &*codec_sys::de265::de265_get_default_image_allocation_functions();
        default
            .get_buffer
            .map_or(0, |get| get(ctx, spec, image, userdata))
    }
}

impl Drop for De265Backend {
    fn drop(&mut self) {
        unsafe { codec_sys::de265::de265_free_decoder(self.ctx) };
    }
}

impl De265Backend {
    fn new() -> Result<Self, String> {
        use codec_sys::de265::*;
        let ctx = unsafe { de265_new_decoder() };
        if ctx.is_null() {
            return Err("libde265 opened no decoder".into());
        }
        unsafe {
            de265_set_parameter_bool(ctx, DE265_DECODER_PARAM_BOOL_SEI_CHECK_HASH, 0);
            let mut buffers = *de265_get_default_image_allocation_functions();
            buffers.get_buffer = Some(de265_get_buffer);
            de265_set_image_allocation_functions(ctx, &mut buffers, ptr::null_mut());
            let workers = de265_workers(de265_get_version_number());
            if workers > 0 {
                de265_start_worker_threads(ctx, workers);
            }
        }
        Ok(Self {
            ctx,
            planes: Vec::new(),
        })
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>, DecodeError> {
        use codec_sys::de265::*;
        let text = |err: de265_error| {
            unsafe { CStr::from_ptr(de265_get_error_text(err)) }
                .to_string_lossy()
                .into_owned()
        };
        let len: c_int = ffi_len(data)?;
        unsafe {
            let err = de265_push_data(
                self.ctx,
                data.as_ptr() as *const c_void,
                len,
                0,
                ptr::null_mut(),
            );
            if err != DE265_OK {
                return Err(DecodeError::Corrupt(text(err)));
            }
            de265_push_end_of_frame(self.ctx);
            // A decoded picture sits in the output queue until it is taken, and the decoder
            // reports more to do for as long as one does, so each round takes what is there.
            let mut image: *const de265_image = ptr::null();
            let mut more: c_int = 1;
            while more != 0 && image.is_null() {
                let err = de265_decode(self.ctx, &mut more);
                if err != DE265_OK && err != DE265_ERROR_WAITING_FOR_INPUT_DATA {
                    return Err(DecodeError::Corrupt(text(err)));
                }
                loop {
                    let next = de265_get_next_picture(self.ctx);
                    if next.is_null() {
                        break;
                    }
                    image = next;
                }
                if err == DE265_ERROR_WAITING_FOR_INPUT_DATA {
                    break;
                }
            }
            if image.is_null() {
                return Ok(None);
            }
            let (w, h) = (
                de265_get_image_width(image, 0) as usize,
                de265_get_image_height(image, 0) as usize,
            );
            let format = de265_get_chroma_format(image);
            let chroma = if format == de265_chroma_420 {
                Chroma::C420
            } else if format == de265_chroma_422 {
                Chroma::C422
            } else if format == de265_chroma_444 {
                Chroma::C444
            } else {
                return Err(DecodeError::Fatal(format!(
                    "unsupported libde265 chroma format {format}"
                )));
            };
            if (0..3).any(|c| de265_get_bits_per_pixel(image, c) != 8) {
                return Err(DecodeError::Fatal("unsupported libde265 bit depth".into()));
            }
            let tags = Some(ColorTags {
                matrix: de265_get_image_matrix_coefficients(image) as u8,
                transfer: de265_get_image_transfer_characteristics(image) as u8,
                full_range: de265_get_image_full_range_flag(image) != 0,
            });
            // The image lives only until the next libde265 call, so its planes are copied
            // into this backend's own buffer, laid out as the picture was.
            let (cw, ch) = match chroma {
                Chroma::C420 => (w.div_ceil(2), h.div_ceil(2)),
                Chroma::C422 => (w.div_ceil(2), h),
                Chroma::C444 => (w, h),
            };
            self.planes.resize(w * h + 2 * cw * ch, 0);
            let (yd, rest) = self.planes.split_at_mut(w * h);
            let (ud, vd) = rest.split_at_mut(cw * ch);
            for (c, dst, cols, rows) in [(0, yd, w, h), (1, ud, cw, ch), (2, vd, cw, ch)] {
                let mut stride: c_int = 0;
                let src = de265_get_image_plane(image, c, &mut stride);
                for row in 0..rows {
                    ptr::copy_nonoverlapping(
                        src.add(row * stride as usize),
                        dst.as_mut_ptr().add(row * cols),
                        cols,
                    );
                }
            }
            Ok(Some(Picture {
                width: w,
                height: h,
                chroma,
                planes: [
                    self.planes.as_ptr(),
                    self.planes[w * h..].as_ptr(),
                    self.planes[w * h + cw * ch..].as_ptr(),
                ],
                strides: [w, cw, cw],
                tags,
            }))
        }
    }
}

/// TurboJPEG decoder: 4:2:0 JPEGs with even sides decode straight into I420 planes; other
/// subsamplings, and an odd side, for which TurboJPEG pads the luma plane, take the RGB route and
/// are converted.
pub struct JpegDecoder {
    dec: Decompressor,
    out: I420Buffer,
    rgb: Vec<u8>,
    have_frame: bool,
}

impl JpegDecoder {
    pub fn new() -> Result<Self, String> {
        Ok(JpegDecoder {
            dec: Decompressor::new().map_err(|e| format!("turbojpeg: {}", e))?,
            out: I420Buffer::new(2, 2),
            rgb: Vec::new(),
            have_frame: false,
        })
    }
}

impl Decoder for JpegDecoder {
    fn codec(&self) -> Codec {
        Codec::Jpeg
    }

    fn decode(&mut self, data: &[u8]) -> Result<bool, DecodeError> {
        self.have_frame = false;
        let hdr = self
            .dec
            .read_header(data)
            .map_err(|e| DecodeError::Corrupt(format!("jpeg header: {}", e)))?;
        if hdr.width == 0 || hdr.height == 0 {
            return Err(DecodeError::Corrupt("empty jpeg".into()));
        }
        // The header is the peer's word, and the buffers are sized from it before any
        // pixel decodes.
        if hdr.width > MAX_SIDE || hdr.height > MAX_SIDE {
            return Err(DecodeError::Corrupt(format!(
                "jpeg of {}x{}",
                hdr.width, hdr.height
            )));
        }
        // A camera streams baseline JPEG, and so does every engine's canvas encoder the page
        // falls back to. Only a progressive JPEG makes libjpeg-turbo hold the whole picture's
        // coefficients while it decodes (the memory of CVE-2019-13960), so one is refused
        // before decoding.
        if hdr.is_progressive {
            return Err(DecodeError::Corrupt("progressive jpeg".into()));
        }
        self.out.resize(hdr.width, hdr.height);
        let even = hdr.width % 2 == 0 && hdr.height % 2 == 0;
        if hdr.subsamp == Subsamp::Sub2x2 && even {
            let img = YuvImage {
                pixels: &mut self.out.data[..],
                width: hdr.width,
                align: 1,
                height: hdr.height,
                subsamp: Subsamp::Sub2x2,
            };
            self.dec
                .decompress_to_yuv(data, img)
                .map_err(|e| DecodeError::Corrupt(format!("jpeg: {}", e)))?;
        } else {
            self.rgb.resize(hdr.width * hdr.height * 4, 0);
            let img = Image {
                pixels: &mut self.rgb[..],
                width: hdr.width,
                pitch: hdr.width * 4,
                height: hdr.height,
                format: PixelFormat::RGBA,
            };
            self.dec
                .decompress(data, img)
                .map_err(|e| DecodeError::Corrupt(format!("jpeg: {}", e)))?;
            let y_len = self.out.y_len();
            let uv_len = self.out.uv_len();
            let cw = hdr.width.div_ceil(2);
            let (yp, rest) = self.out.data.split_at_mut(y_len);
            let (up, vp) = rest.split_at_mut(uv_len);
            let mut planar = yuv::YuvPlanarImageMut {
                y_plane: yuv::BufferStoreMut::Borrowed(yp),
                y_stride: hdr.width as u32,
                u_plane: yuv::BufferStoreMut::Borrowed(up),
                u_stride: cw as u32,
                v_plane: yuv::BufferStoreMut::Borrowed(vp),
                v_stride: cw as u32,
                width: hdr.width as u32,
                height: hdr.height as u32,
            };
            yuv::rgba_to_yuv420(
                &mut planar,
                &self.rgb,
                (hdr.width * 4) as u32,
                yuv::YuvRange::Full,
                yuv::YuvStandardMatrix::Bt601,
                yuv::YuvConversionMode::Fast,
            )
            .map_err(|e| DecodeError::Corrupt(format!("rgb->i420: {:?}", e)))?;
        }
        self.have_frame = true;
        Ok(true)
    }

    fn frame(&self) -> Option<I420View<'_>> {
        if self.have_frame {
            Some(self.out.view(true))
        } else {
            None
        }
    }
}

/// `len` zero bytes mapped without backing, so a frame past what memory would hold costs
/// nothing until it is read.
#[cfg(all(test, unix))]
pub(super) struct Zeros(*mut c_void, usize);

#[cfg(all(test, unix))]
impl Zeros {
    pub(super) fn new(len: usize) -> Self {
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "{len} bytes mapped");
        Self(ptr, len)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.0 as *const u8, self.1) }
    }
}

#[cfg(all(test, unix))]
impl Drop for Zeros {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0, self.1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame whose length the decoder's C interface cannot carry is refused, not handed over
    /// at a truncated length.
    #[cfg(unix)]
    fn refuses_past_its_length(codec: Codec, len: usize) {
        let zeros = Zeros::new(len);
        let mut decoder = VideoDecoder::new(codec).unwrap();
        match decoder.decode(zeros.bytes()) {
            Err(DecodeError::Corrupt(e)) if e.contains("past what the decoder takes") => {}
            other => panic!("{codec:?} at {len} bytes: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn openh264_refuses_a_frame_of_2_gib() {
        refuses_past_its_length(Codec::H264, 1 << 31);
    }

    #[cfg(unix)]
    #[test]
    fn libde265_refuses_a_frame_of_2_gib() {
        refuses_past_its_length(Codec::H265, 1 << 31);
    }

    /// A libde265 whose rows can read each other's context tables too early decodes on one
    /// thread, the first release that orders them and those after it on two.
    #[test]
    fn libde265_decodes_on_threads_only_where_its_rows_are_ordered() {
        for version in [0x0100_0800, 0x0100_1600, 0x0100_1800, 0x0101_0100] {
            assert_eq!(de265_workers(version), 0, "{version:#010x}");
        }
        for version in [0x0101_0200, 0x0101_0300, 0x0200_0000] {
            assert_eq!(de265_workers(version), 2, "{version:#010x}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn libvpx_refuses_a_frame_past_4_gib() {
        refuses_past_its_length(Codec::Vp8, (1 << 32) + 16);
    }

    #[test]
    fn codec_ids_round_trip() {
        for id in 0..6 {
            let c = Codec::from_id(id).unwrap();
            assert_eq!(c as u32, id);
        }
        assert!(Codec::from_id(6).is_none());
    }

    #[test]
    fn h264_keyframe_sniff() {
        let idr = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 1, 0x65, 0x88,
        ];
        assert_eq!(sniff_keyframe(Codec::H264, &idr), Some(true));
        let p = [0, 0, 0, 1, 0x41, 0x9A];
        assert_eq!(sniff_keyframe(Codec::H264, &p), Some(false));
        assert_eq!(sniff_keyframe(Codec::Vp8, &[0x10, 0, 0]), Some(true));
        assert_eq!(sniff_keyframe(Codec::Vp8, &[0x11, 0, 0]), Some(false));
        assert_eq!(sniff_keyframe(Codec::Vp9, &[0x82, 0x49, 0x83]), Some(true));
        assert_eq!(sniff_keyframe(Codec::Vp9, &[0x86, 0]), Some(false));
        assert_eq!(
            sniff_keyframe(Codec::H265, &[0, 0, 1, 0x26, 0x01]),
            Some(true)
        );
        assert_eq!(
            sniff_keyframe(Codec::H265, &[0, 0, 1, 0x02, 0x01]),
            Some(false)
        );
        assert_eq!(
            sniff_keyframe(Codec::Av1, &[0x12, 0, 0x32, 0x01, 0x10]),
            Some(true)
        );
        assert_eq!(sniff_keyframe(Codec::Av1, &[0x32, 0x01, 0x30]), Some(false));
    }

    #[test]
    fn jpeg_round_trip() {
        let w = 64;
        let h = 48;
        let mut img = I420Buffer::new(w, h);
        let yl = img.y_len();
        let ul = img.uv_len();
        img.data[..yl].fill(200);
        img.data[yl..yl + ul].fill(100);
        img.data[yl + ul..].fill(150);
        let src = YuvImage {
            pixels: &img.data[..],
            width: w,
            align: 1,
            height: h,
            subsamp: Subsamp::Sub2x2,
        };
        let jpeg = turbojpeg::compress_yuv(src, 90).unwrap();
        let mut dec = JpegDecoder::new().unwrap();
        assert!(dec.decode(&jpeg).unwrap());
        let v = dec.frame().unwrap();
        assert_eq!((v.width, v.height), (w, h));
        assert!(v.full_range);
        let mid = v.y[(h / 2) * v.y_stride + w / 2];
        assert!((i32::from(mid) - 200).abs() <= 3, "luma {}", mid);
        let cu = v.u[(h / 4) * v.uv_stride + w / 4];
        assert!((i32::from(cu) - 100).abs() <= 3, "cb {}", cu);
    }

    /// A 4:2:0 picture with an odd side decodes too: TurboJPEG pads its planes to an even one,
    /// which the I420 buffer here does not.
    #[test]
    fn a_jpeg_with_an_odd_side_decodes() {
        for (w, h) in [(64usize, 49usize), (65, 48), (65, 49), (1, 1)] {
            let (pw, ph) = (w.next_multiple_of(2), h.next_multiple_of(2));
            let mut data = vec![200u8; pw * ph];
            data.resize(pw * ph + pw * ph / 4, 100);
            data.resize(pw * ph * 3 / 2, 150);
            let src = YuvImage {
                pixels: &data[..],
                width: w,
                align: 1,
                height: h,
                subsamp: Subsamp::Sub2x2,
            };
            let jpeg = turbojpeg::compress_yuv(src, 90).unwrap();
            let mut dec = JpegDecoder::new().unwrap();
            assert!(dec.decode(&jpeg).unwrap());
            let v = dec.frame().unwrap();
            assert_eq!((v.width, v.height), (w, h));
            let last = (h - 1) * v.y_stride + w - 1;
            let chroma = (h.div_ceil(2) - 1) * v.uv_stride + w.div_ceil(2) - 1;
            for (got, want) in [(v.y[last], 200), (v.u[chroma], 100), (v.v[chroma], 150)] {
                assert!(
                    (i32::from(got) - want).abs() <= 3,
                    "{w}x{h}: {got}, not {want}"
                );
            }
        }
    }

    /// A JPEG whose header claims a picture past `MAX_SIDE` is refused before its
    /// buffers are sized from the claim (65535x65535 would ask 6 GiB of the session host).
    #[test]
    fn a_jpeg_claiming_a_huge_picture_is_refused_before_allocating() {
        let (w, h) = (16usize, 16usize);
        let img = I420Buffer::new(w, h);
        let src = YuvImage {
            pixels: &img.data[..],
            width: w,
            align: 1,
            height: h,
            subsamp: Subsamp::Sub2x2,
        };
        let mut jpeg = turbojpeg::compress_yuv(src, 90).unwrap().to_vec();
        // SOF0: FF C0, length, precision, then height and width.
        let sof = jpeg.windows(2).position(|m| m == [0xFF, 0xC0]).unwrap();
        jpeg[sof + 5..sof + 9].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        let mut dec = JpegDecoder::new().unwrap();
        let err = dec.decode(&jpeg).unwrap_err();
        assert!(matches!(err, DecodeError::Corrupt(_)), "{err:?}");
        assert!(dec.out.data.len() < 1 << 20, "{} bytes", dec.out.data.len());
        assert!(dec.rgb.len() < 1 << 20, "{} bytes", dec.rgb.len());
    }

    /// The bits of `fields`, each a value and its width, as bytes, zeros after the last.
    fn packed(fields: &[(u32, usize)], len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        let mut at = 0;
        for &(value, width) in fields {
            for bit in (0..width).rev() {
                bytes[at / 8] |= ((value >> bit & 1) as u8) << (7 - at % 8);
                at += 1;
            }
        }
        bytes
    }

    /// A key frame whose header claims a picture past `MAX_SIDE` squared is refused before
    /// the decoder allocates it: 18 bytes of VP9 took 12 GiB, and kept them.
    #[test]
    fn a_key_frame_claiming_a_huge_picture_is_refused_before_allocating() {
        // A temporal delimiter, a reduced still picture's sequence header, and its frame.
        let mut av1 = vec![0x12, 0x00, 0x0a, 0x0c];
        let sequence = [(0, 3), (0b11, 2), (31, 5), (15, 4), (15, 4)];
        let size = [(0xffff, 16), (0xffff, 16)];
        av1.extend(packed(
            &[&sequence[..], &size, &[(0, 14), (1, 1)]].concat(),
            12,
        ));
        av1.extend([0x32, 0x40]);
        av1.extend(packed(&[(0, 3), (1, 1)], 64));
        // Frame marker, profile 0, a shown key frame, the sync code, and an 8-bit 4:2:0 picture.
        let vp9 = [
            (0b10, 2),
            (0, 4),
            (1, 1),
            (0, 1),
            (0x49_8342, 24),
            (2, 3),
            (0, 1),
        ];
        let vp9 = packed(&[&vp9[..], &size].concat(), 64);
        // A shown key frame with a first partition of 60 bytes, the start code, and the size.
        let mut vp8 = vec![0x90, 0x07, 0x00, 0x9d, 0x01, 0x2a, 0xff, 0x3f, 0xff, 0x3f];
        vp8.resize(200, 0);
        for (codec, unit, refusal) in [
            (Codec::Av1, av1, "(-34)"),
            (Codec::Vp9, vp9, "65536x65536"),
            (Codec::Vp8, vp8, "16383x16383"),
        ] {
            let err = VideoDecoder::new(codec).unwrap().decode(&unit).unwrap_err();
            assert!(
                matches!(&err, DecodeError::Corrupt(why) if why.contains(refusal)),
                "{}: {err:?}",
                codec.name()
            );
        }
    }

    /// A VP9 profile 2 key frame, 10-bit 4:2:0 at 320x240.
    const VP9_10_BIT_KEY: [u8; 77] = [
        0x92, 0x49, 0x83, 0x42, 0x00, 0x09, 0xf8, 0x07, 0x7b, 0x03, 0x1c, 0x12, 0x0e, 0x0c, 0x2c,
        0x00, 0x00, 0x48, 0x47, 0xa8, 0x3d, 0x8f, 0xc8, 0xc0, 0x0c, 0x30, 0x00, 0x6b, 0x41, 0x13,
        0x20, 0x95, 0xe2, 0x6a, 0x41, 0xdc, 0xb8, 0x00, 0x11, 0x50, 0x1b, 0x55, 0x82, 0x76, 0x20,
        0x4f, 0xd6, 0xa9, 0x82, 0x10, 0xc5, 0xe9, 0x8f, 0xe0, 0xa3, 0xf7, 0xcd, 0x66, 0x00, 0xbc,
        0xd3, 0xeb, 0x11, 0x3a, 0xb5, 0xed, 0x25, 0x7b, 0x25, 0x6d, 0xa9, 0x8e, 0xf7, 0xf7, 0xfa,
        0x2b, 0x10,
    ];

    /// The bits of an H.265 parameter set: fixed-width fields and Exp-Golomb codes.
    #[derive(Default)]
    struct Bits(Vec<bool>);

    impl Bits {
        fn u(mut self, width: u32, value: u64) -> Self {
            self.0
                .extend((0..width).rev().map(|bit| value >> bit & 1 == 1));
            self
        }

        fn ue(self, value: u64) -> Self {
            let width = (value + 1).ilog2();
            self.u(width, 0).u(width + 1, value + 1)
        }

        /// The NAL unit of these bits and `tail`, start code first.
        fn nal(self, kind: u8, tail: &[u8]) -> Vec<u8> {
            let mut bits = self.u(1, 1).0;
            bits.resize(bits.len().next_multiple_of(8), false);
            let payload = bits
                .chunks(8)
                .map(|byte| {
                    byte.iter()
                        .fold(0, |value, &bit| value << 1 | u8::from(bit))
                })
                .chain(tail.iter().copied());
            let mut unit = vec![0, 0, 0, 1, kind << 1, 1];
            let mut zeros = 0;
            for byte in payload {
                if zeros >= 2 && byte <= 3 {
                    unit.push(3);
                    zeros = 0;
                }
                unit.push(byte);
                zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
            unit
        }
    }

    /// An H.265 key frame of 64x64 whose conformance window has these offsets: left, right, top,
    /// and bottom, in chroma samples.
    fn h265_key_frame(window: [u64; 4]) -> Vec<u8> {
        let profile = |bits: Bits| bits.u(8, 1).u(32, 0x6000_0000).u(4, 9).u(44, 0).u(8, 120);
        let vps = profile(
            Bits::default()
                .u(4, 0)
                .u(2, 3)
                .u(9, 0)
                .u(1, 1)
                .u(16, 0xffff),
        );
        let vps = vps.u(1, 1).ue(0).ue(0).ue(0).u(6, 0).ue(0).u(2, 0);
        let sps = profile(Bits::default().u(7, 0).u(1, 1));
        let sps = window
            .iter()
            .fold(sps.ue(0).ue(1).ue(64).ue(64).u(1, 1), |sps, &v| sps.ue(v));
        let sps = sps.ue(0).ue(0).ue(4).u(1, 1).ue(0).ue(0).ue(0);
        let sps = sps.ue(0).ue(1).ue(0).ue(1).ue(0).ue(0);
        let sps = sps.u(4, 0).ue(0).u(5, 0);
        let pps = Bits::default().ue(0).ue(0).u(7, 0).ue(0).ue(0).ue(0);
        let pps = pps.u(3, 0).ue(0).ue(0).u(10, 0).ue(0).u(2, 0);
        let slice = Bits::default().u(2, 0b10).ue(0).ue(2).ue(0);
        [
            vps.nal(32, &[]),
            sps.nal(33, &[]),
            pps.nal(34, &[]),
            slice.nal(19, &[0x55; 64]),
        ]
        .concat()
    }

    /// An H.265 conformance window whose offsets wrap around 32 bits is refused: libde265 1.1.3
    /// hands its planes out 20 samples to the right or 62 rows below where they start, and the
    /// copy reads as far past their end.
    #[test]
    fn an_h265_window_past_the_picture_is_refused() {
        let decode = |window| {
            let mut decoder = VideoDecoder::new(Codec::H265).unwrap();
            let decoded = decoder.decode(&h265_key_frame(window));
            decoded.map(|got| got.then(|| decoder.frame().map(|f| (f.width, f.height))))
        };
        assert_eq!(decode([0; 4]).unwrap(), Some(Some((64, 64))));
        assert_eq!(decode([1, 2, 3, 4]).unwrap(), Some(Some((58, 50))));
        for window in [[10, (1 << 32) - 10, 0, 0], [0, 0, 31, (1 << 32) - 31]] {
            let refused = decode(window);
            assert!(
                matches!(refused, Err(DecodeError::Corrupt(_))),
                "{window:?}: {refused:?}"
            );
        }
    }

    /// A progressive JPEG is refused before its picture is sized or decoded, and the decoder
    /// still decodes the baseline JPEG of the same picture after it.
    #[test]
    fn a_progressive_jpeg_is_refused_before_decoding() {
        let (w, h) = (64usize, 48usize);
        let img = I420Buffer::new(w, h);
        let src = || YuvImage {
            pixels: &img.data[..],
            width: w,
            align: 1,
            height: h,
            subsamp: Subsamp::Sub2x2,
        };
        let mut comp = turbojpeg::Compressor::new().unwrap();
        comp.set_quality(90).unwrap();
        comp.set_progressive(true).unwrap();
        let progressive = comp.compress_yuv_to_vec(src()).unwrap();
        assert!(turbojpeg::read_header(&progressive).unwrap().is_progressive);
        let mut dec = JpegDecoder::new().unwrap();
        let err = dec.decode(&progressive).unwrap_err();
        assert!(matches!(err, DecodeError::Corrupt(_)), "{err:?}");
        assert!(dec.frame().is_none(), "a picture after a refused JPEG");
        assert!(dec.out.data.len() < w * h, "{} bytes", dec.out.data.len());
        comp.set_progressive(false).unwrap();
        let baseline = comp.compress_yuv_to_vec(src()).unwrap();
        assert!(!turbojpeg::read_header(&baseline).unwrap().is_progressive);
        assert!(
            dec.decode(&baseline).unwrap(),
            "the baseline JPEG did not decode"
        );
        let v = dec.frame().unwrap();
        assert_eq!((v.width, v.height), (w, h));
    }

    /// Every inter-coded codec has a decoder, and none holds a picture before decoding one.
    #[test]
    fn a_decoder_constructs_for_every_video_codec() {
        for c in Codec::VIDEO {
            let d = VideoDecoder::new(c).unwrap();
            assert_eq!(d.codec(), c);
            assert!(d.frame().is_none());
            assert_eq!(d.color_tags(), None);
        }
        assert!(VideoDecoder::new(Codec::Jpeg).is_err());
    }

    #[test]
    fn h264_round_trip_through_openh264() {
        use openh264::encoder::Encoder;
        use openh264::formats::YUVBuffer;
        let (w, h) = (64usize, 48usize);
        let mut yuv = vec![0u8; w * h * 3 / 2];
        yuv[..w * h].fill(145);
        yuv[w * h..w * h + w * h / 4].fill(54);
        yuv[w * h + w * h / 4..].fill(34);
        let source = YUVBuffer::from_vec(yuv, w, h);
        let mut enc = Encoder::new().unwrap();
        let mut dec = VideoDecoder::new(Codec::H264).unwrap();
        let mut decoded = 0;
        for _ in 0..6 {
            let bitstream = enc.encode(&source).unwrap().to_vec();
            assert!(!bitstream.is_empty());
            if dec.decode(&bitstream).unwrap() {
                decoded += 1;
                let v = dec.frame().unwrap();
                assert_eq!((v.width, v.height), (w, h));
                assert!(!v.full_range);
                let y = v.y[(h / 2) * v.y_stride + w / 2];
                let u = v.u[(h / 4) * v.uv_stride + w / 4];
                let vv = v.v[(h / 4) * v.uv_stride + w / 4];
                assert!(
                    (i32::from(y) - 145).abs() <= 6
                        && (i32::from(u) - 54).abs() <= 6
                        && (i32::from(vv) - 34).abs() <= 6,
                    "yuv {} {} {}",
                    y,
                    u,
                    vv
                );
            }
        }
        assert!(decoded >= 5, "decoded {} of 6 frames", decoded);
    }

    /// An H.264 stream of `frames` access units at `mbs` macroblocks square, Constrained Baseline
    /// (`profile` 66) or Main (77), its fields in the order of the specification's syntax
    /// tables: an SPS with picture order count type 0 and two reference frames, a CAVLC PPS, an
    /// IDR of I_PCM macroblocks holding `sample`, then P pictures of skipped macroblocks.
    fn h264_skipping_stream(profile: u32, mbs: u32, frames: u32, sample: u8) -> Vec<Vec<u8>> {
        struct Bits(Vec<u8>, usize);
        impl Bits {
            fn u(&mut self, value: u32, count: usize) {
                for shift in (0..count).rev() {
                    if self.1.is_multiple_of(8) {
                        self.0.push(0);
                    }
                    if (value >> shift) & 1 != 0 {
                        *self.0.last_mut().unwrap() |= 0x80 >> (self.1 % 8);
                    }
                    self.1 += 1;
                }
            }
            fn ue(&mut self, value: u32) {
                let coded = value + 1;
                let length = 32 - coded.leading_zeros() as usize;
                self.u(0, length - 1);
                self.u(coded, length);
            }
            fn align(&mut self) {
                while !self.1.is_multiple_of(8) {
                    self.u(0, 1);
                }
            }
            fn nal(mut self, header: u8) -> Vec<u8> {
                self.u(1, 1);
                self.align();
                let mut out = vec![0, 0, 0, 1, header];
                let mut zeros = 0;
                for byte in self.0 {
                    if zeros >= 2 && byte <= 3 {
                        out.push(3);
                        zeros = 0;
                    }
                    zeros = if byte == 0 { zeros + 1 } else { 0 };
                    out.push(byte);
                }
                out
            }
        }
        let mut sps = Bits(Vec::new(), 0);
        sps.u(profile, 8);
        sps.u(if profile == 66 { 0xc0 } else { 0x40 }, 8);
        sps.u(40, 8);
        for value in [0, 0, 0, 0, 2] {
            sps.ue(value);
        }
        sps.u(0, 1);
        sps.ue(mbs - 1);
        sps.ue(mbs - 1);
        sps.u(0b1100, 4);
        let mut pps = Bits(Vec::new(), 0);
        pps.ue(0);
        pps.ue(0);
        pps.u(0, 2);
        for value in [0, 0, 0] {
            pps.ue(value);
        }
        pps.u(0, 3);
        for value in [0, 0, 0] {
            pps.ue(value);
        }
        pps.u(0, 3);
        let mut idr = Bits(Vec::new(), 0);
        for value in [0, 7, 0] {
            idr.ue(value);
        }
        idr.u(0, 4);
        idr.ue(0);
        idr.u(0, 4);
        idr.u(0, 2);
        idr.ue(0);
        for _ in 0..mbs * mbs {
            idr.ue(25);
            idr.align();
            for _ in 0..384 {
                idr.u(u32::from(sample), 8);
            }
        }
        let mut units = vec![[sps.nal(0x67), pps.nal(0x68), idr.nal(0x65)].concat()];
        for n in 1..frames {
            let mut p = Bits(Vec::new(), 0);
            for value in [0, 5, 0] {
                p.ue(value);
            }
            p.u(n % 16, 4);
            p.u(2 * n % 16, 4);
            p.u(0, 3);
            p.ue(0);
            p.ue(mbs * mbs);
            units.push(p.nal(0x41));
        }
        units
    }

    /// A prefix NAL unit naming dependency layer 1, which only a scalable stream carries, leaves
    /// every picture after it decoding, a key frame's included.
    #[test]
    fn h264_scalable_extension_units_never_retarget_the_decoder() {
        let mut units = h264_skipping_stream(66, 2, 12, 0x60);
        units[4].splice(0..0, [0, 0, 0, 1, 0x4e, 0x80, 0x90, 0x07, 0x20]);
        let mut dec = VideoDecoder::new(Codec::H264).unwrap();
        for (n, unit) in units.iter().chain(&units).enumerate() {
            match dec.decode(unit) {
                Ok(true) => {}
                other => panic!("access unit {n}: {other:?}"),
            }
        }
    }

    /// A stream above Baseline whose picture order counts step by two, as Firefox's encoder writes
    /// Main and High: the decoder holds each picture for one between, so every one is flushed
    /// out, and goes on past its pool of buffers.
    #[test]
    fn a_main_profile_h264_stream_gives_every_access_units_picture() {
        let mut dec = VideoDecoder::new(Codec::H264).unwrap();
        for (n, unit) in h264_skipping_stream(77, 2, 40, 0x60).iter().enumerate() {
            match dec.decode(unit) {
                Ok(true) => {}
                other => panic!("access unit {n}: {other:?}"),
            }
        }
    }

    /// Garbage is a corrupt packet, never a decoder to throw away.
    #[test]
    fn a_decoder_rejects_garbage_without_fatal() {
        for c in Codec::VIDEO {
            let mut d = VideoDecoder::new(c).unwrap();
            match d.decode(&[1, 2, 3, 4, 5, 6, 7, 8]) {
                Ok(false) | Err(DecodeError::Corrupt(_)) => {}
                Ok(true) => panic!("{c:?}: garbage decoded to a frame"),
                Err(DecodeError::Fatal(e)) => panic!("{c:?}: fatal: {}", e),
            }
        }
    }

    /// The VP8 color bits are the first two bool-coded fields of a key frame: a header whose
    /// first partition begins with two zero bits reads as BT.601 at limited range.
    /// A VP9 profile 2 key frame, 10-bit 4:2:0 at 320x240, is refused rather than read as 8-bit:
    /// a libvpx built with high bit depth hands it back in 16-bit samples, and one built without
    /// cannot decode it.
    #[test]
    fn a_10_bit_vp9_frame_never_decodes_as_8_bit() {
        let mut d = VideoDecoder::new(Codec::Vp9).unwrap();
        assert!(
            !matches!(d.decode(&VP9_10_BIT_KEY), Ok(true)),
            "a 10-bit picture was handed on as an 8-bit one"
        );
    }

    /// Damaged VP9 key frames take the decoder's frame buffers one by one, and once none is left
    /// it is thrown away rather than kept refusing every whole frame after them.
    #[test]
    fn a_vp9_decoder_out_of_frame_buffers_is_replaced() {
        let mut d = VideoDecoder::new(Codec::Vp9).unwrap();
        let cut = &VP9_10_BIT_KEY[..VP9_10_BIT_KEY.len() / 2];
        let ends: Vec<_> = (0..13).map(|_| d.decode(cut).unwrap_err()).collect();
        assert!(matches!(ends[0], DecodeError::Corrupt(_)), "{ends:?}");
        assert!(matches!(ends[12], DecodeError::Fatal(_)), "{ends:?}");
    }

    #[test]
    fn vp8_color_bits_read_from_the_first_partition() {
        let mut key = vec![0x10, 0, 0, 0x9d, 0x01, 0x2a, 64, 0, 48, 0];
        key.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert_eq!(vp8_color_bits(&key), Some((false, false)));
        key[10] = 0xff;
        key[11] = 0xff;
        assert_eq!(vp8_color_bits(&key), Some((true, true)));
        assert_eq!(
            vp8_color_bits(&[0x11, 0, 0]),
            None,
            "an inter frame carries no header"
        );
    }
}
