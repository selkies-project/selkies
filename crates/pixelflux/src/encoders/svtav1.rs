/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Software AV1 through SVT-AV1 at preset 11 in its real-time mode (`PRESET`), one frame in and one
//! packet out (two frames deep before 2.3), with rate control either constant-rate at the
//! session's bitrate and VBV or a constant quantizer. A new bitrate reaches the running
//! encoder with the next picture where the release takes one (`HAS_EVENTS`); a quality,
//! frame-rate, or VBV change re-opens it, as a bitrate change does on an earlier release.
//!
//! A capped constant quantizer (`RateSettings::capped`) holds its peak beside the library
//! (`PeakOffset`), as x264 does: the library's own capped CRF (`max_bit_rate`) needs its temporal
//! dependency model, which the low-delay structure a real-time session codes in leaves off, so
//! the library drops the cap there (4.3.0: "Maximum bit rate only supported with tpl on"), and
//! its constant rate cannot be switched to live. The session opens with per-picture quantizers
//! (`use_qp_file`) and names none while its peak does not bind, which the patched library codes
//! at the sequence's quantizer (`patches/svtav1`, `svtav1_sequence_qp`), so a session the peak
//! never binds codes as an uncapped one; while it binds, a picture is forced at the quality
//! raised by the peak's offset, and from then until the encoder next opens a change of quality
//! is forced on the pictures it applies to rather than re-opening on a key frame
//! (`SvtAv1Encoder::forced_level`). A library without the patch runs the constant quantizer
//! uncapped.
//!
//! A constant-rate session on such a release names its references: it predicts every frame
//! from the one before in a flat structure and has the library store anchors on the schedule
//! of `ReferenceSlots`, its GOLDEN and ALTREF, so a frame a client lost is predicted past from
//! an anchor older than it, at `ANCHOR_PRESET`. Any other session leaves the references to the library, and a
//! frame a client lost costs the key frame the caller codes on the refusal, which SVT-AV1
//! before 2.0 codes only from a re-open as well.
//!
//! The blocks the ledger marks still and clean reach the library as the picture's
//! constant-block map (`constant_blocks`, `EbBufferHeaderType.constant_blocks`; the patches
//! under `patches/svtav1`): it copies only the other blocks, and those changed since its pooled
//! buffer last held the picture, into the buffers it codes from, bit for bit the stream of a
//! whole copy (the copy of a still 1080p frame took 0.011 ms on the calling thread where it took
//! 0.22, and at 2560x1600 0.025 where it took 0.52), and at a constant quantizer codes a 64x64
//! superblock of them, where the picture's edge does not cut it and they have been constant
//! since the picture it predicts from, as a zero-motion skip with no motion search, partition
//! pass, candidate search, or transform (a still 2560x1600 frame took 1.88 ms on six logical
//! processors where it took 2.86). A constant rate takes the copy alone: its refresh of a still picture at a finer quantizer runs through the blocks a map would hold,
//! and holding them let its quantizer fall until a frame coded whole came out at many times
//! the budget. An SVT-AV1 a distribution packages copies every picture whole and analyses every
//! superblock.
//!
//! A constant rate holds a band of a frame at a quantizer through the library's region map
//! (`band_size`, `band_regions`; the patches apply it under a constant rate, code a still
//! superblock of a refined region in full, and take a region's quantizer index as it is), so a
//! still screen is swept a band a frame, each within the rate, in two passes (`COARSE_PASS`):
//! 1080p text at 8 Mbit/s came to 50.1 dB in frames of 38 kB at most, where the key frame that
//! cleaned it up before was 659 kB and came to 30.8. The rate control's own frames leave such a
//! screen as the motion did, 14 dB at 2 Mbit/s: its light mode decision skips a still superblock
//! whatever the quantizer. An SVT-AV1 without the patches ends the cleanup on that key frame.
//!
//! The session refines no blocks beside motion (`FrameEncoder::refines`).

use std::ffi::CString;
use std::ptr;
use std::sync::{Condvar, Mutex};

use codec_sys::svtav1::*;

use super::codec::{
    Codec, FRAME_ANCHOR, VIDEO_HEADER_LEN, VPX_QINDEX, av1_is_key, frame_type_from_key,
    push_video_header, vpx_level,
};
use super::reference::{Reference, ReferenceSlots, SlotPlan, SlotRefresh};
use super::session::{
    HostFrame, PeakOffset, Pending, PlaneLayout, Planes, Quality, RateSettings, encode_threads,
};
use super::sps::SRGB_TRANSFER;
use crate::CaptureSettings;

/// The lowest quantizer level the real-time mode runs at. Below three the library faults, and
/// below ten it codes every other frame of a scrolling text desktop with the lower third of
/// the picture wrong, at three times the bytes of level ten.
const RTC_MIN_LEVEL: u32 = 10;

/// The lowest quantizer level a forced picture finer than the session's quality codes at
/// (`SvtAv1Encoder::forced_level`): the library's own floor, below which it faults.
#[cfg(svtav1_sequence_qp)]
const FORCED_MIN_LEVEL: u32 = 3;

/// The preset frames are coded at: in the real-time mode, a quarter less encode time than preset
/// 10 for more bytes at a fixed quantizer, which the quantizer table absorbs; the presets above
/// it are no faster.
const PRESET: i8 = 11;

/// The preset a frame predicting from an anchor alone is coded at. At preset 11 the library keeps
/// some blocks the picture changed since the anchor as they stand in the anchor, a stale copy
/// every client shows (test_slow_page's bar, 14 frames back, left where it was in a 64-pixel
/// block); preset 10 codes them. A session naming its references opens at it, since the library
/// takes a preset change only toward a faster one, and codes every other frame at `PRESET`.
const ANCHOR_PRESET: i8 = 10;

/// The preset a constant-rate session opens at and codes a still screen's held key frame at: the
/// slowest at which the real-time mode keeps a frame's references to two, which the anchors the
/// session stores (`MANAGED_REFS`) need; the library refuses them below it. The real-time mode
/// turns the screen-content tools (palette, intra block copy) off from this preset on. The
/// session's first key frame and every other frame keep their own presets: the library takes a
/// picture's preset change within the open one's and faster.
const KEY_PRESET: i8 = 9;

/// How many quality steps finer than asked a band is held (`band_size`): what leaves a swept screen
/// no coarser than any the library's own cleanup reached, 46.6 dB at most on text at 720p and
/// 1080p whatever the rate. A band comes to 50.1 here, and at six steps to 46.6, which in the page
/// at 4 Mbit/s stood 1.5 dB under the key frame's.
const BAND_FINER: i32 = 8;

/// How many quality steps coarser than the refresh a sweep's first pass is held at, so the whole
/// screen reads early and the second pass brings it to the refresh. 1080p60 text at 2 Mbit/s passes
/// 30 dB 3.6 s after it stops, its bytes over a link at that rate, against 3.8 for one key frame
/// and 6.1 for a sweep of one pass that ended at 42.8 dB. Two steps finer it passes at 4.2 s, and
/// two coarser at 3.8, its first pass ending under 30 dB.
pub const COARSE_PASS: u32 = 15;

/// The highest constant-rate target the library takes, at open and live alike.
const MAX_BITRATE_BPS: u64 = 100_000_000;

/// The anchors a session that names its references has the library hold: GOLDEN and ALTREF, and
/// the ones they replaced until a picture releases them.
const MANAGED_REFS: u8 = 4;

/// SVT-AV1 before 2.0 codes a key frame asked for mid-stream only in its random-access quality
/// mode; a session on one re-opens the encoder for it, and the first frame answers.
const KEYFRAME_BY_REOPEN: bool = SVT_AV1_VERSION_MAJOR < 2;

/// SVT-AV1 before 1.5 drains an encoder on release even when it took no frame, and waits for a
/// packet that never comes; a session released before its first frame feeds it one.
const FEED_BEFORE_RELEASE: bool =
    SVT_AV1_VERSION_MAJOR < 1 || (SVT_AV1_VERSION_MAJOR == 1 && SVT_AV1_VERSION_MINOR < 5);

