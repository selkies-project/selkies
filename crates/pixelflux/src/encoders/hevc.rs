/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Software HEVC: x265 with the `gpl` feature, kvazaar without it, each at the fastest setting
//! its library offers in real time (ultrafast, wavefront threads, no lookahead, no reordering)
//! with the parameter sets repeated on every key frame. x265 carries 4:4:4 at full range like
//! x264; kvazaar encodes 4:2:0. Neither library lets a session steer what a frame predicts
//! from, so the session names no reference and refuses an invalidation, and the caller codes
//! a key frame instead.
//!
//! With the patches under `patches/x265`, x265 encodes a picture laid out as its own frame where
//! it lies (`x265_param_input_layout`, `copy-pic=0`), two pictures converted into in turn since
//! it reads one through the encode it is passed to; the blocks the ledger marks still and clean
//! reach it as its constant-block map (`constant_blocks`, `x265_picture.constantBlocks`), coded
//! as skips without analysis and keeping their lowres intra estimates; and its per-block
//! quantizer offsets apply without adaptive quantization's variance pass (`qp-offsets`). A
//! still 1080p screen took 2.8 ms a frame on eight threads where it took 5.7, and 2560x1600
//! 4.6 where it took 10.8. An x265 a distribution packages copies each picture from plain
//! planes, analyses every block, and weighs the offsets against adaptive quantization. kvazaar
//! converts into the picture it allocates and encodes from.
//!
//! An 8-bit 4:2:0 session takes the planes a capture converts itself (`host_planes`: the shared
//! framebuffer's drawn rows, `FramebufferGrab::convert`) where it would convert a packed frame:
//! they are copied into the picture the library encodes, x265's own layout or kvazaar's, which
//! keeps x265's reading across encodes to the session's two pictures, and the capture's surface
//! goes back to its pool once the encode returns.
//!
//! x265 4.4 with the patches takes a constant rate's new bitrate or VBV, and a constant
//! quality's coarser rate factor, with the next frame (`x265_encoder_reconfig`), only within
//! the level and tier the stream declares: where a move changes either it keeps the old values,
//! reporting success ("Cannot reconfigure rate-control"), and the session re-opens the encoder
//! once the frame after shows it. A finer rate factor, a new frame rate, and any change on an
//! x265 without the patches or on kvazaar re-open it too, its first frame a key frame.
//!
//! The constant quality runs uncapped where a caller asks for a capped one
//! (`RateSettings::capped`): a capped CRF (a VBV at the peak) whose peak is cut from the High
//! tier's range into the Main one would cost a key frame, as a capped session at a pinned
//! level's Main tier would cost the picture uncapped content takes past that tier's rate.
//! kvazaar's rate control targets a rate and has no capped quality.

use std::ffi::CString;

use super::codec::{Codec, VIDEO_HEADER_LEN, h265_frame_type, push_video_header};
use super::reference::Reference;
use super::session::{
    HostFrame, Pending, PlaneLayout, Planes, Quality, RateSettings, encode_threads,
};
use crate::CaptureSettings;

/// One software HEVC session for one capture.
pub struct HevcEncoder {
    backend: Backend,
    planes: Planes,
    threads: i32,
    quality: Quality,
    rate: RateSettings,
    omit_headers: bool,
    /// Whether the next frame is the first after an open, which the encoder codes as a key
    /// frame on its own.
    fresh: bool,
    /// Whether the rate or quality changed since the encoder last took one, which it takes with
    /// the next frame where the library retunes a running encoder (`Backend::retune`).
    retune: bool,
    next_pts: u64,
    pending: Pending,
    /// The quantizer the next frame is held at whatever the rate control (`hold_quantizer`).
    held: Option<u32>,
    /// The blocks the next frame of the rate control's refines (`refine_blocks`), and the
    /// quantizer offset of each 16x16 block of every frame, 0 where it refines nothing.
    refinement: Option<crate::ledger::Refinement>,
    offsets: Vec<f32>,
    /// Whether `offsets` holds non-zero entries from a refined frame and must be cleared before
    /// the next unrefined frame.
    offsets_dirty: bool,
    /// The 16x16 blocks of the next frame that held still and are clean, one byte each in
    /// raster order, nonzero where constant (`constant_blocks`); empty where none is.
    constant: Vec<u8>,
    /// The quantizer the rate control last coded a frame at, held frames aside.
    last_quality: Option<u32>,
    /// The bytes of that frame.
    last_bytes: Option<usize>,
}

unsafe impl Send for HevcEncoder {}

/// `HevcEncoder::reach_finer`: the predicted frames of either library at a quantizer leave the
/// motion's coarse blocks as they are. x265's (4.2) cleanup of 1080p text ended at 45.0-46.3 dB
/// at the paint-over quantizer and at 49.7-52.4 six steps finer at 1 and 2 Mbit/s, where its key
/// frame at the paint-over quantizer decodes at 50.0, on a fifth to three fifths more bytes over
/// a few seconds more (twelve came to 50.4-55.9 over up to 29 s); kvazaar's at 8 fps 0.5 and 1
/// Mbit/s at 44.4-45.0 against 47.4-47.9, its rate control settling about the paint-over
/// quantizer at 2 Mbit/s whatever the cleanup asks (44.8-46.8 dB either way).
const HEVC_REACH_FINER: u32 = 6;

/// Whether the build's software HEVC encoder codes 10 bits: x265 where it was built with its
/// 10-bit encoder linked in.
pub fn ten_bit() -> bool {
    Backend::ten_bit()
}

/// Whether the build's software HEVC encoder takes a new rate or quality while it runs.
#[cfg(test)]
pub(crate) const RETUNES: bool = Backend::RETUNES;

/// What a backend answered for one submitted picture, with the quantizer it was coded at.
struct Coded {
    bytes: Vec<u8>,
    pts: u64,
    qp: u32,
    /// The bytes the rate control spent on the frame, the filler it pads a constant rate with
    /// included, which `bytes` leaves out.
    spent: usize,
}

impl HevcEncoder {
    /// Open a session on host frames; `rgba` names the byte order they arrive in.
    pub fn new(settings: &CaptureSettings, rgba: bool) -> Result<Self, String> {
        let _ = rgba;
        let fullcolor = settings.video_fullcolor && Backend::FULLCOLOR;
        let bit_depth = if settings.video_bit_depth >= 10 && Backend::ten_bit() {
            10
        } else {
            8
        };
        let threads = encode_threads(settings);
        let rate = RateSettings::new(settings).uncapped();
        let quality = Quality::new(Codec::H265.quantizer(settings.video_crf));
        let width = settings.width.max(1) as usize;
        let height = settings.height.max(1) as usize;
        let backend = Backend::open(
            width,
            height,
            threads,
            fullcolor,
            bit_depth,
            rate,
            quality.current,
        )?;
        Ok(Self {
            backend,
            planes: Planes::new(width, height, fullcolor, bit_depth),
            threads,
            quality,
            rate,
            omit_headers: settings.omit_stripe_headers,
            fresh: true,
            retune: false,
            next_pts: 0,
            pending: Pending::default(),
            held: None,
            refinement: None,
            offsets: vec![0.0; width.div_ceil(16) * height.div_ceil(16)],
            offsets_dirty: false,
            constant: Vec::new(),
            last_quality: None,
            last_bytes: None,
        })
    }

    pub fn codec(&self) -> Codec {
        Codec::H265
    }

