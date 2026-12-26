/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the full-frame software sessions share: the planar picture a packed host frame is
//! converted into, at 8 or 10 bits, the picture a capture converts for its session itself
//! ([`HostPlanes`]), the constant quantizer that follows the session quality index, the
//! rate-control settings a live change is compared against, and the frames an encoder has
//! been handed but not yet answered.

use std::collections::VecDeque;

use super::convert::{convert_to_yuv_mt, convert_to_yuv10_mt};
use super::frame_rate::FrameRate;
use super::software::Nv12Planes;
use super::{QP_HYSTERESIS_LIMIT, vbv_bits};
use crate::CaptureSettings;

/// A planar picture, 4:2:0 or 4:4:4, with tightly packed rows: 8-bit samples in `y`, `u`, and
/// `v`, or 10-bit ones in `y16`, `u16`, and `v16`, the planes of the other depth staying empty.
pub struct Planes {
    pub width: usize,
    pub height: usize,
    pub i444: bool,
    pub bit_depth: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub y16: Vec<u16>,
    pub u16: Vec<u16>,
    pub v16: Vec<u16>,
}

impl Planes {
    pub fn new(width: usize, height: usize, i444: bool, bit_depth: u32) -> Self {
        let (cw, ch) = if i444 {
            (width, height)
        } else {
            (width.div_ceil(2), height.div_ceil(2))
        };
        let (narrow, wide) = if bit_depth > 8 { (0, 1) } else { (1, 0) };
        Self {
            width,
            height,
            i444,
            bit_depth,
            y: vec![0; width * height * narrow],
            u: vec![0; cw * ch * narrow],
            v: vec![0; cw * ch * narrow],
            y16: vec![0; width * height * wide],
            u16: vec![0; cw * ch * wide],
            v16: vec![0; cw * ch * wide],
        }
    }

    pub fn chroma_width(&self) -> usize {
        if self.i444 {
            self.width
        } else {
            self.width.div_ceil(2)
        }
    }

    /// The planes as a library reads them, whichever depth they hold.
    pub fn pointers(&mut self) -> [*mut u8; 3] {
        if self.bit_depth > 8 {
            [
                self.y16.as_mut_ptr().cast(),
                self.u16.as_mut_ptr().cast(),
                self.v16.as_mut_ptr().cast(),
            ]
        } else {
            [
                self.y.as_mut_ptr(),
                self.u.as_mut_ptr(),
                self.v.as_mut_ptr(),
            ]
        }
    }

    /// [`Self::pointers`] for a library that only reads the planes, as libvpx reads a picture it
    /// is handed.
    pub fn read_pointers(&self) -> [*const u8; 3] {
        if self.bit_depth > 8 {
            [
                self.y16.as_ptr().cast(),
                self.u16.as_ptr().cast(),
                self.v16.as_ptr().cast(),
            ]
        } else {
            [self.y.as_ptr(), self.u.as_ptr(), self.v.as_ptr()]
        }
    }

    /// Whether `other` is a picture of the same size, sampling, and depth, laid out as these
    /// planes are.
    pub fn same_layout(&self, other: &Planes) -> bool {
        (self.width, self.height, self.i444, self.bit_depth)
            == (other.width, other.height, other.i444, other.bit_depth)
    }