/// The handles alive, held while one is created or released and while the probe forks: before
/// 4.0 the library rebuilds a process-wide processor table in every handle it creates and frees
/// it in every one it releases, and from 4.1 handle setup takes process-wide locks that a child
/// forked meanwhile inherits held. The probe forks only while no handle is alive, since a live
/// session's worker threads hold that state as well.
pub(crate) static LIFECYCLE: Mutex<usize> = Mutex::new(0);

/// Notified at each handle released, for a probe waiting for none to be alive.
pub(crate) static RELEASED: Condvar = Condvar::new();

/// One SVT-AV1 session for one capture.
pub struct SvtAv1Encoder {
    handle: *mut EbComponentType,
    config: Box<EbSvtAv1EncConfiguration>,
    /// The input picture the library reads: the header and the plane pointers it carries.
    input: Box<(EbBufferHeaderType, EbSvtIOFormat)>,
    planes: Planes,
    threads: i32,
    quality: Quality,
    rate: RateSettings,
    omit_headers: bool,
    fresh: bool,
    /// The change the next picture carries to the running encoder.
    events: Events,
    /// The preset the running encoder codes the next picture at unless told otherwise.
    preset: i8,
    /// The buffers of a session that names its references, LAST the library's own.
    references: Option<ReferenceSlots>,
    /// The anchors the library holds, by the id each was stored under.
    anchors: Vec<u32>,
    last_reference: Reference,
    next_pts: u64,
    pending: Pending,
    /// The quantizer the next frame is held at whatever the rate control (`hold_quantizer`).
    held: Option<u32>,
    /// The share of the picture, from and to in raster order, the held quantizer covers
    /// (`band_size`); `None` the whole of it.
    held_band: Option<(f64, f64)>,
    /// The 64x64 blocks that changed in the next frame, and the quantizer they are held at beside
    /// its band (`hold_change`); none where the vector is empty.
    held_change: (u32, Vec<bool>),
    /// The bytes of the last held frame, 0 before one (`band_size`).
    held_bytes: usize,
    /// The region map of a held band (`band_regions`), which the library reads in place.
    #[cfg(svtav1_roi_refines)]
    regions: Box<Regions>,
    /// Whether the frame after a held key frame of a constant-rate session restates its target.
    restate_target: bool,
    /// The 16x16 blocks of the next picture that held still and are clean, one byte each in
    /// raster order, nonzero where constant (`constant_blocks`); empty where none is.
    constant: Vec<u8>,
    /// The quality index the rate control last coded a frame at, held frames aside.
    last_quality: Option<u32>,
    /// A capped constant quantizer's peak (`PeakOffset`), where the release forces a picture's
    /// quantizer and keeps the sequence's for one that names none (`svtav1_sequence_qp`).
    peak: Option<PeakOffset>,
    /// Whether the peak has bound a frame since the encoder last opened, from which a change
    /// of quality is forced on the pictures it applies to rather than re-opening.
    bound_since_open: bool,
    /// Whether the last frame was coded coarser than the session's quality for its peak.
    last_capped: bool,
    /// The quality index the last frame was asked for, which bounds the peak's offset.
    last_crf: u32,
    /// The quality index the session codes at (`quality`), from which a forced finer quality
    /// is measured (`forced_level`).
    quality_index: u32,
}

/// The library's region map of a held band, one segment id a 64x64 block: 1 inside the band, 2 what
/// changed outside it (`SvtAv1Encoder::hold_change`), 0 the rest. `band` and `none`, which ends it, are what its events point at.
#[cfg(svtav1_roi_refines)]
struct Regions {
    segments: Vec<u8>,
    band: SvtAv1RoiMapEvt,
    none: SvtAv1RoiMapEvt,
    /// Whether the library holds `band`.
    set: bool,
}

/// The id an anchor is stored under: its timestamp, off the zero the library reserves.
fn anchor_id(pts: u64) -> u32 {
    (pts % u64::from(u32::MAX)) as u32 + 1
}

unsafe impl Send for SvtAv1Encoder {}

fn error(what: &str, code: EbErrorType) -> String {
    format!("{what} (SVT-AV1 error {code:#x})")
}

impl Drop for SvtAv1Encoder {
    fn drop(&mut self) {
        self.close();
    }
}

impl SvtAv1Encoder {
    /// Open a session on host frames; `rgba` names the byte order they arrive in.
    pub fn new(settings: &CaptureSettings, rgba: bool) -> Result<Self, String> {
        let _ = rgba;
        let width = settings.width.max(1) as usize;
        let height = settings.height.max(1) as usize;
        let rate = RateSettings::new(settings);
        let rate = if cfg!(svtav1_sequence_qp) {
            rate
        } else {
            rate.uncapped()
        };
        let peak = (rate.capped && !rate.cbr).then(|| {
            PeakOffset::new(
                rate.bitrate_kbps,
                (rate.vbv() / 1000) as i32,
                rate.fps.fps(),
            )
        });
        let mut me = Self {
            handle: ptr::null_mut(),
            config: Box::new(unsafe { std::mem::zeroed() }),
            input: Box::new(unsafe { std::mem::zeroed() }),
            planes: Planes::new(
                width,
                height,
                false,
                if settings.video_bit_depth >= 10 {
                    10
                } else {
                    8
                },
            ),
            threads: encode_threads(settings),
            quality: Quality::new(Codec::Av1.quantizer(settings.video_crf)),
            rate,
            omit_headers: settings.omit_stripe_headers,
            fresh: true,
            events: Events::default(),
            preset: PRESET,
            references: None,
            anchors: Vec::new(),
            last_reference: Reference::Untracked,
            next_pts: 0,
            pending: Pending::default(),
            held: None,
            held_band: None,
            held_change: (0, Vec::new()),
            held_bytes: 0,
            #[cfg(svtav1_roi_refines)]
            regions: Box::new(Regions {
                segments: Vec::new(),
                band: unsafe { std::mem::zeroed() },
                none: unsafe { std::mem::zeroed() },
                set: false,
            }),
            restate_target: false,
            constant: Vec::new(),
            last_quality: None,
            peak,
            bound_since_open: false,
            last_capped: false,
            last_crf: settings.video_crf.max(0) as u32,
            quality_index: settings.video_crf.max(0) as u32,
        };
        me.open()?;
        Ok(me)
    }

    /// The quantizer level the library takes for a quantizer index of AV1's domain.
    fn level(q: u32) -> u32 {
        vpx_level(Codec::Av1, q).max(RTC_MIN_LEVEL)
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let (n, v) = (CString::new(name).unwrap(), CString::new(value).unwrap());
        let code =
            unsafe { svt_av1_enc_parse_parameter(&mut *self.config, n.as_ptr(), v.as_ptr()) };
        if code != EB_ErrorNone {
            return Err(error(&format!("SVT-AV1 refused {name}={value}"), code));
        }
        Ok(())
    }