    /// The library behind the session, as the logs name it.
    pub fn library(&self) -> &'static str {
        Backend::LIBRARY
    }

    pub fn is_fullcolor(&self) -> bool {
        self.planes.i444
    }

    /// The bits per sample the session codes.
    pub fn bit_depth(&self) -> u32 {
        self.planes.bit_depth
    }

    /// The software 4:4:4 of x264's kind signals full range.
    pub fn is_full_range(&self) -> bool {
        self.planes.i444
    }

    pub fn last_reference(&self) -> Reference {
        Reference::Untracked
    }

    /// Whether `hold_quantizer` holds a frame at its quantizer: x265 at a constant rate factor,
    /// kvazaar never. At a constant rate x265's rate control moves a forced quantizer back to
    /// what its buffer affords (a key frame held at 18 came out 23.2 kB at 26.6 dB at 8 Mbit/s
    /// 1080p), and a fresh session whose buffer is the key frame's budget plans it from a
    /// fraction of that buffer (102.5 kB at 34 dB where the budget was 250 kB and the picture
    /// before it 53.9 dB), so a constant-rate session holds none.
    pub fn holds_quantizer(&self) -> bool {
        Backend::HOLDS_QUANTIZER && !self.rate.cbr
    }

    /// The quantizer steps finer than the paint-over one at which a constant rate's frames come
    /// to the paint-over quality (`FrameEncoder::reach_finer`): `HEVC_REACH_FINER`.
    pub fn reach_finer(&self) -> u32 {
        if self.rate.cbr { HEVC_REACH_FINER } else { 0 }
    }

    /// Whether the session refines blocks of a frame of its rate control's (`refine_blocks`):
    /// x265, through its per-block quantizer offsets, and kvazaar, through its map of a delta a
    /// 64x64 tree block, the finest of the blocks it holds.
    pub fn refines(&self) -> bool {
        Backend::REFINES
    }

    /// Quality index steps finer than the paint-over one a refined block is coded at
    /// (`FrameEncoder::refines`): the library's (`Backend::REFINE_FINER`).
    pub fn refine_finer(&self) -> u32 {
        Backend::REFINE_FINER
    }

    /// Code the blocks `refinement` names in the next frame of the rate control's at its target
    /// quality (`ledger`): each 16x16 block it refines at the quantizer steps from the rate
    /// control's last to the target, off the frame's own.
    pub fn refine_blocks(&mut self, refinement: &crate::ledger::Refinement) {
        self.refinement = self.refines().then(|| refinement.clone());
    }

    /// Mark the blocks of the next frame, in raster order, that held still and are clean
    /// (`BlockLedger::constant`), which x265 codes as skips without analysis
    /// (`x265_picture.constantBlocks`) on a frame of its rate control's; kvazaar takes no such
    /// map. An empty slice marks none.
    pub fn constant_blocks(&mut self, constant: &[bool]) {
        let blocks = self.planes.width.div_ceil(16) * self.planes.height.div_ceil(16);
        self.constant.clear();
        if Backend::CONSTANT_BLOCKS && constant.len() == blocks && constant.contains(&true) {
            self.constant.extend(constant.iter().map(|&c| u8::from(c)));
        }
    }

    /// The quality index (HEVC's quantizer) the rate control last coded a frame at, held frames
    /// aside.
    pub fn last_quality(&self) -> Option<u32> {
        self.last_quality
    }

    /// The bytes the rate control spent on its last frame, held frames aside: its filler counted,
    /// as the rate control counts it, though the frame goes without it (`Coded::spent`).
    pub fn last_size(&self) -> Option<usize> {
        self.last_bytes
    }

    /// The library keeps its reference lists to itself: refused, so the caller codes a key frame.
    pub fn invalidate_reference(&mut self, _frame_id: u16) -> bool {
        false
    }

    /// Open a fresh encoder with the live settings, whose first frame is a key frame.
    fn reopen(&mut self) -> Result<(), String> {
        self.backend = Backend::open(
            self.planes.width,
            self.planes.height,
            self.threads,
            self.planes.i444,
            self.planes.bit_depth,
            self.rate,
            self.quality.current,
        )?;
        self.fresh = true;
        self.retune = false;
        Ok(())
    }

    /// Encode the next frame at the quantizer the quality index `crf` selects, leaving the
    /// session's own quality for the frame after: the cleanup of a still screen, at a constant
    /// rate factor, where x265 takes it as the frame's forced quantizer. A constant-rate session
    /// codes the frame under its rate control (`holds_quantizer`). kvazaar takes no quantizer
    /// but the one it opens at, and a re-open for the frame would need another to come back,
    /// each a key frame, so it codes the frame at its own.
    pub fn hold_quantizer(&mut self, crf: u32) {
        if !self.rate.cbr {
            self.held = Some(Codec::H265.quantizer(crf as i32));
        }
    }

    /// Apply a rate or frame-rate change: a new bitrate or VBV with the next frame where the
    /// library retunes a running encoder (`Backend::RETUNES`), a new frame rate by re-opening it.
    pub fn reconfigure_rate(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        let Some(rate) = self.rate.changed(settings) else {
            return Ok(());
        };
        let live = Backend::RETUNES && rate.fps == self.rate.fps;
        self.rate = rate;
        if live {
            self.retune = true;
            Ok(())
        } else {
            self.reopen()
        }
    }

    /// Encode one packed host frame at the quality index `crf`, as a key frame when `force_idr`.
    pub fn encode_host(
        &mut self,
        pixels: &[u8],
        stride: usize,
        rgba: bool,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let frame = HostFrame::Packed {
            pixels,
            stride,
            rgba,
        };
        self.encode(frame, frame_number, crf, force_idr)
    }

    /// The picture a capture may convert for this session itself ([`Self::encode_planes`]):
    /// the session's 8-bit 4:2:0 planes at BT.709, as its own conversion gives, where its sides
    /// are even, as the capture converts pairs of rows.
    pub fn host_planes(&self) -> Option<PlaneLayout> {
        let p = &self.planes;
        (!p.i444 && p.bit_depth == 8 && p.width.is_multiple_of(2) && p.height.is_multiple_of(2))
            .then_some(PlaneLayout::I420 { bt601: false })
    }

    /// [`Self::encode_host`] for a frame its capture converted in [`Self::host_planes`]'
    /// layout: the planes are copied into the picture the library encodes, where the session
    /// converts a packed frame, so they are free again once this returns.
    pub fn encode_planes(
        &mut self,
        planes: &Planes,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        self.encode(HostFrame::Planes(planes), frame_number, crf, force_idr)
    }

    fn encode(
        &mut self,
        frame: HostFrame<'_>,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        if !self.backend.settled() {
            self.reopen()?;
        }
        let was = self.quality.current;
        if !self.rate.cbr
            && let Some(q) = self.quality.update(Codec::H265.quantizer(crf as i32))
        {
            // A finer rate factor re-opens: the key frame it costs brings the still blocks,
            // which the frames after it would skip, to the new quality at once.
            if Backend::RETUNES && q > was {
                self.retune = true;
            } else {
                self.reopen()?;
            }
        }
        let held = self.held.take();
        if force_idr && !self.fresh && !Backend::KEY_ON_REQUEST {
            self.reopen()?;
        }
        if std::mem::take(&mut self.retune)
            && (self.fresh || !self.backend.retune(self.rate, self.quality.current))
        {
            self.reopen()?;
        }
        let key = force_idr || self.fresh;
        let full_range = self.is_full_range();
        let pts = self.next_pts;
        let refinement = self.refinement.take().filter(|_| held.is_none() && !key);
        let cols = self.planes.width.div_ceil(16);
        let rows = self.planes.height.div_ceil(16);
        if let Some(refinement) = refinement {
            let q = |index: i32| Codec::H265.quantizer(index) as f32;
            let offset = (q(refinement.target) - q(refinement.from)).min(0.0);
            self.offsets.resize(rows * cols, 0.0);
            for row in 0..rows {
                let row_base = row * cols;
                for col in 0..cols {
                    self.offsets[row_base + col] = if refinement.plan.refines(col, row) {
                        offset
                    } else {
                        0.0
                    };
                }
            }
            self.offsets_dirty = true;
        } else if self.offsets_dirty {
            self.offsets.fill(0.0);
            self.offsets_dirty = false;
        }
        let constant = (!key && held.is_none() && !self.constant.is_empty())
            .then_some(self.constant.as_mut_slice());
        let coded = self.backend.encode(
            &mut self.planes,
            frame,
            full_range,
            self.threads as usize,
            pts,
            key,
            held,
            Some(self.offsets.as_mut_slice()),
            constant,
        );
        self.constant.clear();
        let coded = coded?;
        self.next_pts += 1;
        self.fresh = false;
        self.pending.push(pts, frame_number as u16);
        let Some(coded) = coded else {
            return Ok(Vec::new());
        };
        if held.is_none() {
            self.last_quality = Some(coded.qp);
            self.last_bytes = Some(coded.spent);
        }
        let id = self.pending.take(coded.pts).unwrap_or(frame_number as u16);
        let mut output = Vec::with_capacity(VIDEO_HEADER_LEN + coded.bytes.len());
        if !self.omit_headers {
            push_video_header(
                &mut output,
                Codec::H265,
                h265_frame_type(&coded.bytes),
                id,
                0,
                self.planes.width as u16,
                self.planes.height as u16,
                Reference::Untracked,
            );
        }
        output.extend_from_slice(&coded.bytes);
        Ok(output)
    }
}