    /// Copy the 8-bit picture into planes a library owns at `strides` (luma, chroma) bytes per
    /// row, where it encodes its own picture from, split into `bands` of rows copied in parallel
    /// on the conversion's pool, as a session's own conversion into them is.
    pub fn copy_into(
        &self,
        y: &mut [u8],
        u: &mut [u8],
        v: &mut [u8],
        strides: (usize, usize),
        bands: usize,
    ) -> Result<(), String> {
        use rayon::prelude::*;
        let (w, cw) = (self.width, self.chroma_width());
        let chroma_rows = |rows: usize| if self.i444 { rows } else { rows.div_ceil(2) };
        let ch = chroma_rows(self.height);
        let fits = |len: usize, stride: usize, width: usize, rows: usize| {
            stride >= width && (rows == 0 || len >= stride * (rows - 1) + width)
        };
        if self.bit_depth > 8
            || !fits(y.len(), strides.0, w, self.height)
            || !fits(u.len(), strides.1, cw, ch)
            || !fits(v.len(), strides.1, cw, ch)
        {
            return Err("planes that cannot take the picture".into());
        }
        let copy = |dst: &mut [u8], src: &[u8], stride: usize, width: usize| {
            for (d, s) in dst.chunks_mut(stride).zip(src.chunks_exact(width)) {
                d[..width].copy_from_slice(s);
            }
        };
        // Bands of even rows, so each starts on a chroma row of its own; the last row of a
        // plane may end short of a whole stride.
        let mut jobs = Vec::new();
        let (mut dst, mut src) = ([y, u, v], [&self.y[..], &self.u[..], &self.v[..]]);
        for h in super::convert::band_heights(self.height, bands) {
            let rows = [h, chroma_rows(h), chroma_rows(h)];
            let mut band: [(&mut [u8], &[u8]); 3] = Default::default();
            for p in 0..3 {
                let (stride, width) = if p == 0 {
                    (strides.0, w)
                } else {
                    (strides.1, cw)
                };
                let d = std::mem::take(&mut dst[p]);
                let (d_band, d_rest) = d.split_at_mut((rows[p] * stride).min(d.len()));
                let (s_band, s_rest) = src[p].split_at(rows[p] * width);
                (dst[p], src[p]) = (d_rest, s_rest);
                band[p] = (d_band, s_band);
            }
            jobs.push(band);
        }
        let copy_band = |band: [(&mut [u8], &[u8]); 3]| {
            for (p, (d, s)) in band.into_iter().enumerate() {
                let (stride, width) = if p == 0 {
                    (strides.0, w)
                } else {
                    (strides.1, cw)
                };
                copy(d, s, stride, width);
            }
        };
        if jobs.len() == 1 {
            jobs.into_iter().for_each(copy_band);
        } else {
            super::convert::on_band_pool(bands, || jobs.into_par_iter().for_each(copy_band));
        }
        Ok(())
    }

    /// The bytes a sample takes.
    pub fn sample_bytes(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    /// The bytes all three planes hold.
    pub fn byte_len(&self) -> usize {
        self.y.len()
            + self.u.len()
            + self.v.len()
            + 2 * (self.y16.len() + self.u16.len() + self.v16.len())
    }

    /// Convert a packed host frame (`stride` bytes per row, R,G,B,A when `rgba`, else B,G,R,A)
    /// into the planes across `threads` bands, with the BT.709 matrix at `full_range`, or BT.601
    /// where `bt601` names a codec whose bitstream can carry no other, which has no 10 bits.
    pub fn convert(
        &mut self,
        pixels: &[u8],
        stride: usize,
        rgba: bool,
        full_range: bool,
        bt601: bool,
        threads: usize,
    ) -> Result<(), String> {
        let cw = self.chroma_width();
        if self.bit_depth > 8 {
            check_host_frame(pixels, stride, self.width, self.height)?;
            convert_to_yuv10_mt(
                pixels,
                stride,
                self.width,
                self.height,
                rgba,
                self.i444,
                full_range,
                &mut self.y16,
                &mut self.u16,
                &mut self.v16,
                (self.width, cw),
                threads,
            );
            return Ok(());
        }
        convert_into(
            pixels,
            stride,
            self.width,
            self.height,
            rgba,
            self.i444,
            full_range,
            bt601,
            threads,
            &mut self.y,
            &mut self.u,
            &mut self.v,
            (self.width, cw),
        )
    }
}

/// The picture a capture converts for its session itself ([`HostPlanes`]), as the session
/// encodes it: an 8-bit 4:2:0 picture at limited range, in the layout and matrix the session's
/// own conversion gives (`X11Pipeline::host_planes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaneLayout {
    /// NV12 laid out as x264 encodes it in place ([`Nv12Planes`]), BT.709.
    Nv12,
    /// Tightly packed planes ([`Planes`]), as libvpx, the software HEVC session, and SVT-AV1
    /// copy them in: BT.601 where `bt601` (VP8, whose bitstream carries no other matrix), else
    /// BT.709.
    I420 { bt601: bool },
}