    /// Stand the encoder up with the live settings. The first frame it codes is a key frame.
    fn open(&mut self) -> Result<(), String> {
        self.close();
        let mut live = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        let code = unsafe { init_handle(&mut self.handle, &mut *self.config) };
        if code != EB_ErrorNone || self.handle.is_null() {
            return Err(error("SVT-AV1 handed out no encoder handle", code));
        }
        *live += 1;
        let rate = self.rate;
        let bps = rate.bps();
        let tracks = HAS_EVENTS && rate.cbr;
        {
            let cfg = &mut *self.config;
            cfg.enc_mode = if tracks { KEY_PRESET } else { PRESET };
            self.preset = cfg.enc_mode;
            cfg.source_width = self.planes.width as u32;
            cfg.source_height = self.planes.height as u32;
            cfg.frame_rate_numerator = rate.fps.num;
            cfg.frame_rate_denominator = rate.fps.den;
            cfg.encoder_bit_depth = self.planes.bit_depth;
            cfg.encoder_color_format = EB_YUV420;
            cfg.color_primaries = EB_CICP_CP_BT_709;
            cfg.transfer_characteristics = SRGB_TRANSFER.into();
            cfg.matrix_coefficients = 1;
            cfg.color_range = 0;
            cfg.intra_refresh_type = 2;
            #[cfg(svtav1_sequence_qp)]
            {
                cfg.use_qp_file = self.peak.is_some();
            }
            if rate.cbr {
                let (lo, hi) = (
                    Codec::Av1.quantizer_bound(rate.min_qp),
                    Codec::Av1.quantizer_bound(rate.max_qp),
                );
                cfg.target_bit_rate = bps as u32;
                cfg.rate_control_mode = 2;
                cfg.max_qp_allowed = if hi > 0 { Self::level(hi) } else { 63 };
                cfg.min_qp_allowed = if lo > 0 {
                    Self::level(lo)
                } else {
                    RTC_MIN_LEVEL
                };
                // The library refuses a rate-control buffer shorter than 20 ms, which the
                // 1.5-frame VBV falls under above 75 fps.
                let vbv = u64::from(rate.vbv()).max(bps / 50);
                cfg.maximum_buffer_size_ms = (vbv * 1000 / bps.max(1)) as i64;
            }
            #[cfg(svtav1_roi_refines)]
            {
                cfg.enable_roi_map = tracks;
            }
            if tracks {
                set_managed_refs(cfg, MANAGED_REFS);
            }
        }
        // `lp` is a level of parallelism, 0..=6, not a thread count.
        if HAS_RTC {
            self.set("rtc", "1")?;
        }
        self.set("pred-struct", "1")?;
        self.set("lookahead", "0")?;
        self.set("keyint", "-1")?;
        self.set("tile-columns", "0")?;
        self.set("tile-rows", "0")?;
        self.set("lp", &self.threads.min(6).to_string())?;
        if tracks {
            self.set("hierarchical-levels", "0")?;
        }
        if rate.cbr {
            self.set("rc", "2")?;
        } else {
            self.set("rc", "0")?;
            self.set("qp", &Self::level(self.quality.current).to_string())?;
        }
        let code = unsafe { svt_av1_enc_set_parameter(self.handle, &mut *self.config) };
        if code != EB_ErrorNone {
            return Err(error("SVT-AV1 refused the parameters", code));
        }
        let code = unsafe { svt_av1_enc_init(self.handle) };
        if code != EB_ErrorNone {
            return Err(error("SVT-AV1 refused the session", code));
        }
        let (header, io) = &mut *self.input;
        *header = unsafe { std::mem::zeroed() };
        header.size = std::mem::size_of::<EbBufferHeaderType>() as u32;
        header.p_buffer = io as *mut EbSvtIOFormat as *mut u8;
        let [y, u, v] = self.planes.pointers();
        io.luma = y;
        io.cb = u;
        io.cr = v;
        io.y_stride = self.planes.width as u32;
        io.cb_stride = self.planes.chroma_width() as u32;
        io.cr_stride = self.planes.chroma_width() as u32;
        header.n_alloc_len = self.planes.byte_len() as u32;
        self.fresh = true;
        self.events = Events::default();
        #[cfg(svtav1_roi_refines)]
        {
            self.regions.set = false;
        }
        self.references = tracks.then(ReferenceSlots::new);
        self.anchors.clear();
        self.bound_since_open = self.peak.is_some_and(|p| p.offset > 0.0);
        Ok(())
    }

    /// Tell the library the stream ended, drain what it still holds, and free the encoder.
    fn close(&mut self) {
        if self.handle.is_null() {
            return;
        }
        unsafe {
            if self.fresh && FEED_BEFORE_RELEASE {
                let header = &mut self.input.0;
                header.n_filled_len = header.n_alloc_len;
                header.flags = 0;
                header.pic_type = EB_AV1_KEY_PICTURE;
                self.fresh = svt_av1_enc_send_picture(self.handle, header) != EB_ErrorNone;
            }
            if !self.fresh {
                let mut last: EbBufferHeaderType = std::mem::zeroed();
                last.pic_type = EB_AV1_INVALID_PICTURE;
                last.flags = EB_BUFFERFLAG_EOS;
                svt_av1_enc_send_picture(self.handle, &mut last);
                loop {
                    let mut packet: *mut EbBufferHeaderType = ptr::null_mut();
                    if svt_av1_enc_get_packet(self.handle, &mut packet, 1) != EB_ErrorNone {
                        break;
                    }
                    let Some(header) = packet.as_ref() else { break };
                    let done = header.flags & EB_BUFFERFLAG_EOS != 0;
                    svt_av1_enc_release_out_buffer(&mut packet);
                    if done {
                        break;
                    }
                }
            }
            let mut live = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
            svt_av1_enc_deinit(self.handle);
            svt_av1_enc_deinit_handle(self.handle);
            *live -= 1;
            RELEASED.notify_all();
        }
        self.handle = ptr::null_mut();
    }

    pub fn codec(&self) -> Codec {
        Codec::Av1
    }