/// The CBR quantizer bounds in HEVC's domain, zero where the settings name none.
fn qp_bounds(rate: RateSettings) -> (u32, u32) {
    (
        Codec::H265.quantizer_bound(rate.min_qp),
        Codec::H265.quantizer_bound(rate.max_qp),
    )
}

#[cfg(not(feature = "gpl"))]
use kvazaar::Backend;
#[cfg(feature = "gpl")]
use x265::Backend;

#[cfg(feature = "gpl")]
mod x265 {
    //! x265 through its versioned API table, configured by name so the session reads no field
    //! of a parameter structure that moves between releases.
    use std::ffi::c_int;
    use std::ptr;

    use codec_sys::x265::*;

    use crate::encoders::convert::{samples_mut, word_bytes_mut};

    use super::super::sps::SRGB_TRANSFER;
    use super::*;

    /// HEVC's filler data NAL unit type (FD_NUT).
    const FILLER_NAL: u32 = 38;

    /// How a session lays out a source picture: the layout a patched x265 names
    /// (`x265_param_input_layout`), which it encodes in place, or plain planes an unpatched one
    /// copies from. Per plane, the bytes per row, the offset of the first pixel, and the buffer's
    /// size; and the alignment every buffer takes.
    #[derive(Clone, Copy, Default)]
    struct InputLayout {
        stride: [c_int; 3],
        offset: [c_int; 3],
        size: [c_int; 3],
        align: c_int,
    }

    impl InputLayout {
        /// Plain planes of a `width` x `height` picture, each row starting 64-byte aligned.
        #[cfg(not(x265_input_layout))]
        fn plain(width: usize, height: usize, i444: bool, bit_depth: u32) -> Self {
            let bytes = if bit_depth > 8 { 2 } else { 1 };
            let (cw, ch) = if i444 {
                (width, height)
            } else {
                (width.div_ceil(2), height.div_ceil(2))
            };
            let (luma, chroma) = (
                (width * bytes).next_multiple_of(64),
                (cw * bytes).next_multiple_of(64),
            );
            InputLayout {
                stride: [luma as c_int, chroma as c_int, chroma as c_int],
                offset: [0; 3],
                size: [
                    (luma * height) as c_int,
                    (chroma * ch) as c_int,
                    (chroma * ch) as c_int,
                ],
                align: 64,
            }
        }
    }

    pub struct Backend {
        api: *const x265_api,
        params: *mut x265_param,
        encoder: *mut x265_encoder,
        /// How the session lays out a source picture, which `pictures` follow.
        layout: InputLayout,
        /// Two pictures, three planes each, converted into in turn: x265 reads a picture through
        /// the encode it is passed to, and the other holds the frame before while it is read.
        /// Each plane is 64-byte aligned within its buffer at `aligned`.
        pictures: [[Vec<u64>; 3]; 2],
        aligned: [[usize; 3]; 2],
        current: usize,
        /// The rate-control options the encoder was last handed (`rate_options`).
        options: Vec<(&'static str, String)>,
        /// The rate-control values before a retune the encoder has yet to code a frame after.
        retuned_from: Option<[f64; 4]>,
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            unsafe {
                let api = &*self.api;
                if !self.encoder.is_null() {
                    (api.encoder_close.unwrap())(self.encoder);
                }
                if !self.params.is_null() {
                    (api.param_free.unwrap())(self.params);
                }
            }
        }
    }

    impl Backend {
        pub const LIBRARY: &'static str = "x265";
        pub const FULLCOLOR: bool = true;

        /// Whether the linked x265 carries a 10-bit encoder beside its 8-bit one, which is
        /// a property of how the library was built.
        pub fn ten_bit() -> bool {
            !unsafe { x265_api_get(10) }.is_null()
        }

        pub const KEY_ON_REQUEST: bool = true;
        pub const HOLDS_QUANTIZER: bool = true;
        pub const REFINES: bool = true;
        pub const CONSTANT_BLOCKS: bool = true;
        /// Whether a running encoder takes a new bitrate, VBV, or rate factor (`retune`): 4.4's
        /// x265_encoder_reconfig hands them to the rate control with the next frame (before it,
        /// the call reports success and the rate control keeps its old set), and the patched
        /// one starts the rate control's accounting over at a new bitrate, where 4.4's own
        /// holds the history to it: a step from 4 to 2 Mbit/s 20 s in held the quantizer at its
        /// far end and the stream to 0.15-0.3 Mbit/s of picture for six seconds.
        pub const RETUNES: bool = cfg!(x265_reconfig_abr);
        /// Quality index steps finer than the paint-over one x265 codes a refined block at
        /// (`FrameEncoder::refines`). Its ultrafast analysis settles many a still block on its merge
        /// candidate before the offset's quantizer counts, so refining takes 1080p text beside a video
        /// less far than its cleanup of the still screen does, and every step finer gains: at 8 Mbit/s
        /// from 31.1 dB to 34.2, 35.5, and 36.3 at 0, 3, and 6 steps finer, against 46.4 still; at a
        /// constant quality from 37.7 to 40.7, 41.6, and 42.7, against 49.6; the video losing 0.3 dB.
        pub const REFINE_FINER: u32 = 6;

        /// The frame rate the library was configured at, as `(num, den)`.
        #[cfg(test)]
        pub fn frame_rate(&self) -> (u32, u32) {
            unsafe { ((*self.params).fpsNum, (*self.params).fpsDenom) }
        }

        /// The smallest coding unit the library was configured with, in pixels.
        #[cfg(test)]
        pub fn min_cu_size(&self) -> u32 {
            unsafe { (*self.params).minCUSize }
        }

        /// The VBV buffer size the library was configured with, in kbit.
        #[cfg(test)]
        pub fn vbv_bufsize(&self) -> i32 {
            unsafe { (*self.params).rc.vbvBufferSize }
        }