impl PlaneLayout {
    /// `layout` as one byte, for an atomic the capture reads each frame: 0 for none.
    pub fn code(layout: Option<Self>) -> u8 {
        match layout {
            None => 0,
            Some(Self::Nv12) => 1,
            Some(Self::I420 { bt601: false }) => 2,
            Some(Self::I420 { bt601: true }) => 3,
        }
    }

    /// The layout [`Self::code`] gave `code`.
    pub fn of_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Nv12),
            2 => Some(Self::I420 { bt601: false }),
            3 => Some(Self::I420 { bt601: true }),
            _ => None,
        }
    }
}

/// A frame's picture as its capture converted it, in a [`PlaneLayout`], which the capture
/// brings up to the screen by converting only the rows that changed since the picture last
/// held it.
pub enum HostPlanes {
    Nv12(Nv12Planes),
    I420 { planes: Planes, bt601: bool },
}

impl HostPlanes {
    /// Planes of `layout` for a `width` x `height` picture, both even.
    pub fn new(layout: PlaneLayout, width: usize, height: usize) -> Self {
        match layout {
            PlaneLayout::Nv12 => Self::Nv12(Nv12Planes::new(width, height)),
            PlaneLayout::I420 { bt601 } => Self::I420 {
                planes: Planes::new(width, height, false, 8),
                bt601,
            },
        }
    }

    pub fn layout(&self) -> PlaneLayout {
        match self {
            Self::Nv12(_) => PlaneLayout::Nv12,
            Self::I420 { bt601, .. } => PlaneLayout::I420 { bt601: *bt601 },
        }
    }

    /// The picture's width and height.
    pub fn size(&self) -> (usize, usize) {
        match self {
            Self::Nv12(p) => (p.width, p.height),
            Self::I420 { planes, .. } => (planes.width, planes.height),
        }
    }

    /// The address of the first luma sample, which names the picture to a session that reads
    /// it after its encode returns (`Nv12Planes::id`).
    pub fn id(&self) -> *const u8 {
        match self {
            Self::Nv12(p) => p.id(),
            Self::I420 { planes, .. } => planes.y.as_ptr(),
        }
    }

    pub fn nv12(&self) -> Option<&Nv12Planes> {
        match self {
            Self::Nv12(p) => Some(p),
            Self::I420 { .. } => None,
        }
    }

    pub fn i420(&self) -> Option<&Planes> {
        match self {
            Self::I420 { planes, .. } => Some(planes),
            Self::Nv12(_) => None,
        }
    }

    /// Convert `rows` rows of packed B,G,R,A pixels (`src`, `src_stride` bytes a row, the
    /// picture's left edge at its start) into the picture from row `top` on, across its whole
    /// width, split into `bands` of rows converted in parallel as a session's own conversion
    /// is. A run of rows starting on an even row converts to the samples a conversion of the
    /// whole picture gives there, the conversion being per pair of rows.
    pub fn convert_rows(
        &mut self,
        src: &[u8],
        src_stride: usize,
        top: usize,
        rows: usize,
        bands: usize,
    ) -> Result<(), String> {
        let converted = match self {
            Self::Nv12(planes) => {
                let (ys, uvs) = (planes.stride[0], planes.stride[1]);
                let width = planes.width;
                let (luma, chroma) = planes.planes_mut();
                super::convert::convert_to_nv12_mt(
                    src,
                    src_stride as u32,
                    width,
                    rows,
                    false,
                    &mut luma[top * ys..],
                    &mut chroma[top / 2 * uvs..],
                    (ys, uvs),
                    bands,
                )
            }
            Self::I420 { planes, bt601 } => {
                let (width, cw) = (planes.width, planes.chroma_width());
                convert_to_yuv_mt(
                    src,
                    src_stride as u32,
                    width,
                    rows,
                    false,
                    false,
                    false,
                    *bt601,
                    &mut planes.y[top * width..],
                    &mut planes.u[top / 2 * cw..],
                    &mut planes.v[top / 2 * cw..],
                    (width, cw),
                    bands,
                )
            }
        };
        converted.map_err(|e| format!("rgb-to-yuv conversion failed: {e:?}"))
    }
}