    /// The library behind the session, as the logs name it.
    pub fn library(&self) -> &'static str {
        "svt-av1"
    }

    pub fn is_fullcolor(&self) -> bool {
        false
    }

    /// The bits per sample the session codes.
    pub fn bit_depth(&self) -> u32 {
        self.planes.bit_depth
    }

    pub fn is_full_range(&self) -> bool {
        false
    }

    pub fn last_reference(&self) -> Reference {
        if self.references.is_some() {
            self.last_reference
        } else {
            Reference::Untracked
        }
    }

    /// Whether `hold_quantizer` holds a frame at its quantizer: at a constant rate where the
    /// release takes a new target with a picture. A constant-quantizer session is cleaned up
    /// through its own quality instead (`pipeline::decide_constant_quality`): a per-picture
    /// quantizer (`use_qp_file`) drops the library's key-frame and layer offsets from every
    /// picture it names, and a cleanup key frame held that way came out at 49.6 dB where the
    /// session's own key frame at the paint-over quality reached 61.0.
    pub fn holds_quantizer(&self) -> bool {
        self.rate.cbr && HAS_EVENTS
    }

    /// The quality index the rate control last coded a frame at, held frames aside. A session that
    /// holds a band (`band_size`) says none: a still superblock is skipped whatever the quantizer,
    /// which runs finer with every such frame and so says nothing of the picture. Read as finer
    /// than the refresh, it left 1080p text at 8 Mbit/s with no cleanup, at 25.9 dB.
    pub fn last_quality(&self) -> Option<u32> {
        self.last_quality.filter(|_| self.band_size().is_none())
    }

    /// Leave frame `frame_id` and every frame after it out of the predictions where the session
    /// names its references; refused otherwise, so the caller codes a key frame.
    pub fn invalidate_reference(&mut self, frame_id: u16) -> bool {
        let Some(references) = self.references.as_mut() else {
            return false;
        };
        references.invalidate(frame_id);
        true
    }

    /// Every consumer holds frame `frame_id`, or where not `held` was sent it
    /// (`ReferenceSlots::acknowledge`), where the session names its references.
    pub fn acknowledge_reference(&mut self, frame_id: u16, held: bool) {
        if let Some(references) = self.references.as_mut() {
            references.acknowledge(frame_id, held);
        }
    }

    /// Mark the blocks of the next picture, in raster order, that held still and are clean
    /// (`BlockLedger::constant`): the library copies only the other blocks, and those changed
    /// since its buffer last held the picture, into the buffers it codes from
    /// (`EbBufferHeaderType.constant_blocks`), and at a constant quantizer codes a superblock
    /// of them as a zero-motion skip without analysis (`constant_blocks_skip`), which only a
    /// session that names no references takes (a loss is answered with a key frame there), and
    /// only once the superblock's blocks have been constant since the picture it copies, which a
    /// layered structure does not always make the frame before. A constant rate
    /// leaves its mode decision to find the skips: its refresh of a still picture at a finer
    /// quantizer runs through the blocks a map would hold. An empty slice marks none.
    pub fn constant_blocks(&mut self, constant: &[bool]) {
        let blocks = self.planes.width.div_ceil(16) * self.planes.height.div_ceil(16);
        self.constant.clear();
        if constant.len() == blocks && constant.contains(&true) {
            self.constant.extend(constant.iter().map(|&c| u8::from(c)));
        }
    }

    /// Encode the next frame at the quantizer the quality index `crf` selects, leaving the
    /// session's own quantizer for the frame after: the cleanup of a still screen, at a constant
    /// rate, where a held key picture is planned with a raised target (`holds_quantizer`). A
    /// constant-quantizer session codes the frame at its own quantizer.
    /// `band`, the share of the picture from and to in raster order, confines the quantizer to the
    /// 64x64 superblocks it covers, in a predicted frame, where the session holds a band
    /// (`band_size`); the rest is held at the coarsest, which leaves a still one as it stands. An
    /// empty band holds that alone.
    pub fn hold_quantizer(&mut self, crf: u32, band: Option<(f64, f64)>) {
        self.held_band = band.filter(|_| self.band_size().is_some());
        let finer = self.held_band.map_or(0, |_| BAND_FINER);
        self.held = Some(Codec::Av1.quantizer(crf as i32 - finer));
    }

    /// Hold the 16x16 blocks of the next frame that `changed`, in raster order, at the quantizer the
    /// quality index `crf` selects, by the superblocks they lie in, where it holds a band: the
    /// rest of the frame is held at the coarsest, which would code them at that.
    pub fn hold_change(&mut self, crf: u32, changed: &[bool]) {
        let (cols, rows) = (
            self.planes.width.div_ceil(16),
            self.planes.height.div_ceil(16),
        );
        let blocks = &mut self.held_change.1;
        blocks.clear();
        if self.held_band.is_none() || changed.len() != cols * rows {
            return;
        }
        self.held_change.0 = Codec::Av1.quantizer(crf as i32);
        blocks.resize(cols.div_ceil(4) * rows.div_ceil(4), false);
        for (i, _) in changed.iter().enumerate().filter(|(_, changed)| **changed) {
            blocks[i / cols / 4 * cols.div_ceil(4) + i % cols / 4] = true;
        }
    }

    /// The bytes of the last held frame (0 before one), where the session holds a band of a frame
    /// at a quantizer: at a constant rate, through the region map of a library that codes a still
    /// superblock's residual at its region's quantizer (`patches/svtav1`).
    pub fn band_size(&self) -> Option<usize> {
        (cfg!(svtav1_roi_refines) && self.holds_quantizer()).then_some(self.held_bytes)
    }

    /// Point the next picture's events at the region map of a band held at quantizer index
    /// `qindex`, or end the last one's.
    #[cfg(svtav1_roi_refines)]
    fn band_regions(&mut self, band: Option<((f64, f64), u32)>) {
        let regions = &mut *self.regions;
        let Some(((from, to), qindex)) = band else {
            if std::mem::take(&mut regions.set) {
                self.events.regions = (&raw mut regions.none).cast();
            }
            return;
        };
        let blocks = self.planes.width.div_ceil(64) * self.planes.height.div_ceil(64);
        let first = ((from.clamp(0.0, 1.0) * blocks as f64) as usize).min(blocks - 1);
        let last = if to > from {
            ((to.clamp(0.0, 1.0) * blocks as f64).ceil() as usize).clamp(first + 1, blocks)
        } else {
            first
        };
        regions.segments.clear();
        regions.segments.resize(blocks, 0);
        for (segment, _) in regions
            .segments
            .iter_mut()
            .zip(&self.held_change.1)
            .filter(|(_, changed)| **changed)
        {
            *segment = 2;
        }
        regions.segments[first..last].fill(1);
        regions.band.b64_seg_map = regions.segments.as_mut_ptr();
        regions.band.seg_qp[..3].copy_from_slice(
            &[255, qindex, self.held_change.0].map(|q| (SVT_AV1_ROI_QINDEX + q) as i16),
        );
        regions.band.max_seg_id = if regions.segments.contains(&2) { 2 } else { 1 };
        regions.set = true;
        self.events.regions = (&raw mut regions.band).cast();
    }

    /// The quantizer level a capped constant quantizer forces the next picture at, or 0 for the
    /// sequence's own (`svtav1_sequence_qp`): the quality index `crf` asks for raised by the
    /// peak's offset while it binds, and from the first binding since the encoder opened, any
    /// quality other than the one it opened at, which it would otherwise re-open for. A session
    /// that never binds forces none and codes as an uncapped one.
    ///
    /// A forced picture takes none of the library's key-frame or layer offsets, which code its own
    /// pictures finer than their quality says, and the shortfall grows with how far finer than the
    /// session's the quality asked for stands: a refresh of a 320x240 page of text the peak left at
    /// the coarsest quantizer came to 39.3 dB forced at its quality three steps finer, where the
    /// uncapped session stood at 42.9, and to 43.7 four steps further; the paint-over seven steps
    /// finer reached 46.4 forced four steps further and 51.8 eight steps further, against the
    /// uncapped session's 51.6 from a key frame. So a quality finer than the session's is forced
    /// one step past twice its distance below it, and at the library's own floor rather than
    /// `RTC_MIN_LEVEL`, whose failure is a scroll's and such a picture codes a still page. A forced
    /// picture asks for no constant-block skip (`constant_blocks_skip`): the refresh after a bound
    /// scroll, its still superblocks coded as skips, decoded at 13.7 dB where it decoded at 39.3
    /// without them.
    #[cfg(svtav1_sequence_qp)]
    fn forced_level(&self, crf: u32) -> u32 {
        let Some(peak) = self.peak.filter(|_| self.bound_since_open) else {
            return 0;
        };
        let session = f64::from(self.quality_index);
        let finer = (session - f64::from(crf)).max(0.0);
        if peak.offset <= 0.0
            && finer == 0.0
            && Codec::Av1.quantizer(crf as i32) == self.quality.current
        {
            return 0;
        }
        if finer > 0.0 {
            let index = (session - 2.0 * finer - 1.0 + peak.offset)
                .round()
                .clamp(0.0, 51.0) as i32;
            return vpx_level(Codec::Av1, Codec::Av1.quantizer(index)).max(FORCED_MIN_LEVEL);
        }
        let index = (f64::from(crf) + peak.offset).round().min(51.0) as i32;
        Self::level(Codec::Av1.quantizer(index))
    }

    /// Whether the constant quantizer runs under a peak (`RateSettings::capped`).
    pub fn capped(&self) -> bool {
        self.peak.is_some()
    }

    /// Whether that peak binds the session: its quality stands above the session's.
    pub fn peak_bound(&self) -> bool {
        self.peak.is_some_and(|p| p.offset > 0.0)
    }

    /// Whether the last frame was coded coarser than the session's quality for its peak.
    pub fn coded_capped(&self) -> bool {
        self.last_capped
    }

    /// A tick that codes no frame (`FrameEncoder::idle`): the peak's bucket drains as for an
    /// empty frame.
    pub fn idle(&mut self) {
        if let Some(peak) = self.peak.as_mut() {
            peak.note(0.0, true, 51.0 - f64::from(self.last_crf));
        }
    }

    /// Whether a change of the session's quality re-opens it: until its peak binds, as an
    /// uncapped session does; from then until it next opens, the quality is forced on the
    /// pictures it applies to (`forced_level`).
    pub fn reopens_on_quality(&self) -> bool {
        !(self.peak.is_some() && self.bound_since_open)
    }

    /// Apply a rate or frame-rate change: a new bitrate with the next picture where the library
    /// takes one live, since the VBV it holds spans the same time at any bitrate, and a capped
    /// constant quantizer's new peak beside the library; anything else re-opens the encoder.
    pub fn reconfigure_rate(&mut self, settings: &CaptureSettings) -> Result<(), String> {
        let Some(rate) = self.rate.changed(settings) else {
            return Ok(());
        };
        if let Some(peak) = self.peak.as_mut() {
            peak.follow(
                rate.bitrate_kbps,
                (rate.vbv() / 1000) as i32,
                rate.fps.fps(),
            );
            let reopen = rate.fps != self.rate.fps;
            self.rate = rate;
            return if reopen { self.open() } else { Ok(()) };
        }
        let live = HAS_EVENTS
            && rate.fps == self.rate.fps
            && rate.vbv_multiplier == self.rate.vbv_multiplier
            && rate.bps() <= MAX_BITRATE_BPS;
        self.rate = rate;
        if !live {
            return self.open();
        }
        self.events.target_bit_rate = rate.bps() as u32;
        Ok(())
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
    /// the session's own 8-bit 4:2:0 planes, where its sides are even, as the capture converts
    /// pairs of rows.
    pub fn host_planes(&self) -> Option<PlaneLayout> {
        let p = &self.planes;
        (!p.i444 && p.bit_depth == 8 && p.width.is_multiple_of(2) && p.height.is_multiple_of(2))
            .then_some(PlaneLayout::I420 { bt601: false })
    }

    /// [`Self::encode_host`] for a frame its capture converted in [`Self::host_planes`]'
    /// layout: the library copies the picture in on the calling thread as it is sent, so the
    /// planes are free again once this returns.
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
        let forces = self.peak.is_some() && self.bound_since_open;
        let quality_changed = !self.rate.cbr
            && !forces
            && self
                .quality
                .update(Codec::Av1.quantizer(crf as i32))
                .is_some();
        if quality_changed {
            self.quality_index = crf;
        }
        if quality_changed || (force_idr && !self.fresh && KEYFRAME_BY_REOPEN) {
            self.open()?;
        }
        let converted = match frame {
            HostFrame::Packed {
                pixels,
                stride,
                rgba,
            } => {
                self.planes
                    .convert(pixels, stride, rgba, false, false, self.threads as usize)?;
                None
            }
            HostFrame::Planes(planes) if self.planes.same_layout(planes) => {
                Some(planes.read_pointers())
            }
            HostFrame::Planes(_) => {
                return Err("planes of another layout than the session's".into());
            }
        };
        let pts = self.next_pts;
        if force_idr && let Some(references) = &mut self.references {
            references.owe_key(crate::report::KeyFrameCause::Requested);
        }
        let mut key = force_idr || self.fresh;
        let mut plan = SlotPlan::KEY;
        if let Some(references) = &self.references {
            plan = references.plan(key);
            key = plan.predict_from == 0;
            let anchor = |slot: u8| {
                references
                    .slot(slot)
                    .map_or(0, |(_, held, _)| anchor_id(held))
            };
            let refreshed = |slot: u8| plan.refresh.refreshes(slot);
            let stored = if refreshed(SlotRefresh::GOLDEN | SlotRefresh::ALTREF) {
                anchor_id(references.next_pts())
            } else {
                0
            };
            let kept = [SlotRefresh::GOLDEN, SlotRefresh::ALTREF].map(|slot| {
                if refreshed(slot) {
                    stored
                } else {
                    anchor(slot)
                }
            });
            let from = if key || plan.predict_from == SlotRefresh::LAST {
                0
            } else {
                anchor(plan.predict_from)
            };
            let released = self
                .anchors
                .iter()
                .copied()
                .find(|a| !kept.contains(a) && *a != from);
            self.events.store = stored;
            self.events.predict_from = from;
            let preset = if from != 0 { ANCHOR_PRESET } else { PRESET };
            if preset != self.preset {
                self.events.preset = preset;
                self.preset = preset;
            }
            self.events.clear = if key { 0 } else { released.unwrap_or(0) };
        }
        // A key frame asked for where a band was due goes at the rate control's quality rather than
        // whole at the band's quantizer.
        let mut band = self.held_band.take();
        if key && band.take().is_some() {
            self.held = None;
        }
        #[cfg(svtav1_roi_refines)]
        self.band_regions(band.zip(self.held));
        self.held_change.1.clear();
        #[cfg(svtav1_sequence_qp)]
        let forced = self.forced_level(crf);
        {
            let header = &mut self.input.0;
            header.n_filled_len = header.n_alloc_len;
            header.pts = pts as i64;
            header.flags = 0;
            header.pic_type = if key {
                EB_AV1_KEY_PICTURE
            } else {
                EB_AV1_INVALID_PICTURE
            };
            // Only a patched SVT-AV1 reads a constant-block map (`patches/svtav1`).
            #[cfg(svtav1_constant_blocks)]
            {
                header.constant_blocks = if key || self.held.is_some() || self.constant.is_empty() {
                    ptr::null()
                } else {
                    self.constant.as_ptr()
                };
            }
            #[cfg(svtav1_constant_blocks_skip)]
            {
                #[cfg(svtav1_sequence_qp)]
                let forced_skip_ok = forced == 0;
                #[cfg(not(svtav1_sequence_qp))]
                let forced_skip_ok = true;
                header.constant_blocks_skip =
                    u8::from(!self.rate.cbr && self.references.is_none() && forced_skip_ok);
            }
            #[cfg(svtav1_sequence_qp)]
            {
                header.qp = forced;
            }
        }
        let offset = self.peak.map_or(0.0, |p| p.offset);
        self.last_crf = crf;
        if self.rate.cbr && HAS_EVENTS {
            let held_key = key && self.held.is_some();
            // The held key frame at the open preset; any other at its own, as the references
            // planned it, or the anchor one where the session names none.
            let preset = if held_key {
                Some(KEY_PRESET)
            } else if self.references.is_none() {
                Some(ANCHOR_PRESET)
            } else {
                None
            };
            if let Some(preset) = preset
                && preset != self.preset
            {
                self.events.preset = preset;
                self.preset = preset;
            }
            if held_key || self.restate_target {
                // The rate control takes no quantizer: a held key frame's picture is planned
                // with a target that gives it `HELD_KEY_BUDGET_S` of the session's.
                let factor = if held_key {
                    super::HELD_KEY_BUDGET_S * self.rate.fps.fps()
                } else {
                    1.0
                };
                self.events.target_bit_rate =
                    (self.rate.bps() as f64 * factor.max(1.0)).min(MAX_BITRATE_BPS as f64) as u32;
            }
            self.restate_target = held_key;
        }
        let held = self.held.take().is_some();
        let sent = self.events;
        // The library only reads the picture, and copies it before the call returns: the
        // header names the session's own planes again at once, which a drain at close sends.
        if let Some([y, u, v]) = converted {
            let io = &mut self.input.1;
            (io.luma, io.cb, io.cr) = (y.cast_mut(), u.cast_mut(), v.cast_mut());
        }
        let code = unsafe { send_picture(self.handle, &mut self.input.0, sent) };
        if converted.is_some() {
            let [y, u, v] = self.planes.pointers();
            let io = &mut self.input.1;
            (io.luma, io.cb, io.cr) = (y, u, v);
        }
        self.constant.clear();
        if code != EB_ErrorNone {
            return Err(error("SVT-AV1 refused the frame", code));
        }
        self.events = Events::default();
        self.next_pts += 1;
        self.fresh = false;
        self.pending.push(pts, frame_number as u16);

        let mut output = Vec::new();
        loop {
            let mut packet: *mut EbBufferHeaderType = ptr::null_mut();
            let code = unsafe { svt_av1_enc_get_packet(self.handle, &mut packet, 0) };
            if code == EB_NoErrorEmptyQueue {
                break;
            }
            if code != EB_ErrorNone {
                return Err(error("SVT-AV1 handed out no packet", code));
            }
            let Some(p) = (unsafe { packet.as_ref() }) else {
                break;
            };
            let bytes =
                unsafe { std::slice::from_raw_parts(p.p_buffer, p.n_filled_len as usize) }.to_vec();
            let packet_pts = p.pts.max(0) as u64;
            if held {
                self.held_bytes = bytes.len();
            } else {
                self.last_quality =
                    Some(Codec::Av1.quality_index(u32::from(VPX_QINDEX[(p.qp as usize).min(63)])));
            }
            unsafe { svt_av1_enc_release_out_buffer(&mut packet) };
            let id = self.pending.take(packet_pts).unwrap_or(frame_number as u16);
            let is_key = av1_is_key(&bytes);
            if let Some(peak) = self.peak.as_mut() {
                self.last_capped = offset > 0.0;
                let next = peak.note(bytes.len() as f64 * 8.0, !is_key, 51.0 - f64::from(crf));
                self.bound_since_open |= next > 0.0;
            }
            let mut anchor = 0;
            if let Some(references) = self.references.as_mut() {
                if !is_key && references.shared_anchor(plan) {
                    anchor = FRAME_ANCHOR;
                }
                self.last_reference =
                    references.record(id, if is_key { SlotPlan::KEY } else { plan });
                if is_key {
                    self.anchors.clear();
                }
                self.anchors.retain(|&a| a != sent.clear);
                if sent.store != 0 {
                    self.anchors.push(sent.store);
                }
            }
            if !self.omit_headers {
                output.reserve(VIDEO_HEADER_LEN + bytes.len());
                push_video_header(
                    &mut output,
                    Codec::Av1,
                    frame_type_from_key(is_key) | anchor,
                    id,
                    0,
                    self.planes.width as u16,
                    self.planes.height as u16,
                    self.last_reference(),
                );
            }
            output.extend_from_slice(&bytes);
            if self.pending.is_empty() {
                break;
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(svtav1_sequence_qp)]
    use crate::encoders::codec::{FRAME_DELTA, parse_video_type};

    /// A session let go before its first frame closes.
    #[test]
    fn a_session_let_go_before_its_first_frame_closes() {
        let (done, closed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let settings = CaptureSettings {
                width: 64,
                height: 64,
                target_fps: 30.0,
                codec: Codec::Av1,
                ..Default::default()
            };
            drop(SvtAv1Encoder::new(&settings, false).expect("session"));
            let _ = done.send(());
        });
        assert!(
            closed
                .recv_timeout(std::time::Duration::from_secs(30))
                .is_ok(),
            "the release never returned"
        );
    }

    /// The blocks marked constant are copied no more and, at a constant quantizer, coded as skips
    /// without analysis: a still screen's stream comes out within a few bytes of the one the
    /// mode decision codes, the GLOBALMV skip costing a bit more than its own skip, and decodes
    /// to the same picture.
    #[test]
    #[cfg(svtav1_constant_blocks_skip)]
    fn constant_blocks_code_a_still_screen_as_skips() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (320usize, 240usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_crf: 25,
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
        let mut plain = SvtAv1Encoder::new(&settings, false).expect("session");
        let mut mapped = SvtAv1Encoder::new(&settings, false).expect("session");
        let mut plain_dec = VideoDecoder::new(Codec::Av1).expect("decoder");
        let mut mapped_dec = VideoDecoder::new(Codec::Av1).expect("decoder");
        let blocks = w.div_ceil(16) * h.div_ceil(16);
        let (mut plain_bytes, mut mapped_bytes) = (0, 0);
        for n in 0..6u64 {
            let a = plain
                .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                .expect("encode");
            mapped.constant_blocks(&vec![true; blocks]);
            let b = mapped
                .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                .expect("encode");
            plain_bytes += a.len();
            mapped_bytes += b.len();
            assert!(plain_dec.decode(&a[VIDEO_HEADER_LEN..]).expect("decode"));
            assert!(mapped_dec.decode(&b[VIDEO_HEADER_LEN..]).expect("decode"));
        }
        assert!(
            mapped_bytes <= plain_bytes + 64,
            "{mapped_bytes} bytes with the map, {plain_bytes} without"
        );
        let (pa, pb) = (
            plain_dec.frame().expect("picture"),
            mapped_dec.frame().expect("picture"),
        );
        let distance =
            pa.y.chunks(pa.y_stride)
                .zip(pb.y.chunks(pb.y_stride))
                .take(h)
                .flat_map(|(ra, rb)| {
                    ra[..w]
                        .iter()
                        .zip(&rb[..w])
                        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).abs())
                })
                .sum::<f64>()
                / (w * h) as f64;
        assert!(
            distance < 0.5,
            "the pictures differ by {distance} luma levels on average"
        );
    }

    /// A still screen whose size cuts superblocks, then a change in the cut ones: the skip leaves
    /// a superblock the picture's edge cuts to the mode decision, which codes it in blocks the
    /// format has there. Every frame decodes, and the last picture's luma is as close to the one
    /// coded without the map, over the rows the edge cuts, as two encodes of a page are.
    #[test]
    #[cfg(svtav1_constant_blocks_skip)]
    fn constant_blocks_at_a_cut_edge_decode_to_the_picture() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        for (w, h) in [(160usize, 96usize), (1280, 720), (1440, 900), (1920, 1080)] {
            let settings = CaptureSettings {
                width: w as i32,
                height: h as i32,
                target_fps: 30.0,
                codec: Codec::Av1,
                video_crf: 25,
                ..Default::default()
            };
            let mut bgra = vec![0u8; w * h * 4];
            for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i % w, i / w);
                let text = (x / 7 + y / 11) % 3 == 0 && x % 7 < 5 && y % 11 < 8;
                px.copy_from_slice(if text {
                    &[30, 60, 200, 255]
                } else {
                    &[225, 235, 215, 255]
                });
            }
            let cols = w.div_ceil(16);
            let mut plain = SvtAv1Encoder::new(&settings, false).expect("session");
            let mut mapped = SvtAv1Encoder::new(&settings, false).expect("session");
            let mut plain_dec = VideoDecoder::new(Codec::Av1).expect("decoder");
            let mut mapped_dec = VideoDecoder::new(Codec::Av1).expect("decoder");
            for n in 0..14u64 {
                // Ten still frames, then a mark in the last rows that each frame redraws
                let changes = n >= 10;
                if changes {
                    for y in h - 10..h - 2 {
                        for x in 0..48 {
                            let on = (x + y * 3 + n as usize) % 5 < 2;
                            let at = (y * w + x) * 4;
                            let mark = if on { [20, 20, 20] } else { [250, 200, 90] };
                            bgra[at..at + 3].copy_from_slice(&mark);
                        }
                    }
                }
                let constant: Vec<bool> = (0..h.div_ceil(16))
                    .flat_map(|by| (0..cols).map(move |bx| (bx, by)))
                    .map(|(bx, by)| n > 0 && !(changes && bx < 3 && (by + 1) * 16 > h - 10))
                    .collect();
                mapped.constant_blocks(&constant);
                let a = plain
                    .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                    .expect("encode");
                let b = mapped
                    .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                    .expect("encode");
                assert!(plain_dec.decode(&a[VIDEO_HEADER_LEN..]).expect("decode"));
                let decoded = mapped_dec.decode(&b[VIDEO_HEADER_LEN..]);
                assert!(
                    matches!(decoded, Ok(true)),
                    "{w}x{h} frame {n}: {decoded:?}"
                );
            }
            let (pa, pb) = (
                plain_dec.frame().expect("picture"),
                mapped_dec.frame().expect("picture"),
            );
            let edge = h / 64 * 64;
            let distance = (edge..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .map(|(x, y)| pa.y[y * pa.y_stride + x].abs_diff(pb.y[y * pb.y_stride + x]))
                .fold((0u64, 0u8), |(sum, max), d| {
                    (sum + u64::from(d), max.max(d))
                });
            let average = distance.0 as f64 / (w * (h - edge)) as f64;
            assert!(
                average < 1.0 && distance.1 < 60,
                "{w}x{h}: the rows the edge cuts differ by {average:.2} luma levels on average \
                 and {} at most",
                distance.1
            );
        }
    }

    /// A mark that appears in whole superblocks, holds still a frame, and is then marked constant,
    /// as the ledger marks it once it is still and clean: the layered structure predicts some
    /// frames from pictures older than the mark, and the skip has to wait until the blocks have
    /// been constant since the picture it copies. Every frame decodes to the mark, not to what
    /// was there before it.
    #[test]
    #[cfg(svtav1_constant_blocks_skip)]
    fn constant_blocks_never_bring_back_what_changed() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        let (w, h) = (320usize, 256usize);
        let settings = CaptureSettings {
            width: w as i32,
            height: h as i32,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_crf: 25,
            ..Default::default()
        };
        let cols = w / 16;
        // Every phase of the structure, so the mark lands on each layer
        for appears in 8..16u64 {
            let mut bgra = vec![220u8; w * h * 4];
            let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
            let mut dec = VideoDecoder::new(Codec::Av1).expect("decoder");
            for n in 0..appears + 10 {
                if n == appears {
                    for y in 72..120 {
                        bgra[(y * w + 72) * 4..(y * w + 120) * 4].fill(20);
                    }
                }
                let constant: Vec<bool> = (0..h / 16)
                    .flat_map(|by| (0..cols).map(move |bx| (bx, by)))
                    .map(|(bx, by)| {
                        let marked = (4..8).contains(&bx) && (4..8).contains(&by);
                        n > 0 && !(marked && (n == appears || n == appears + 1))
                    })
                    .collect();
                enc.constant_blocks(&constant);
                let out = enc
                    .encode_host(&bgra, w * 4, false, n, 25, n == 0)
                    .expect("encode");
                assert!(dec.decode(&out[VIDEO_HEADER_LEN..]).expect("decode"));
                let got = dec.frame().expect("picture");
                let luma = got.y[96 * got.y_stride + 96];
                assert!(
                    if n < appears { luma > 160 } else { luma < 90 },
                    "the mark of frame {appears} decodes as luma {luma} in frame {n}"
                );
            }
        }
    }

    /// A box that changes every frame beside blocks marked constant, at a size no superblock
    /// divides: the library's partial copy merges the active blocks and the partial edge blocks
    /// into runs, clipping the chroma rows it copies to the planes, and at a constant quantizer
    /// the skip leaves the superblocks the box touches coded. Under a constant rate the copy runs
    /// alone. Either way the box and the still screen decode as close to the source as without
    /// the map.
    #[test]
    #[cfg(svtav1_constant_blocks)]
    fn constant_blocks_leave_a_change_beside_them_coded() {
        use super::super::mixed_screen;
        for cbr in [false, true] {
            let settings = CaptureSettings {
                width: mixed_screen::W as i32,
                height: mixed_screen::H as i32,
                target_fps: 30.0,
                codec: Codec::Av1,
                video_crf: 25,
                video_cbr_mode: cbr,
                video_bitrate_kbps: 4000,
                ..Default::default()
            };
            let mut plain = SvtAv1Encoder::new(&settings, false).expect("session");
            let mut mapped = SvtAv1Encoder::new(&settings, false).expect("session");
            mixed_screen::assert_decodes_alike(
                Codec::Av1,
                if cbr {
                    "constant rate"
                } else {
                    "constant quantizer"
                },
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
    }

    /// The library is configured at the capture's rate as the fraction it names, a live change
    /// of rate included.
    #[test]
    fn the_frame_rate_reaches_the_library_as_its_fraction() {
        for (num, den) in [(60000u32, 1001u32), (120000, 1001), (144000, 1001), (60, 1)] {
            let fps = f64::from(num) / f64::from(den);
            let settings = CaptureSettings {
                width: 64,
                height: 64,
                target_fps: fps,
                codec: Codec::Av1,
                video_cbr_mode: true,
                video_bitrate_kbps: 2000,
                ..Default::default()
            };
            let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
            assert_eq!(
                (
                    enc.config.frame_rate_numerator,
                    enc.config.frame_rate_denominator
                ),
                (num, den)
            );
            enc.reconfigure_rate(&CaptureSettings {
                target_fps: 30.0,
                ..settings.clone()
            })
            .expect("30 fps");
            enc.reconfigure_rate(&settings).expect("back");
            assert_eq!(
                (
                    enc.config.frame_rate_numerator,
                    enc.config.frame_rate_denominator
                ),
                (num, den)
            );
        }
    }

    /// A constant-rate session that manages its presets opens at `KEY_PRESET`, codes a still
    /// screen's held key frame there, and every other frame, its first key frame included, at its
    /// own.
    #[test]
    fn a_held_key_frame_is_coded_at_the_key_preset_and_no_other_frame_is() {
        if !HAS_EVENTS {
            return;
        }
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_cbr_mode: true,
            video_bitrate_kbps: 2000,
            ..Default::default()
        };
        let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
        assert_eq!(enc.config.enc_mode, KEY_PRESET);
        let frame = vec![0x40u8; 64 * 64 * 4];
        enc.encode_host(&frame, 64 * 4, false, 0, 30, true)
            .expect("first frame");
        assert_ne!(enc.preset, KEY_PRESET, "the first key frame");
        enc.encode_host(&frame, 64 * 4, false, 1, 30, false)
            .expect("a frame");
        assert_ne!(enc.preset, KEY_PRESET);
        enc.hold_quantizer(10, None);
        enc.encode_host(&frame, 64 * 4, false, 2, 30, true)
            .expect("held key frame");
        assert_eq!(enc.preset, KEY_PRESET);
        enc.encode_host(&frame, 64 * 4, false, 3, 30, false)
            .expect("the frame after");
        assert_ne!(enc.preset, KEY_PRESET);
    }

    /// A band of a still page held at a fine quantizer comes to the page in its superblocks and
    /// leaves every other one as it stood, and no map is left on the frame after; a key frame asked
    /// for where a band was due is the rate control's.
    #[test]
    #[cfg(svtav1_roi_refines)]
    fn a_held_band_codes_its_superblocks_alone() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        const W: usize = 640;
        const H: usize = 384;
        let settings = CaptureSettings {
            width: W as i32,
            height: H as i32,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_cbr_mode: true,
            video_bitrate_kbps: 100,
            ..Default::default()
        };
        let page = crate::encoders::scrolled_text(W, H, 0);
        let source = crate::encoders::source_luma(&page, Codec::Av1);
        let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
        let mut dec = VideoDecoder::new(Codec::Av1).expect("decoder");
        let mut n = 0;
        let mut code = |enc: &mut SvtAv1Encoder, key: bool| {
            let data = enc
                .encode_host(&page, W * 4, false, n, 25, key)
                .expect("frame");
            n += 1;
            assert!(dec.decode(&data[VIDEO_HEADER_LEN..]).expect("decode"));
            let pic = dec.frame().expect("picture");
            let luma: Vec<u8> = pic
                .y
                .chunks(pic.y_stride)
                .take(H)
                .flat_map(|row| row[..W].iter().copied())
                .collect();
            (data.len() - VIDEO_HEADER_LEN, luma)
        };
        let off = |a: &[u8], b: &[u8], rows: std::ops::Range<usize>| {
            let (a, b) = (
                &a[rows.start * W..rows.end * W],
                &b[rows.start * W..rows.end * W],
            );
            a.iter()
                .zip(b)
                .map(|(&x, &y)| f64::from(x.abs_diff(y)))
                .sum::<f64>()
                / a.len() as f64
        };
        for t in 0..20 {
            code(&mut enc, t == 0);
        }
        let (_, before) = code(&mut enc, false);
        assert_eq!(enc.band_size(), Some(0), "no frame held yet");
        // The second of the six rows of ten superblocks
        enc.hold_quantizer(10, Some((1.0 / 6.0, 2.0 / 6.0)));
        let (bytes, after) = code(&mut enc, false);
        assert_eq!(enc.band_size(), Some(bytes));
        let (was, is) = (
            off(&before, &source, 64..128),
            off(&after, &source, 64..128),
        );
        assert!(is < 2.0 && is < was / 4.0, "the band: {was:.2} to {is:.2}");
        for rest in [0..56, 136..H] {
            let moved = off(&before, &after, rest);
            assert!(moved < 0.1, "the rest moved by {moved:.3}");
        }
        let (next, _) = code(&mut enc, false);
        assert!(next * 8 < bytes, "{next} bytes after a band of {bytes}");
        enc.hold_quantizer(10, Some((0.0, 1.0)));
        code(&mut enc, true);
        assert_eq!(enc.band_size(), Some(bytes), "the key frame was not held");
    }

    /// What changed in a frame that holds a band elsewhere is coded beside it at the quality
    /// `hold_change` names, where the rest of the frame alone would code it at the coarsest.
    #[test]
    #[cfg(svtav1_roi_refines)]
    fn a_change_beside_a_held_band_is_coded() {
        use crate::webcam::decode::{Decoder as _, VideoDecoder};
        const W: usize = 640;
        const H: usize = 384;
        let settings = CaptureSettings {
            width: W as i32,
            height: H as i32,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_cbr_mode: true,
            video_bitrate_kbps: 1000,
            ..Default::default()
        };
        let mark = (200..232, 400..432);
        let off = |named: bool| {
            let mut page = crate::encoders::scrolled_text(W, H, 0);
            let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
            let mut dec = VideoDecoder::new(Codec::Av1).expect("decoder");
            for n in 0..21 {
                if n == 20 {
                    let text = crate::encoders::scrolled_text(W, H, 5);
                    for y in mark.0.clone() {
                        let row = (y * W + mark.1.start) * 4..(y * W + mark.1.end) * 4;
                        for (to, from) in page[row.clone()].iter_mut().zip(&text[row]) {
                            *to = !from;
                        }
                    }
                    enc.hold_quantizer(10, Some((0.0, 1.0 / 6.0)));
                    if named {
                        let changed: Vec<bool> = (0..(W / 16) * (H / 16))
                            .map(|i| (i % (W / 16), i / (W / 16)))
                            .map(|(x, y)| (12..15).contains(&y) && (25..27).contains(&x))
                            .collect();
                        enc.hold_change(18, &changed);
                    }
                }
                let data = enc
                    .encode_host(&page, W * 4, false, n, 25, n == 0)
                    .expect("frame");
                assert!(dec.decode(&data[VIDEO_HEADER_LEN..]).expect("decode"));
            }
            let source = crate::encoders::source_luma(&page, Codec::Av1);
            let pic = dec.frame().expect("picture");
            let mut sum = 0.0;
            for y in mark.0.clone() {
                for x in mark.1.clone() {
                    sum += f64::from(pic.y[y * pic.y_stride + x].abs_diff(source[y * W + x]));
                }
            }
            sum / (mark.0.len() * mark.1.len()) as f64
        };
        let (coarsest, held) = (off(false), off(true));
        assert!(
            held < 4.0 && held < coarsest / 3.0,
            "{coarsest:.2} to {held:.2}"
        );
    }

    /// A 640x360 session at 30 fps and quality 25, capped at `peak_kbps` where one is given.
    #[cfg(svtav1_sequence_qp)]
    fn scroll_settings(peak_kbps: Option<i32>) -> CaptureSettings {
        let plain = CaptureSettings {
            width: 640,
            height: 360,
            target_fps: 30.0,
            codec: Codec::Av1,
            video_crf: 25,
            ..Default::default()
        };
        match peak_kbps {
            Some(kbps) => CaptureSettings {
                video_bitrate_kbps: kbps,
                video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
                ..plain
            },
            None => plain,
        }
    }

    /// Frame `t` of a 640x360 page of text scrolling a step a frame.
    #[cfg(svtav1_sequence_qp)]
    fn scrolled(t: usize) -> Vec<u8> {
        crate::encoders::scrolled_text(640, 360, t)
    }

    /// The kbps a run of frames of `bits` comes to at 30 fps.
    #[cfg(svtav1_sequence_qp)]
    fn kbps(bits: &[usize]) -> f64 {
        bits.iter().sum::<usize>() as f64 * 30.0 / bits.len() as f64 / 1000.0
    }

    /// A capped constant quantizer under a peak its picture never reaches forces no picture's
    /// quantizer and codes every frame as the uncapped session does, its key frames and a
    /// change of quality among them.
    #[test]
    #[cfg(svtav1_sequence_qp)]
    fn a_capped_quantizer_codes_as_uncapped_under_a_peak_it_never_reaches() {
        let mut plain = SvtAv1Encoder::new(&scroll_settings(None), false).expect("session");
        let mut capped =
            SvtAv1Encoder::new(&scroll_settings(Some(100_000)), false).expect("session");
        assert!(capped.capped() && !plain.capped());
        for t in 0..40 {
            let key = t == 0 || t == 15;
            let (at, crf) = if t < 30 { (t, 25) } else { (30, 18) };
            let a = plain
                .encode_host(&scrolled(at), 640 * 4, false, t as u64, crf, key)
                .unwrap();
            let b = capped
                .encode_host(&scrolled(at), 640 * 4, false, t as u64, crf, key)
                .unwrap();
            assert_eq!(a, b, "frame {t}");
        }
        assert!(!capped.peak_bound(), "bound to a peak it never reached");
    }

    /// A capped constant quantizer holds a scroll its quality codes at twice the peak to the
    /// peak, coding no key frame past the first: once the bucket has drained the first key frame,
    /// the scroll runs within the peak and at no less than nine tenths of it, where the uncapped
    /// session runs at twice it.
    #[test]
    #[cfg(svtav1_sequence_qp)]
    fn a_capped_quantizer_holds_a_scroll_at_its_peak() {
        const FRAMES: usize = 450;
        const SETTLED: usize = 250;
        let run = |settings: &CaptureSettings| {
            let mut enc = SvtAv1Encoder::new(settings, false).expect("session");
            let mut bits = Vec::new();
            let mut capped = false;
            for t in 0..FRAMES {
                let out = enc
                    .encode_host(&scrolled(t), 640 * 4, false, t as u64, 25, t == 0)
                    .unwrap();
                assert!(
                    t == 0 || parse_video_type(out[1]).map(|(_, k)| k) == Some(FRAME_DELTA),
                    "frame {t} is a key frame"
                );
                bits.push((out.len() - VIDEO_HEADER_LEN) * 8);
                capped |= enc.coded_capped();
            }
            (kbps(&bits[SETTLED..]), capped)
        };
        let (uncapped, _) = run(&scroll_settings(None));
        let peak = (uncapped * 0.5) as i32;
        let (held, bound) = run(&scroll_settings(Some(peak)));
        println!("uncapped {uncapped:.0} kbps, capped at {peak} kbps {held:.0} kbps");
        assert!(bound, "the peak never bound");
        assert!(
            (0.9 * f64::from(peak)..=1.1 * f64::from(peak)).contains(&held),
            "the scroll ran at {held:.0} kbps under a {peak} kbps peak"
        );
    }

    /// A capped constant quantizer takes each new peak live, as congestion control steers it: no
    /// key frame, and a scroll after a cut to 60% of what it ran at under the high peak codes
    /// within the lower one.
    #[test]
    #[cfg(svtav1_sequence_qp)]
    fn a_capped_quantizer_moves_its_peak_without_a_key_frame() {
        const CUT: usize = 20;
        const AFTER: usize = 150;
        let mut s = scroll_settings(Some(100_000));
        let mut enc = SvtAv1Encoder::new(&s, false).expect("session");
        let mut bits = Vec::new();
        for t in 0..CUT + AFTER {
            if t == CUT {
                s.video_bitrate_kbps = (kbps(&bits[1..]) * 0.6) as i32;
            }
            enc.reconfigure_rate(&s).expect("rate");
            let out = enc
                .encode_host(&scrolled(t), 640 * 4, false, t as u64, 25, t == 0)
                .unwrap();
            assert!(
                t == 0 || parse_video_type(out[1]).map(|(_, k)| k) == Some(FRAME_DELTA),
                "frame {t} is a key frame"
            );
            bits.push((out.len() - VIDEO_HEADER_LEN) * 8);
        }
        let after = kbps(&bits[CUT + 10..]);
        assert!(
            after <= 1.1 * f64::from(s.video_bitrate_kbps),
            "the scroll ran at {after:.0} kbps under a {} kbps peak",
            s.video_bitrate_kbps
        );
    }

    /// Sessions opened and closed on many threads at once each encode their frame.
    #[test]
    fn sessions_open_and_close_on_many_threads_at_once() {
        let settings = CaptureSettings {
            width: 64,
            height: 64,
            target_fps: 30.0,
            codec: Codec::Av1,
            ..Default::default()
        };
        let frame = vec![0u8; 64 * 64 * 4];
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for n in 0..4 {
                        let mut enc = SvtAv1Encoder::new(&settings, false).expect("session");
                        enc.encode_host(&frame, 64 * 4, false, n, 30, true)
                            .expect("frame");
                    }
                });
            }
        });
    }
}