        fn set(&self, name: &str, value: &str) -> Result<(), String> {
            let (n, v) = (CString::new(name).unwrap(), CString::new(value).unwrap());
            match unsafe { ((*self.api).param_parse.unwrap())(self.params, n.as_ptr(), v.as_ptr()) }
            {
                0 => Ok(()),
                X265_PARAM_BAD_NAME => Err(format!("x265 knows no option {name}")),
                _ => Err(format!("x265 refused {name}={value}")),
            }
        }

        /// The buffer of a constant-rate session: what `video_vbv_multiplier` names, else the
        /// policy default of `encoders::vbv_bits`, raised to `BUFFER_S` of the rate where that
        /// leaves a frame `ROOMY_BITS` a pixel. x265's row-level control prices each row against
        /// the buffer, so in a frame and a half at a high frame rate it codes moving pictures
        /// coarser than the rate asks for. A longer buffer is worth its delay only at such rates:
        /// a page of text scrolling at 1080p and 60 fps in eight frames was as coarse at
        /// 3 Mbit/s and 0.4 s behind instead of 0.2.
        fn vbv_bits(rate: RateSettings, pixels: usize) -> u32 {
            const BUFFER_S: f64 = 1.0 / 30.0;
            const ROOMY_BITS: f64 = 0.1;
            let policy = rate.vbv();
            let bps = rate.bps() as f64;
            let roomy = bps / rate.fps.fps().max(1.0) >= ROOMY_BITS * pixels as f64;
            if rate.vbv_multiplier > 0.0 || !roomy {
                return policy;
            }
            policy.max((bps * BUFFER_S) as u32)
        }

        /// The rate-control options of `rate` at quantizer `q`: a constant rate held to its
        /// VBV with the quantizer capped at 51, since the library's default ceiling admits
        /// out-of-spec quantizers that only force skips on a VBV underflow; else a constant
        /// rate factor.
        fn rate_options(rate: RateSettings, q: u32, pixels: usize) -> Vec<(&'static str, String)> {
            let mut options = Vec::new();
            if rate.cbr {
                let kbps = (rate.bps() / 1000).max(1);
                let vbv_bits = Self::vbv_bits(rate, pixels);
                let vbv_kbit = (vbv_bits / 1000).max(1);
                options.push(("bitrate", kbps.to_string()));
                options.push(("vbv-maxrate", kbps.to_string()));
                options.push(("vbv-bufsize", vbv_kbit.to_string()));
                if vbv_bits > 1000 {
                    options.push(("vbv-init", vbv_kbit.to_string()));
                }
                options.push(("strict-cbr", "1".into()));
                let (lo, hi) = qp_bounds(rate);
                if lo > 0 {
                    options.push(("qpmin", lo.to_string()));
                }
                options.push(("qpmax", if hi > 0 { hi } else { 51 }.to_string()));
            } else {
                options.push(("crf", q.to_string()));
            }
            options
        }

        pub fn open(
            width: usize,
            height: usize,
            threads: i32,
            i444: bool,
            bit_depth: u32,
            rate: RateSettings,
            q: u32,
        ) -> Result<Self, String> {
            let api = unsafe { x265_api_get(bit_depth as c_int) };
            if api.is_null() {
                return Err(format!("x265 carries no {bit_depth}-bit encoder"));
            }
            let params = unsafe { ((*api).param_alloc.unwrap())() };
            if params.is_null() {
                return Err("x265 allocated no parameters".into());
            }
            let mut me = Self {
                api,
                params,
                encoder: ptr::null_mut(),
                layout: InputLayout::default(),
                pictures: Default::default(),
                aligned: [[0; 3]; 2],
                current: 0,
                options: Self::rate_options(rate, q, width * height),
                retuned_from: None,
            };
            let (preset, tune) = (c"ultrafast", c"zerolatency");
            if unsafe {
                ((*api).param_default_preset.unwrap())(params, preset.as_ptr(), tune.as_ptr())
            } < 0
            {
                return Err("x265 refused the ultrafast zerolatency preset".into());
            }
            if width < 16 || height < 16 {
                return Err(format!(
                    "x265 encodes no picture as small as {width}x{height}"
                ));
            }
            let mut options: Vec<(&str, String)> = vec![
                ("log-level", "none".into()),
                ("input-res", format!("{width}x{height}")),
                ("input-csp", if i444 { "i444" } else { "i420" }.into()),
                ("fps", format!("{}/{}", rate.fps.num, rate.fps.den)),
                ("range", if i444 { "full" } else { "limited" }.into()),
                ("colorprim", "bt709".into()),
                ("transfer", SRGB_TRANSFER.to_string()),
                ("colormatrix", "bt709".into()),
                ("keyint", "-1".into()),
                ("scenecut", "0".into()),
                ("repeat-headers", "1".into()),
                ("annexb", "1".into()),
                ("aud", "0".into()),
                ("rc-lookahead", "0".into()),
                ("bframes", "0".into()),
                ("frame-threads", "1".into()),
                ("pools", threads.to_string()),
                ("wpp", "1".into()),
            ];
            if width < 32 || height < 32 {
                options.push(("ctu", "16".into()));
            } else if width < 64 || height < 64 {
                options.push(("ctu", "32".into()));
            }
            // ultrafast's 16x16 coding units cannot follow text: a 1080p page's key frame at
            // quantizer 18 came out at 750 kB and 49.3 dB with them, at 395 kB and 53.5 dB with 8x8
            // ones, and a still screen's cleanup at 60 fps 8 Mbit/s ended at 47.6 dB against 53.1
            // on 58% fewer bytes. A 1080p scroll codes as fast, one at 4K a tenth slower.
            options.push(("min-cu-size", "8".into()));
            // A frame's per-block offsets (`refine_blocks`) reach the quantizer only under
            // adaptive quantization; qp-offsets keeps it at strength 0, where its variance pass
            // over every block is skipped and the offsets apply as given.
            options.push(("aq-mode", "1".into()));
            options.push(("aq-strength", "0".into()));
            #[cfg(x265_qp_offsets)]
            options.push(("qp-offsets", "1".into()));
            #[cfg(x265_input_layout)]
            options.push(("copy-pic", "0".into()));
            options.extend(me.options.iter().cloned());
            for (name, value) in &options {
                me.set(name, value)?;
            }
            let profile = match (i444, bit_depth) {
                (true, 10) => Some(c"main444-10"),
                (true, _) => Some(c"main444-8"),
                (false, 10) => Some(c"main10"),
                (false, _) => None,
            };
            if let Some(profile) = profile
                && unsafe { ((*api).param_apply_profile.unwrap())(params, profile.as_ptr()) } < 0
            {
                return Err(format!(
                    "x265 refused the {} profile",
                    profile.to_string_lossy()
                ));
            }
            me.encoder = unsafe { ((*api).encoder_open.unwrap())(params) };
            if me.encoder.is_null() {
                return Err("x265 refused the session".into());
            }
            // The layout follows the parameters as the open encoder holds them.
            #[cfg(x265_input_layout)]
            {
                let mut opened: x265_param = unsafe { std::mem::zeroed() };
                unsafe { ((*api).encoder_parameters.unwrap())(me.encoder, &mut opened) };
                let mut layout: x265_input_layout = unsafe { std::mem::zeroed() };
                if unsafe { ((*api).param_input_layout.unwrap())(&opened, &mut layout) } < 0 {
                    return Err("x265 named no input layout".into());
                }
                me.layout = InputLayout {
                    stride: layout.stride,
                    offset: layout.offset,
                    size: layout.size,
                    align: layout.align,
                };
            }
            #[cfg(not(x265_input_layout))]
            {
                me.layout = InputLayout::plain(width, height, i444, bit_depth);
            }
            let align = (me.layout.align.max(1) as usize).max(8);
            for (picture, aligned) in me.pictures.iter_mut().zip(me.aligned.iter_mut()) {
                for p in 0..3 {
                    let size = me.layout.size[p].max(0) as usize;
                    picture[p] = vec![0u64; (size + align).div_ceil(8)];
                    let start = picture[p].as_ptr() as usize;
                    aligned[p] = start.next_multiple_of(align) - start;
                }
            }
            Ok(me)
        }