/// A frame a full-frame software session encodes: packed host pixels (`stride` bytes a row,
/// R,G,B,A where `rgba`, else B,G,R,A), which it converts into its own planes, or a picture its
/// capture already converted in the session's [`PlaneLayout`], which it reads where it lies.
#[derive(Clone, Copy)]
pub enum HostFrame<'a> {
    Packed {
        pixels: &'a [u8],
        stride: usize,
        rgba: bool,
    },
    Planes(&'a Planes),
}

/// Convert a packed host frame into planes a library owns, at `strides` (luma, chroma) bytes
/// per row, as `Planes::convert` does into its own.
#[allow(clippy::too_many_arguments)]
pub fn convert_into(
    pixels: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    rgba: bool,
    i444: bool,
    full_range: bool,
    bt601: bool,
    threads: usize,
    y: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    strides: (usize, usize),
) -> Result<(), String> {
    check_host_frame(pixels, stride, width, height)?;
    convert_to_yuv_mt(
        pixels,
        stride as u32,
        width,
        height,
        rgba,
        i444,
        full_range,
        bt601,
        y,
        u,
        v,
        strides,
        threads,
    )
    .map_err(|e| format!("rgb-to-yuv conversion failed: {e:?}"))
}

/// Whether `pixels` holds a `width` x `height` packed picture at `stride` bytes per row.
pub fn check_host_frame(
    pixels: &[u8],
    stride: usize,
    width: usize,
    height: usize,
) -> Result<(), String> {
    let row_bytes = width * 4;
    let needed = if height == 0 {
        0
    } else {
        stride.checked_mul(height - 1).ok_or("stride overflow")? + row_bytes
    };
    if stride < row_bytes || pixels.len() < needed {
        return Err("Input buffer too small".into());
    }
    Ok(())
}

/// The constant quantizer of a session, moved toward the one the quality index selects: a
/// decrease sharpens the picture and applies at once, an increase waits out
/// `QP_HYSTERESIS_LIMIT` consecutive requests so transient motion does not make quality blink.
/// The domain is the codec's own (`Codec::quantizer`).
pub struct Quality {
    pub current: u32,
    counter: u32,
}

impl Quality {
    pub fn new(quantizer: u32) -> Self {
        Self {
            current: quantizer,
            counter: 0,
        }
    }

    /// The quantizer to program now for `target`, once the hysteresis admits the change.
    pub fn update(&mut self, target: u32) -> Option<u32> {
        if target == self.current {
            self.counter = 0;
            return None;
        }
        if target > self.current {
            self.counter += 1;
            if self.counter <= QP_HYSTERESIS_LIMIT {
                return None;
            }
        }
        self.counter = 0;
        self.current = target;
        Some(target)
    }
}

/// The rate-control and frame-rate settings a session was configured with, so a live change
/// re-programs the encoder only when a value it reads actually moved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateSettings {
    pub cbr: bool,
    /// Whether a constant-quality session is capped at a peak of `bitrate_kbps` with a VBV of
    /// `vbv_multiplier` frames (`CaptureSettings::video_vbv_multiplier`), fixed at its open.
    pub capped: bool,
    pub bitrate_kbps: i32,
    pub vbv_multiplier: f64,
    pub keyframe_interval_s: f64,
    pub fps: FrameRate,
    pub min_qp: i32,
    pub max_qp: i32,
}

impl RateSettings {
    pub fn new(settings: &CaptureSettings) -> Self {
        Self {
            cbr: settings.video_cbr_mode,
            capped: !settings.video_cbr_mode && settings.video_vbv_multiplier > 0.0,
            bitrate_kbps: settings.video_bitrate_kbps,
            vbv_multiplier: settings.video_vbv_multiplier,
            keyframe_interval_s: settings.keyframe_interval_s,
            fps: FrameRate::of(settings.target_fps),
            min_qp: settings.video_min_qp,
            max_qp: settings.video_max_qp,
        }
    }