        /// The rate-control values the encoder codes its next frame with.
        fn rate_state(&self) -> [f64; 4] {
            let mut p: x265_param = unsafe { std::mem::zeroed() };
            unsafe { ((*self.api).encoder_parameters.unwrap())(self.encoder, &mut p) };
            [
                p.rc.bitrate.into(),
                p.rc.vbvMaxBitrate.into(),
                p.rc.vbvBufferSize.into(),
                p.rc.rfConstant,
            ]
        }

        /// Hand the running encoder `rate` at quantizer `q`, which it takes with the next frame;
        /// `false` where it refuses them. Where they would move the stream's level or tier it
        /// keeps the old ones and still reports success, which `settled` tells after that frame.
        pub fn retune(&mut self, rate: RateSettings, q: u32) -> bool {
            let (width, height) =
                unsafe { ((*self.params).sourceWidth, (*self.params).sourceHeight) };
            let options = Self::rate_options(rate, q, width as usize * height as usize);
            if options == self.options {
                return true;
            }
            let before = self.rate_state();
            if options
                .iter()
                .any(|(name, value)| self.set(name, value).is_err())
                || unsafe { ((*self.api).encoder_reconfig.unwrap())(self.encoder, self.params) }
                    != 0
            {
                return false;
            }
            self.options = options;
            self.retuned_from = Some(before);
            true
        }

        /// Whether the encoder coded the frame after the last retune with what it was handed.
        pub fn settled(&mut self) -> bool {
            self.retuned_from
                .take()
                .is_none_or(|before| self.rate_state() != before)
        }

        /// The `len` bytes of a plane buffer from its first pixel at `at`, or those to its end.
        fn plane(buf: &mut [u64], at: usize, len: usize) -> &mut [u8] {
            let bytes = &mut word_bytes_mut(buf)[at..];
            let len = len.min(bytes.len());
            &mut bytes[..len]
        }

        /// Convert the host frame into the next in-place picture, or copy the planes its capture
        /// converted there, and encode it there. `constant` marks the 16x16 blocks x265 codes as
        /// skips without analysis.
        #[allow(clippy::too_many_arguments)]
        pub fn encode(
            &mut self,
            planes: &mut Planes,
            frame: HostFrame<'_>,
            full_range: bool,
            threads: usize,
            pts: u64,
            key: bool,
            held: Option<u32>,
            offsets: Option<&mut [f32]>,
            constant: Option<&mut [u8]>,
        ) -> Result<Option<Coded>, String> {
            let picture = self.current;
            self.current ^= 1;
            let (w, h) = (planes.width, planes.height);
            let ch = if planes.i444 { h } else { h.div_ceil(2) };
            let strides = (
                self.layout.stride[0] as usize,
                self.layout.stride[1] as usize,
            );
            let at = |p: usize| self.aligned[picture][p] + self.layout.offset[p].max(0) as usize;
            let (ya, ua, va) = (at(0), at(1), at(2));
            let [y, u, v] = self.pictures[picture].each_mut();
            let (y, u, v) = (
                Self::plane(y, ya, strides.0 * h),
                Self::plane(u, ua, strides.1 * ch),
                Self::plane(v, va, strides.1 * ch),
            );
            match frame {
                HostFrame::Planes(src) if planes.same_layout(src) && planes.bit_depth == 8 => {
                    src.copy_into(y, u, v, strides, threads)?;
                }
                HostFrame::Planes(_) => {
                    return Err("planes of another layout than the session's".into());
                }
                HostFrame::Packed {
                    pixels,
                    stride,
                    rgba,
                } if planes.bit_depth > 8 => {
                    super::super::session::check_host_frame(pixels, stride, w, h)?;
                    let (ys, cs) = (strides.0 / 2, strides.1 / 2);
                    crate::encoders::convert::convert_to_yuv10_mt(
                        pixels,
                        stride,
                        w,
                        h,
                        rgba,
                        planes.i444,
                        full_range,
                        samples_mut(y),
                        samples_mut(u),
                        samples_mut(v),
                        (ys, cs),
                        threads,
                    );
                }
                HostFrame::Packed {
                    pixels,
                    stride,
                    rgba,
                } => {
                    super::super::session::check_host_frame(pixels, stride, w, h)?;
                    super::super::session::convert_into(
                        pixels,
                        stride,
                        w,
                        h,
                        rgba,
                        planes.i444,
                        full_range,
                        false,
                        threads,
                        y,
                        u,
                        v,
                        strides,
                    )?;
                }
            }
            let api = unsafe { &*self.api };
            let mut pic: x265_picture = unsafe { std::mem::zeroed() };
            let mut out: [x265_picture; 2] = unsafe { std::mem::zeroed() };
            unsafe {
                (api.picture_init.unwrap())(self.params, &mut pic);
                for o in &mut out {
                    (api.picture_init.unwrap())(self.params, o);
                }
            }
            // Written per index: x265 4 declares a fourth plane for alpha, x265 3 does not. Each
            // points into the whole buffer, as x265 may pad the picture into the margins around it.
            for (p, buf) in self.pictures[picture].iter_mut().enumerate() {
                pic.planes[p] = buf.as_mut_ptr().cast::<u8>().wrapping_add(at(p)).cast();
            }
            pic.stride[0] = self.layout.stride[0];
            pic.stride[1] = self.layout.stride[1];
            pic.stride[2] = self.layout.stride[2];
            // Only a patched x265 reads a constant-block map.
            #[cfg(x265_constant_blocks)]
            if let Some(constant) = constant {
                pic.constantBlocks = constant.as_mut_ptr();
            }
            #[cfg(not(x265_constant_blocks))]
            let _ = constant;
            pic.pts = pts as i64;
            pic.bitDepth = planes.bit_depth as c_int;
            pic.sliceType = if key {
                X265_TYPE_IDR as c_int
            } else {
                X265_TYPE_AUTO as c_int
            };
            pic.forceqp = held.map_or(0, |q| q as c_int + 1);
            // x265 copies the offsets as the frame is submitted, within this call, into a buffer
            // the frame object it recycles has only where its first frame came with offsets: a
            // session hands them with every frame, zero where it refines nothing, or a recycled
            // frame without one is written through a null pointer.
            if let Some(offsets) = offsets {
                pic.quantOffsets = offsets.as_mut_ptr();
            }
            let mut nals: *mut x265_nal = ptr::null_mut();
            let mut count: u32 = 0;
            let ret = unsafe {
                encoder_encode(
                    api,
                    self.encoder,
                    &mut nals,
                    &mut count,
                    &mut pic,
                    out.as_mut_ptr(),
                )
            };
            if ret < 0 {
                return Err("x265 refused the frame".into());
            }
            if count == 0 {
                return Ok(None);
            }
            // A constant rate pads every frame short of its budget with filler data (`strict-cbr`),
            // which tells a decoder nothing: 44% of a still screen's stream at 60 fps and 54% at
            // 8 fps at 0.5 Mbit/s at 1080p. It stays off the wire.
            let mut bytes = Vec::new();
            let mut spent = 0;
            for nal in unsafe { std::slice::from_raw_parts(nals, count as usize) } {
                spent += nal.sizeBytes as usize;
                if nal.type_ != FILLER_NAL {
                    bytes.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(nal.payload, nal.sizeBytes as usize)
                    });
                }
            }
            Ok(Some(Coded {
                bytes,
                pts: out[0].pts.max(0) as u64,
                qp: out[0].frameData.qp.round().clamp(0.0, 51.0) as u32,
                spent,
            }))
        }
    }
}