    /// The settings of a session that runs its constant quality uncapped whatever a caller asks,
    /// whose bitrate then moves nothing.
    pub fn uncapped(self) -> Self {
        Self {
            capped: false,
            ..self
        }
    }

    /// The settings as they stand now, if a rate or frame-rate value the encoder was programmed
    /// with changed: a bitrate or VBV multiplier in CBR and in a capped CRF, the frame rate in
    /// any mode.
    pub fn changed(&self, settings: &CaptureSettings) -> Option<Self> {
        let next = Self {
            cbr: self.cbr,
            capped: self.capped,
            min_qp: self.min_qp,
            max_qp: self.max_qp,
            ..Self::new(settings)
        };
        let rate_moved = (self.cbr || self.capped)
            && (next.bitrate_kbps != self.bitrate_kbps
                || next.vbv_multiplier != self.vbv_multiplier);
        (rate_moved || next.fps != self.fps).then_some(next)
    }

    /// The constant-rate target in bits per second.
    pub fn bps(&self) -> u64 {
        (self.bitrate_kbps.max(0) as u64) * 1000
    }

    /// The VBV buffer, in bits, the constant-rate target is held to.
    pub fn vbv(&self) -> u32 {
        vbv_bits(
            self.bps().min(u64::from(u32::MAX)) as u32,
            self.fps.fps(),
            self.keyframe_interval_s,
            self.vbv_multiplier,
        )
    }
}

/// A leaky bucket of a capped constant quality's peak (`RateSettings::capped`), its buffer the
/// session's VBV, for an encoder whose constant quality takes no cap of its own: the session
/// codes as an uncapped one while the bucket holds what it codes, binds to the peak through its
/// constant rate, never finer than its quality, from the frame that overflows the bucket, and
/// lets go once `RELEASE_FRAMES` frames in a row come out at that quality with the bucket back
/// within its buffer, which says the content fits under the peak again: a rate control that
/// takes the peak with its buffer full codes at the quality for a while whatever the content.
/// The frame that overflows has already gone out: the cap holds the frames after it.
#[derive(Clone, Copy, Debug)]
pub struct PeakBucket {
    pub bps: u32,
    pub vbv: u32,
    fps: f64,
    /// The bits the bucket holds.
    fill: f64,
    pub binding: bool,
    /// Frames in a row the constant rate coded at the quality while binding.
    at_floor: u32,
}

impl PeakBucket {
    pub const RELEASE_FRAMES: u32 = 30;

    pub fn new(bps: u32, vbv: u32, fps: f64) -> Self {
        Self {
            bps,
            vbv,
            fps: fps.max(1.0),
            fill: 0.0,
            binding: false,
            at_floor: 0,
        }
    }

    /// Frames in a row the constant rate has coded at the quality while binding.
    #[cfg(test)]
    pub fn floor_run(&self) -> u32 {
        self.at_floor
    }

    /// Take a live peak, buffer, and frame rate.
    pub fn follow(&mut self, bps: u32, vbv: u32, fps: f64) {
        self.bps = bps;
        self.vbv = vbv;
        self.fps = fps.max(1.0);
    }

    /// Fold in a frame of `bits`, `at_floor` saying whether the rate control coded it at the
    /// session's quality (`None` for a held frame, whose quantizer is not the rate control's):
    /// `Some(true)` to bind the session to the peak, `Some(false)` to release it.
    pub fn note(&mut self, bits: f64, at_floor: Option<bool>) -> Option<bool> {
        self.fill = (self.fill - f64::from(self.bps) / self.fps).max(0.0) + bits;
        if !self.binding {
            self.binding = self.fill > f64::from(self.vbv);
            self.at_floor = 0;
            return self.binding.then_some(true);
        }
        match at_floor {
            Some(true) => self.at_floor += 1,
            Some(false) => self.at_floor = 0,
            None => {}
        }
        if self.at_floor < Self::RELEASE_FRAMES || self.fill > f64::from(self.vbv) {
            return None;
        }
        self.binding = false;
        Some(false)
    }
}

/// The peak of a capped constant quality held beside an encoder that codes its constant quality
/// per frame and has no rate control to bind to it (x264, SVT-AV1), where `PeakBucket` switches
/// one that does. A leaky bucket of the peak, its buffer the session's VBV, takes each frame: from
/// a frame that overflows it the quality index stands `offset` steps above the session's, aimed
/// after each frame at bringing the bucket back to half full in `DRAIN_FRAMES` frames (a size
/// halving every six steps) and lowered at most `RELEASE_STEP` a frame, so a session that never
/// overflows it codes as an uncapped one.
#[derive(Clone, Copy, Debug)]
pub struct PeakOffset {
    /// Bits a frame drains from the bucket, and the bucket's buffer.
    per_frame: f64,
    buffer: f64,
    pub(crate) fill: f64,
    /// Quality index steps above the session's own.
    pub(crate) offset: f64,
}

impl PeakOffset {
    const DRAIN_FRAMES: f64 = 8.0;
    const RELEASE_STEP: f64 = 2.0;

    pub fn new(bitrate_kbps: i32, vbv_kbit: i32, fps: f64) -> Self {
        let mut peak = PeakOffset {
            per_frame: 0.0,
            buffer: 0.0,
            fill: 0.0,
            offset: 0.0,
        };
        peak.follow(bitrate_kbps, vbv_kbit, fps);
        peak
    }

    /// Take a live peak and buffer.
    pub fn follow(&mut self, bitrate_kbps: i32, vbv_kbit: i32, fps: f64) {
        self.per_frame = f64::from(bitrate_kbps.max(1)) * 1000.0 / fps.max(1.0);
        self.buffer = f64::from(vbv_kbit.max(1)) * 1000.0;
    }

    /// Fold in a frame of `bits` and return the offset the next frame takes. A key frame, or a
    /// frame held at a quantizer of its own (`steers` false), fills the bucket but says nothing
    /// of what the session's own frames come to.
    pub fn note(&mut self, bits: f64, steers: bool, max_offset: f64) -> f64 {
        self.fill = (self.fill - self.per_frame).max(0.0) + bits;
        if !steers || (self.offset <= 0.0 && self.fill <= self.buffer) {
            return self.offset;
        }
        let target = (self.per_frame + (self.buffer / 2.0 - self.fill) / Self::DRAIN_FRAMES)
            .max(self.per_frame / 4.0);
        let step = 6.0 * (bits.max(1.0) / target).log2();
        self.offset = (self.offset + step.max(-Self::RELEASE_STEP)).clamp(0.0, max_offset.max(0.0));
        self.offset
    }

    /// The bits the next frame has before the bucket overflows.
    pub fn room(&self) -> f64 {
        self.buffer - (self.fill - self.per_frame).max(0.0)
    }
}

/// The frames handed to an encoder and not yet answered, by the timestamp each was submitted
/// with, so a packet names the frame it encodes rather than the one submitted alongside it.
/// An encoder that pipelines answers a frame several later, and one that drops a frame never
/// answers it at all, so taking a timestamp discards every submission it passed over.
#[derive(Default)]
pub struct Pending(VecDeque<(u64, u16)>);

impl Pending {
    /// Record that the frame with wire id `frame_id` went in at `pts`.
    pub fn push(&mut self, pts: u64, frame_id: u16) {
        self.0.push_back((pts, frame_id));
    }