#[cfg(not(feature = "gpl"))]
mod kvazaar {
    //! kvazaar through its API table. The library takes no per-frame key-frame request and no
    //! live rate change, so both re-open the encoder.
    use std::ptr;

    use codec_sys::kvazaar::*;

    use super::super::sps::SRGB_TRANSFER;
    use super::*;

    pub struct Backend {
        api: *const kvz_api,
        config: *mut kvz_config,
        encoder: *mut kvz_encoder,
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            unsafe {
                let api = &*self.api;
                if !self.encoder.is_null() {
                    (api.encoder_close.unwrap())(self.encoder);
                }
                if !self.config.is_null() {
                    (api.config_destroy.unwrap())(self.config);
                }
            }
        }
    }

    impl Backend {
        pub const LIBRARY: &'static str = "kvazaar";
        pub const FULLCOLOR: bool = false;

        /// kvazaar's sample depth is fixed when it is built, and the build here is 8-bit.
        pub fn ten_bit() -> bool {
            false
        }
        pub const KEY_ON_REQUEST: bool = false;
        pub const HOLDS_QUANTIZER: bool = false;
        pub const REFINES: bool = true;
        pub const CONSTANT_BLOCKS: bool = false;
        pub const RETUNES: bool = false;
        /// Quality index steps finer than the paint-over one kvazaar codes a refined block at
        /// (`FrameEncoder::refines`): 1080p text beside a video went from 38.5 dB to 43.2, 45.8,
        /// and 48.0 at a constant quality at 0, 3, and 6 steps finer, where kvazaar's cleanup of
        /// the still screen reaches 44.3. At a constant rate the refined tree blocks take the
        /// frame's quantizer off its rate control, which spends what they save elsewhere: 31.8
        /// dB with the map and without at 8 Mbit/s.
        pub const REFINE_FINER: u32 = 0;

        /// The frame rate the library was configured at, as `(num, den)`.
        #[cfg(test)]
        pub fn frame_rate(&self) -> (u32, u32) {
            unsafe {
                (
                    (*self.config).framerate_num as u32,
                    (*self.config).framerate_denom as u32,
                )
            }
        }

        /// kvazaar's rate control takes no new target while it runs (`RETUNES`).
        pub fn retune(&mut self, _rate: RateSettings, _q: u32) -> bool {
            false
        }

        pub fn settled(&mut self) -> bool {
            true
        }

        fn set(&self, name: &str, value: &str) -> Result<(), String> {
            let (n, v) = (CString::new(name).unwrap(), CString::new(value).unwrap());
            if unsafe { ((*self.api).config_parse.unwrap())(self.config, n.as_ptr(), v.as_ptr()) }
                == 0
            {
                return Err(format!("kvazaar refused {name}={value}"));
            }
            Ok(())
        }

        pub fn open(
            width: usize,
            height: usize,
            threads: i32,
            i444: bool,
            bit_depth: u32,
            rate: RateSettings,
            q: u32,
        ) -> Result<Self, String> {
            let _ = (i444, bit_depth);
            if !width.is_multiple_of(8) || !height.is_multiple_of(8) {
                return Err(format!(
                    "kvazaar takes only pictures a multiple of eight, not {width}x{height}"
                ));
            }
            let api = unsafe { kvz_api_get(8) };
            if api.is_null() {
                return Err("kvazaar carries no 8-bit encoder".into());
            }
            let config = unsafe { ((*api).config_alloc.unwrap())() };
            if config.is_null() {
                return Err("kvazaar allocated no configuration".into());
            }
            let me = Self {
                api,
                config,
                encoder: ptr::null_mut(),
            };
            unsafe {
                if ((*api).config_init.unwrap())(config) == 0 {
                    return Err("kvazaar refused to initialize its configuration".into());
                }
                let cfg = &mut *config;
                cfg.width = width as i32;
                cfg.height = height as i32;
                cfg.framerate_num = rate.fps.num as i32;
                cfg.framerate_denom = rate.fps.den as i32;
                cfg.vui.fullrange = 0;
                cfg.vui.colorprim = 1;
                cfg.vui.transfer = SRGB_TRANSFER as i8;
                cfg.vui.colormatrix = 1;
            }
            let mut options: Vec<(&str, String)> = vec![
                ("preset", "ultrafast".into()),
                ("gop", "0".into()),
                ("period", "0".into()),
                ("vps-period", "0".into()),
                ("threads", threads.to_string()),
                ("owf", "0".into()),
                ("wpp", "1".into()),
            ];
            if rate.cbr {
                options.push(("bitrate", rate.bps().to_string()));
                options.push(("rc-algorithm", "oba".into()));
            } else {
                options.push(("qp", q.to_string()));
            }
            for (name, value) in &options {
                me.set(name, value)?;
            }
            let mut me = me;
            me.encoder = unsafe { ((*api).encoder_open.unwrap())(config) };
            if me.encoder.is_null() {
                return Err("kvazaar refused the session".into());
            }
            Ok(me)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn encode(
            &mut self,
            planes: &mut Planes,
            frame: HostFrame<'_>,
            full_range: bool,
            threads: usize,
            pts: u64,
            _key: bool,
            _held: Option<u32>,
            offsets: Option<&mut [f32]>,
            _constant: Option<&mut [u8]>,
        ) -> Result<Option<Coded>, String> {
            let api = unsafe { &*self.api };
            let pic =
                unsafe { (api.picture_alloc.unwrap())(planes.width as i32, planes.height as i32) };
            if pic.is_null() {
                return Err("kvazaar allocated no picture".into());
            }
            // kvazaar decides at the key frame whether the stream carries a quantizer delta per
            // coding unit, from whether that picture has a map, so every picture carries one,
            // 0 where nothing is refined; it frees the map with the picture.
            if let Some(offsets) = offsets {
                let (cols16, cols, rows) = (
                    planes.width.div_ceil(16),
                    planes.width.div_ceil(64),
                    planes.height.div_ceil(64),
                );
                let rows16 = planes.height.div_ceil(16);
                let map = unsafe { libc::malloc(cols * rows) as *mut i8 };
                if !map.is_null() {
                    for row in 0..rows {
                        for col in 0..cols {
                            let mut dqp = 0f32;
                            for r in row * 4..(row * 4 + 4).min(rows16) {
                                for c in col * 4..(col * 4 + 4).min(cols16) {
                                    dqp = dqp.min(offsets[r * cols16 + c]);
                                }
                            }
                            unsafe { *map.add(row * cols + col) = dqp.round() as i8 };
                        }
                    }
                    unsafe {
                        (*pic).roi.width = cols as i32;
                        (*pic).roi.height = rows as i32;
                        (*pic).roi.roi_array = map;
                    }
                }
            }
            let result = unsafe {
                let p = &mut *pic;
                let luma_stride = p.stride as usize;
                let chroma_stride = luma_stride / 2;
                let (w, h) = (planes.width, planes.height);
                let y = std::slice::from_raw_parts_mut(p.y, luma_stride * h);
                let u = std::slice::from_raw_parts_mut(p.u, chroma_stride * h.div_ceil(2));
                let v = std::slice::from_raw_parts_mut(p.v, chroma_stride * h.div_ceil(2));
                p.pts = pts as i64;
                match frame {
                    HostFrame::Planes(src) if planes.same_layout(src) && !planes.i444 => {
                        src.copy_into(y, u, v, (luma_stride, chroma_stride), threads)
                    }
                    HostFrame::Planes(_) => {
                        Err("planes of another layout than the session's".into())
                    }
                    HostFrame::Packed {
                        pixels,
                        stride,
                        rgba,
                    } => super::super::session::convert_into(
                        pixels,
                        stride,
                        w,
                        h,
                        rgba,
                        false,
                        full_range,
                        false,
                        threads,
                        y,
                        u,
                        v,
                        (luma_stride, chroma_stride),
                    ),
                }
            };
            if let Err(e) = result {
                unsafe { (api.picture_free.unwrap())(pic) };
                return Err(e);
            }
            let mut data: *mut kvz_data_chunk = ptr::null_mut();
            let mut len: u32 = 0;
            let mut recon: *mut kvz_picture = ptr::null_mut();
            let mut info: kvz_frame_info = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                (api.encoder_encode.unwrap())(
                    self.encoder,
                    pic,
                    &mut data,
                    &mut len,
                    &mut recon,
                    ptr::null_mut(),
                    &mut info,
                )
            };
            let mut coded = None;
            if ok != 0 && !data.is_null() {
                let mut bytes = Vec::with_capacity(len as usize);
                let mut chunk = data;
                while !chunk.is_null() {
                    let c = unsafe { &*chunk };
                    bytes.extend_from_slice(&c.data[..c.len as usize]);
                    chunk = c.next;
                }
                let out_pts = if recon.is_null() {
                    pts
                } else {
                    unsafe { (*recon).pts.max(0) as u64 }
                };
                coded = Some(Coded {
                    spent: bytes.len(),
                    bytes,
                    pts: out_pts,
                    qp: info.qp.clamp(0, 51) as u32,
                });
            }
            unsafe {
                (api.picture_free.unwrap())(pic);
                (api.picture_free.unwrap())(recon);
                (api.chunk_free.unwrap())(data);
            }
            if ok == 0 {
                return Err("kvazaar refused the frame".into());
            }
            Ok(coded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's first frame is a key frame, a forced one mid-stream is too, and the ones
    /// between are deltas that name no reference.
    #[test]
    fn key_frames_come_on_request_and_deltas_name_no_reference() {
        let settings = CaptureSettings {
            width: 64,
            height: 48,
            target_fps: 30.0,
            codec: Codec::H265,
            video_crf: 25,
            ..Default::default()
        };
        let mut enc = HevcEncoder::new(&settings, false).expect("session");
        assert_eq!(enc.library(), Backend::LIBRARY);
        let bgra = vec![128u8; 64 * 48 * 4];
        let mut kinds = Vec::new();
        for t in 0..4u64 {
            let out = enc
                .encode_host(&bgra, 64 * 4, false, t, 25, t == 2)
                .expect("encode");
            kinds.push(super::super::codec::parse_video_type(out[1]).map(|(_, k)| k));
            assert_eq!(enc.last_reference(), Reference::Untracked);
        }
        assert_eq!(
            kinds,
            [
                Some(super::super::codec::FRAME_KEY),
                Some(super::super::codec::FRAME_DELTA),
                Some(super::super::codec::FRAME_KEY),
                Some(super::super::codec::FRAME_DELTA)
            ]
        );
        assert!(!enc.invalidate_reference(1));
    }

    /// The blocks marked constant are coded as skips without analysis: a still screen's frame
    /// comes out smaller with the map than without, where x265 takes one, at 8 bits and, where
    /// the build carries the encoder, at 10, each picture converted into x265's own layout.
    #[cfg(all(feature = "gpl", x265_constant_blocks))]
    #[test]
    fn constant_blocks_code_a_still_frame_as_skips() {
        for depth in [8, 10] {
            if depth == 10 && !ten_bit() {
                continue;
            }
            constant_blocks_skip_at(depth);
        }
    }

    #[cfg(all(feature = "gpl", x265_constant_blocks))]
    fn constant_blocks_skip_at(depth: u32) {
        let (w, h) = (320usize, 240usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 30.0,
            codec: Codec::H265,
            video_crf: 25,
            video_bit_depth: depth as i32,
            ..Default::default()
        };
        let mut bgra = vec![0u8; w * h * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let text = (x / 7 + y / 11) % 3 == 0 && x % 7 < 5 && y % 11 < 8;
            px.copy_from_slice(if text {
                &[30, 30, 30, 255]
            } else {
                &[235, 235, 235, 255]
            });
        }
        let mut plain = HevcEncoder::new(&settings, false).expect("session");
        let mut mapped = HevcEncoder::new(&settings, false).expect("session");
        let blocks = w.div_ceil(16) * h.div_ceil(16);
        let (mut plain_bytes, mut mapped_bytes) = (0, 0);
        for n in 0..6u64 {
            plain_bytes = plain
                .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                .expect("encode")
                .len();
            mapped.constant_blocks(&vec![true; blocks]);
            mapped_bytes = mapped
                .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                .expect("encode")
                .len();
        }
        assert_eq!(mapped.bit_depth(), depth);
        assert!(
            mapped_bytes < plain_bytes,
            "{depth} bits: {mapped_bytes} bytes with the map, {plain_bytes} without"
        );
    }

    /// A box that changes every frame beside blocks marked constant, at a size no coding unit
    /// divides: the coding units the box touches and the partial ones along the edges are
    /// analyzed as before, the rest skipped, and the box and the still screen decode as close to
    /// the source as without the map, each picture converted in place into x265's own layout.
    #[cfg(all(feature = "gpl", x265_constant_blocks))]
    #[test]
    fn constant_blocks_leave_a_change_beside_them_coded() {
        use super::super::mixed_screen;
        let settings = CaptureSettings {
            width: mixed_screen::W as i32,
            height: mixed_screen::H as i32,
            target_fps: 30.0,
            codec: Codec::H265,
            video_crf: 25,
            ..Default::default()
        };
        let mut plain = HevcEncoder::new(&settings, false).expect("session");
        let mut mapped = HevcEncoder::new(&settings, false).expect("session");
        mixed_screen::assert_decodes_alike(
            Codec::H265,
            "x265",
            |src, n| {
                plain
                    .encode_host(src, mixed_screen::W * 4, false, n, 25, n == 0)
                    .expect("encode")
            },
            |src, n, map| {
                mapped.constant_blocks(map);
                mapped
                    .encode_host(src, mixed_screen::W * 4, false, n, 25, n == 0)
                    .expect("encode")
            },
        );
    }

    /// A constant-rate session's frames come to the paint-over quality six quantizer steps finer
    /// than the paint-over quantizer, a constant quality's at it.
    #[test]
    fn a_constant_rate_cleanup_reaches_six_steps_finer() {
        let mut settings = CaptureSettings {
            width: 64,
            height: 48,
            target_fps: 30.0,
            codec: Codec::H265,
            video_crf: 25,
            ..Default::default()
        };
        assert_eq!(
            HevcEncoder::new(&settings, false)
                .expect("session")
                .reach_finer(),
            0
        );
        settings.video_cbr_mode = true;
        settings.video_bitrate_kbps = 500;
        assert_eq!(
            HevcEncoder::new(&settings, false)
                .expect("session")
                .reach_finer(),
            6
        );
    }

    /// An x265 session codes with 8x8 coding units, finer than its preset's 16x16, at every size
    /// down to the smallest picture it codes.
    #[cfg(feature = "gpl")]
    #[test]
    fn x265_codes_with_8x8_coding_units() {
        for (width, height) in [(1920, 1080), (64, 48), (16, 16)] {
            let settings = CaptureSettings {
                width,
                height,
                target_fps: 30.0,
                codec: Codec::H265,
                video_crf: 25,
                ..Default::default()
            };
            let enc = HevcEncoder::new(&settings, false).expect("session");
            assert_eq!(enc.backend.min_cu_size(), 8, "{width}x{height}");
        }
    }

    /// A constant rate's still frames go without the filler x265 pads them to their budget with,
    /// which the cleanup still reads as spent: the frames on the wire come to a fraction of it.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_constant_rates_filler_stays_off_the_wire() {
        let settings = CaptureSettings {
            width: 320,
            height: 240,
            target_fps: 30.0,
            codec: Codec::H265,
            video_cbr_mode: true,
            video_bitrate_kbps: 1000,
            ..Default::default()
        };
        let mut enc = HevcEncoder::new(&settings, false).expect("session");
        let bgra: Vec<u8> = (0..320 * 240 * 4).map(|i| ((i * 7) % 251) as u8).collect();
        let (mut sent, mut spent) = (0, 0);
        for t in 0..60u64 {
            let out = enc
                .encode_host(&bgra, 320 * 4, false, t, 25, false)
                .expect("encode");
            if t >= 30 && !out.is_empty() {
                let payload = &out[VIDEO_HEADER_LEN..];
                let mut at = 0;
                while let Some(i) = payload[at..].windows(3).position(|w| w == [0, 0, 1]) {
                    at += i + 3;
                    assert_ne!((payload[at] >> 1) & 0x3f, 38, "frame {t} carries filler");
                }
                sent += payload.len();
                spent += enc.last_size().unwrap_or(0);
            }
        }
        assert!(spent > 2 * sent, "{sent} bytes sent of {spent} spent");
    }

    /// A new rate reaches a running x265 with the next frame and no key frame, the last of two
    /// that come before a frame taking effect; one that moves the stream's level re-opens the
    /// encoder after that frame, whose successor is a key frame at the new rate.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_rate_step_retunes_within_the_level_and_reopens_across_it() {
        if !Backend::RETUNES {
            return;
        }
        let (w, h) = (640usize, 480usize);
        let mut settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 30.0,
            codec: Codec::H265,
            video_cbr_mode: true,
            video_bitrate_kbps: 2000,
            ..Default::default()
        };
        let mut enc = HevcEncoder::new(&settings, false).expect("session");
        let mut seed = 1u32;
        let (mut kinds, mut bytes) = (Vec::new(), Vec::new());
        for t in 0..100usize {
            // 640x480 at 30 fps is level 3, whose Main tier ends at 6 Mbit/s.
            for kbps in match t {
                30 => &[1000, 3000][..],
                60 => &[12000][..],
                _ => &[][..],
            } {
                settings.video_bitrate_kbps = *kbps;
                enc.reconfigure_rate(&settings).expect("rate");
            }
            let bgra: Vec<u8> = (0..w * h * 4)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                })
                .collect();
            let out = enc
                .encode_host(&bgra, w * 4, false, t as u64, 25, t == 0)
                .expect("encode");
            kinds.push(super::super::codec::parse_video_type(out[1]).map(|(_, k)| k));
            bytes.push(enc.last_size().unwrap_or(0));
        }
        let key = Some(super::super::codec::FRAME_KEY);
        let keys: Vec<usize> = (0..kinds.len()).filter(|&t| kinds[t] == key).collect();
        assert_eq!(keys, [0, 61], "key frames");
        let kbps = |r: std::ops::Range<usize>| {
            let n = r.len() as f64;
            bytes[r].iter().sum::<usize>() as f64 * 8.0 * 30.0 / n / 1000.0
        };
        let (before, retuned, reopened) = (kbps(15..30), kbps(40..60), kbps(75..100));
        assert!(
            (1600.0..2400.0).contains(&before)
                && (2500.0..3500.0).contains(&retuned)
                && reopened > 9000.0,
            "{before:.0} / {retuned:.0} / {reopened:.0} kbps"
        );
    }

    /// A coarser rate factor reaches a running x265 with no key frame and the frames after it
    /// spend less; a finer one re-opens it.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_coarser_rate_factor_retunes_and_a_finer_one_reopens() {
        if !Backend::RETUNES {
            return;
        }
        let (w, h) = (320usize, 240usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 30.0,
            codec: Codec::H265,
            video_crf: 20,
            ..Default::default()
        };
        let mut enc = HevcEncoder::new(&settings, false).expect("session");
        let mut seed = 1u32;
        let (mut keys, mut bytes) = (Vec::new(), Vec::new());
        // A coarser factor waits out the hysteresis (`Quality::update`), a finer one applies at once.
        for t in 0..100usize {
            let crf = match t {
                0..10 => 20,
                10..90 => 40,
                _ => 20,
            };
            let bgra: Vec<u8> = (0..w * h * 4)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 24) as u8
                })
                .collect();
            let out = enc
                .encode_host(&bgra, w * 4, false, t as u64, crf, t == 0)
                .expect("encode");
            if super::super::codec::parse_video_type(out[1]).map(|(_, k)| k)
                == Some(super::super::codec::FRAME_KEY)
            {
                keys.push(t);
            }
            bytes.push(out.len());
        }
        assert_eq!(keys, [0, 90], "key frames");
        let sum = |r: std::ops::Range<usize>| bytes[r].iter().sum::<usize>();
        assert!(sum(80..90) * 2 < sum(1..10), "{bytes:?}");
    }

    /// The library is configured at the capture's rate as the fraction it names.
    #[test]
    fn the_frame_rate_reaches_the_library_as_its_fraction() {
        for (num, den) in [(60000u32, 1001u32), (120000, 1001), (144000, 1001), (60, 1)] {
            let settings = CaptureSettings {
                width: 64,
                height: 48,
                target_fps: f64::from(num) / f64::from(den),
                codec: Codec::H265,
                video_cbr_mode: true,
                video_bitrate_kbps: 2000,
                ..Default::default()
            };
            let enc = HevcEncoder::new(&settings, false).expect("session");
            assert_eq!(enc.backend.frame_rate(), (num, den), "{}", Backend::LIBRARY);
        }
    }

    /// A constant-rate x265 session has a thirtieth of a second for its buffer where its rate
    /// leaves a frame room, the default of every encoder where it does not, and what the caller
    /// names in either case.
    #[cfg(feature = "gpl")]
    #[test]
    fn an_x265_buffer_grows_only_where_the_rate_leaves_room() {
        let buffer = |fps: f64, kbps: i32, multiplier: f64| {
            let settings = CaptureSettings {
                width: 1920,
                height: 1080,
                target_fps: fps,
                codec: Codec::H265,
                video_cbr_mode: true,
                video_bitrate_kbps: kbps,
                video_vbv_multiplier: multiplier,
                ..Default::default()
            };
            let mut enc = HevcEncoder::new(&settings, false).expect("session");
            let opened = enc.backend.vbv_bufsize();
            enc.reconfigure_rate(&settings).expect("the same rate");
            assert_eq!(enc.backend.vbv_bufsize(), opened, "kept by a retune");
            opened
        };
        assert_eq!(buffer(120.0, 40_000, 0.0), 1333, "four frames");
        assert_eq!(buffer(60.0, 20_000, 0.0), 666, "two frames");
        assert_eq!(buffer(60.0, 3000, 0.0), 75, "a frame and a half");
        assert_eq!(buffer(120.0, 8000, 0.0), 100, "a frame and a half");
        assert_eq!(buffer(120.0, 40_000, 2.0), 666, "as named");
    }
}