    /// Drop the last submission, for a frame the encoder refused outright.
    pub fn undo(&mut self) {
        self.0.pop_back();
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The wire id submitted at `pts`, dropping it and everything older; `None` where no
    /// submission still held carries that timestamp.
    pub fn take(&mut self, pts: u64) -> Option<u16> {
        let at = self.0.iter().position(|&(p, _)| p == pts)?;
        let id = self.0[at].1;
        self.0.drain(..=at);
        Some(id)
    }
}

/// The encode threads a software session spreads across, between one and `most`: one less than
/// the host's cores, or one alone where `cpu_encode_threading` is off. The conversion ahead of
/// the encoder runs on as many.
fn threads_up_to(settings: &CaptureSettings, most: usize) -> i32 {
    if !settings.cpu_encode_threading {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .saturating_sub(1)
        .clamp(1, most) as i32
}

/// The encode threads a full-frame H.265, VP8, VP9, or AV1 software session spreads across
/// (`threads_up_to` eight): x265's and kvazaar's wavefront, libvpx's token partitions and
/// rows, and SVT-AV1's logical processors.
pub fn encode_threads(settings: &CaptureSettings) -> i32 {
    threads_up_to(settings, 8)
}

/// The most encode threads a full-frame H.264 software session spreads a `width` x `height`
/// picture across. x264 codes a slice on each, and each one more costs bytes and CPU: four hold
/// 60 fps on a desktop's cores up to 4K in 4:2:0. On a larger picture eight take 13 to 31% off
/// x264's time on a server's 38 cores, and seven 4 to 12% on a laptop's eight, for 1% more bytes.
/// The line is 4:2:0 at 4096x2304, the largest picture of H.264's level 5.2, counted in samples,
/// luma and chroma. OpenH264 takes four, more than which would buy nothing over its four slices.
fn h264_most_threads(fullcolor: bool, width: i32, height: i32) -> usize {
    const FOUR_THREAD_SAMPLES: i64 = 4096 * 2304 * 3 / 2;
    let luma = i64::from(width) * i64::from(height);
    let samples = if fullcolor { luma * 3 } else { luma * 3 / 2 };
    if cfg!(feature = "gpl") && samples > FOUR_THREAD_SAMPLES {
        8
    } else {
        4
    }
}

/// The encode threads a full-frame H.264 software session spreads a `width` x `height` picture
/// across (`threads_up_to` `h264_most_threads`).
pub fn h264_fullframe_threads(settings: &CaptureSettings, width: i32, height: i32) -> i32 {
    let most = h264_most_threads(settings.video_fullcolor, width, height);
    threads_up_to(settings, most)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every software session's thread count follows `cpu_encode_threading`: one thread with it
    /// off, and with it on one less than the cores within the session's ceiling, one at least.
    #[test]
    fn cpu_encode_threading_off_leaves_every_session_one_thread() {
        let off = CaptureSettings {
            cpu_encode_threading: false,
            ..Default::default()
        };
        assert_eq!(encode_threads(&off), 1);
        assert_eq!(h264_fullframe_threads(&off, 5120, 2880), 1);
        let on = CaptureSettings::default();
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert_eq!(
            encode_threads(&on),
            cores.saturating_sub(1).clamp(1, 8) as i32
        );
        assert_eq!(
            h264_fullframe_threads(&on, 1920, 1080),
            cores.saturating_sub(1).clamp(1, 4) as i32
        );
    }

    /// x264 takes up to four threads for a picture of 4K in 4:2:0 or fewer samples and up to eight
    /// for a larger one, on its side as well; OpenH264 up to four for any.
    #[test]
    fn a_large_picture_takes_up_to_eight_x264_threads() {
        let large = if cfg!(feature = "gpl") { 8 } else { 4 };
        for (fullcolor, width, height, most) in [
            (true, 2560, 1440, 4),
            (false, 3840, 2160, 4),
            (false, 4096, 2304, 4),
            (true, 3840, 2160, large),
            (true, 2160, 3840, large),
            (false, 5120, 2880, large),
        ] {
            assert_eq!(
                h264_most_threads(fullcolor, width, height),
                most,
                "{width}x{height}, 4:4:4 {fullcolor}"
            );
        }
    }

    #[test]
    fn a_quality_increase_applies_at_once_and_a_drop_waits() {
        let mut q = Quality::new(30);
        assert_eq!(q.update(30), None);
        assert_eq!(q.update(20), Some(20), "a lower quantizer applies at once");
        for _ in 0..QP_HYSTERESIS_LIMIT {
            assert_eq!(q.update(40), None);
        }
        assert_eq!(
            q.update(40),
            Some(40),
            "a higher one waits out the hysteresis"
        );
        assert_eq!(q.update(45), None);
        assert_eq!(
            q.update(40),
            None,
            "a request back at the current value resets the count"
        );
        assert_eq!(q.current, 40);
    }

    #[test]
    fn a_rate_change_is_noticed_only_where_the_encoder_reads_it() {
        let mut settings = CaptureSettings {
            target_fps: 30.0,
            video_bitrate_kbps: 4000,
            ..Default::default()
        };
        let rate = RateSettings::new(&settings);
        assert_eq!(rate.changed(&settings), None);
        settings.video_bitrate_kbps = 8000;
        assert_eq!(
            rate.changed(&settings),
            None,
            "a bitrate moves nothing in constant-quality mode"
        );
        settings.target_fps = 60.0;
        assert_eq!(
            rate.changed(&settings).map(|r| r.fps),
            Some(FrameRate { num: 60, den: 1 })
        );
        let ntsc = RateSettings::new(&CaptureSettings {
            target_fps: 60000.0 / 1001.0,
            ..settings.clone()
        });
        assert_eq!(
            ntsc.fps,
            FrameRate {
                num: 60000,
                den: 1001
            }
        );
        assert!(
            ntsc.changed(&settings).is_some(),
            "60 fps moves a session at 59.94"
        );
        settings.video_cbr_mode = true;
        let cbr = RateSettings::new(&settings);
        settings.video_bitrate_kbps = 9000;
        assert_eq!(cbr.changed(&settings).map(|r| r.bitrate_kbps), Some(9000));
        assert_eq!(cbr.bps(), 8_000_000);
        assert!(!cbr.capped);
    }

    /// A capped constant-quality session reads its peak as a constant rate reads its target; a
    /// session that cannot cap reads neither.
    #[test]
    fn a_capped_crf_session_notices_its_peak_move() {
        let mut settings = CaptureSettings {
            target_fps: 60.0,
            video_bitrate_kbps: 4000,
            video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
            ..Default::default()
        };
        let capped = RateSettings::new(&settings);
        assert!(capped.capped && !capped.cbr);
        let uncapped = capped.uncapped();
        settings.video_bitrate_kbps = 2000;
        assert_eq!(
            capped
                .changed(&settings)
                .map(|r| (r.bitrate_kbps, r.capped)),
            Some((2000, true))
        );
        assert_eq!(uncapped.changed(&settings), None);
        assert!(
            !RateSettings::new(&CaptureSettings {
                video_vbv_multiplier: 0.0,
                ..settings
            })
            .capped,
            "no buffer leaves the rate factor uncapped"
        );
    }

    /// A packet names the frame it encodes however deep the encoder pipelines, the frames it
    /// passed over go with it, and a timestamp never submitted names nothing.
    #[test]
    fn a_packet_names_the_frame_it_encodes() {
        let mut pending = Pending::default();
        assert!(pending.is_empty());
        for (pts, id) in [(0u64, 7u16), (1, 8), (2, 9)] {
            pending.push(pts, id);
        }
        assert_eq!(pending.take(99), None, "a timestamp never submitted");
        assert_eq!(
            pending.take(1),
            Some(8),
            "the encoder answered two frames in"
        );
        assert_eq!(
            pending.take(0),
            None,
            "the frame it passed over went with it"
        );
        assert_eq!(pending.take(2), Some(9));
        assert!(pending.is_empty());
        pending.push(3, 10);
        pending.undo();
        assert_eq!(pending.take(3), None, "a refused frame was never submitted");
    }

    #[test]
    fn a_frame_shorter_than_its_stride_says_so() {
        assert!(check_host_frame(&[0; 16 * 4 * 4], 64, 16, 4).is_ok());
        assert!(check_host_frame(&[0; 16 * 4 * 4 - 1], 64, 16, 4).is_err());
        assert!(
            check_host_frame(&[0; 16 * 4 * 4], 60, 16, 4).is_err(),
            "a stride shorter than a row"
        );
        let mut planes = Planes::new(4, 2, false, 8);
        assert_eq!((planes.u.len(), planes.chroma_width()), (2, 2));
        assert!(
            planes
                .convert(&[0; 4 * 4 * 2], 16, false, false, false, 1)
                .is_ok()
        );
        assert!(
            Planes::new(4, 2, true, 8)
                .convert(&[0; 4 * 4], 16, false, true, false, 1)
                .is_err()
        );
    }
}
