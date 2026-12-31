/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Frame-processing policy shared by the two capture backends. It lives in its own module for one
//! reason: the Wayland path (dmabuf, compositor damage) and the X11 path (host-ARGB, stripe-hash
//! damage) capture pixels in completely different ways, but a viewer must never be able to tell
//! which one produced a frame — a paint-over refresh or a recovery keyframe has to behave
//! identically either way. Keeping the decision logic here, source-agnostic, is what guarantees it.

use crate::CaptureSettings;
use crate::capturer::{Changed, Payload};
use crate::encoders::reference::Reference;
use crate::encoders::session::{HostPlanes, PlaneLayout};
use crate::encoders::software::{
    EncodedStripe, StripeState, acknowledge_reference, encode_cpu_from, held_input,
    invalidate_reference, release_input, stripes_held_still, stripes_in_burst,
};
use crate::encoders::{self, Codec, FineRate, FrameEncoder, FrameSource};
use crate::geometry::{Physical, Rectangle};
use std::sync::Arc;

/// How much of a frame changed since the frame before it, as far as its capture can tell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Damage {
    /// Nothing changed.
    None,
    /// This fraction of the frame's area changed, in `(0, 1]`.
    Area(f32),
    /// Something changed, and the capture cannot say how much (NvFBC's new-frame report).
    Unknown,
}

/// A change covering at most this fraction of the frame is small: it does not count as motion
/// toward the low-motion cleanup.
const SMALL_AREA: f32 = 1.0 / 16.0;

/// How much of a screen a change of unknown extent counts for toward a key-frame cleanup, from
/// the third frame of a run of changed frames on: sustained motion, where an isolated change
/// (a caret, a clock, a keystroke) counts for nothing.
const UNKNOWN_MASS: f32 = 1.0 / 16.0;
const UNKNOWN_RUN: u32 = 3;

/// The change since the last key-frame cleanup, in screens, past which a region still for
/// `KEY_STILL_TRIGGERS` trigger periods is cleaned up by a key frame.
const KEY_CLEANUP_MASS: f32 = 0.5;

/// The trigger periods a region holds still before its key-frame cleanup.
const KEY_STILL_TRIGGERS: u32 = 4;

/// A region that keeps changing is still due a cleanup once this many trigger periods passed
/// since it first changed, where at most a quarter of its frames carry more than a small change,
/// on an average over as many frames (`StripeState::motion`), so the motion that went before
/// (a scroll) ages out of it while a caret blinks.
const LOW_MOTION_TRIGGERS: u32 = 4;
pub(crate) const LOW_MOTION_SHARE: f32 = 0.25;

/// A constant-rate cleanup that runs through the rate control keeps the frames flowing until the
/// rate control codes the region at the paint-over quantizer or finer in a frame under this share
/// of the frame budget: it has nothing left to refine.
const CONVERGED_SHARE: f64 = 0.25;

/// Trigger periods of such small frames at a quantizer still coarser than the paint-over one after
/// which the rate control counts as stalled: it stopped refining short of the paint-over quality,
/// as NVENC's does at 2 Mbit/s at 1080p.
const STALL_TRIGGERS: u32 = 2;

/// Seconds a constant-rate cleanup through the rate control flows at most.
const CONVERGE_S: f64 = 10.0;

/// How many times the rate a cleanup through the rate control ran at the stream's rate rises to
/// before a still region that cleanup ended in is due another (`StripeState::rate_rose`).
const CLEANUP_RATE_RISE: f64 = 2.0;

/// Frame budgets the rate control's frames of a still screen exceed for a trigger period when it
/// is pinned at its coarsest quantizer, refining nothing within the rate: NVENC's H.264 codes a
/// still screen of texture at 0.1 Mbit/s at 1080p in 3.3 kB frames, 16 budgets, at quantizer 51,
/// where at 2 Mbit/s single frames after a change reach 4.5 budgets.
const OVERSHOOT_BUDGETS: f64 = 2.0;

/// Bytes a slice that refines nothing comes to at most: a frame of x264's four slices skipping
/// every block takes 61 to 66 at 720p and 1080p with the wire header, a third of the budget at
/// 0.1 Mbit/s, so never a small frame.
pub(crate) const EMPTY_SLICE_BYTES: usize = 32;

/// Seconds of such frames after which a constant-rate cleanup through x264 ends: x264 keeps its
/// quantizer on a screen that does not change, and at 0.1 Mbit/s refines one in frames as far
/// as 2.4 s apart. A session that holds no quantizer and measures nothing ends the same way
/// once its frames at its coarsest have kept the size of the one before as long
/// (`SAME_FRAME_SHARE`).
pub(crate) const EMPTY_S: f64 = 3.0;

/// The share of the frame before it within which a frame of a still screen codes nothing new,
/// and the quality index from which its rate control sits at its coarsest: at 0.1 Mbit/s at
/// 1080p libvpx's VP9 frames are 266 bytes each at index 51, or 220-221 at 46-47, and x265's
/// 224 at 50-51, its strict constant rate padding them with filler, while the picture stays
/// level, so never small against the 208-byte budget. From 1 Mbit/s their rate controls code a
/// still screen at 36 and finer, x265's padded frames again of one size while it refines.
const SAME_FRAME_SHARE: f64 = 0.125;
const SAME_FRAME_QUALITY: u32 = 45;

/// `SAME_FRAME_SHARE` for AMD's VCN (`EncoderQuality::fine`), which says no quantizer: it pads the
/// frames of a still screen it is done with, most of them within 3 % of each other, and those it
/// still refines one in at a low frame rate can be as close as 6.5 %.
const SAME_FINE_FRAME_SHARE: f64 = 0.05;

/// The same for a session that holds no quantizer but says the one it codes at or measures its
/// pictures, which has no refresh to fall back to and ends its cleanup at the paint-over
/// quantizer or once the picture stops improving: at 2 Mbit/s at 1080p x265's rate control
/// refines a screen of text by 0.7 dB a second, still short of that quality after ten. A band
/// sweep runs this long at most too.
pub const REFINE_S: f64 = 30.0;

/// Seconds the finest quantizer such a session has coded the still screen at stands before its
/// rate control counts as done with the picture, where the session says its quantizer and does
/// not measure: at 0.25 Mbit/s at 1080p x265 takes a step finer every 2 to 8 s for a tenth of
/// a dB a second, and libvpx's VP9 one every 6 s after its first ten, each for all of `REFINE_S`
/// at the full rate, where at 2 Mbit/s x265 takes one every 2 s for its first twenty.
const LEVEL_S: f64 = 4.0;

/// Where the encoder holds a band of the picture (`EncoderQuality::band`), the refresh that
/// falls back from a constant-rate cleanup sweeps the picture a band a frame in raster order,
/// the first `FIRST_BAND` of it and each next sized from the bytes of the last to
/// `BAND_BUDGETS` frame budgets, so the stream keeps its rate: a whole refresh at the
/// paint-over quantizer is 86 budgets of text at 2 Mbit/s at 1080p and queues for 240 ms on a
/// 12 Mbit/s link.
const FIRST_BAND: f64 = 1.0 / 64.0;

/// The least share of the picture a band covers. A band that small costs next to nothing, so a
/// held frame of one that comes out past its budget is the rest of the frame's cost.
const LEAST_BAND: f64 = 1.0 / 4096.0;

/// The share of a sweep's frames left that the rest of the picture may take at a quantizer step
/// finer before the sweep steps finer: room for the bands' cost to vary down the picture.
const SWEEP_FINER_SHARE: f64 = 0.8;
const BAND_BUDGETS: f64 = 1.0;

impl Damage {
    /// The damage a set of rectangles on a `width` x `height` frame reports: their summed area,
    /// clipped to the frame, overlaps counted twice.
    pub fn of_rects<'a>(
        rects: impl IntoIterator<Item = &'a Rectangle<i32, Physical>>,
        width: i32,
        height: i32,
    ) -> Self {
        let frame = f64::from(width.max(1)) * f64::from(height.max(1));
        let mut area = 0f64;
        for r in rects {
            let w = (r.loc.x + r.size.w).min(width) - r.loc.x.max(0);
            let h = (r.loc.y + r.size.h).min(height) - r.loc.y.max(0);
            if w > 0 && h > 0 {
                area += f64::from(w) * f64::from(h);
            }
        }
        if area > 0.0 {
            Damage::Area((area / frame).min(1.0) as f32)
        } else {
            Damage::None
        }
    }

    /// Whether anything changed.
    pub fn is_dirty(self) -> bool {
        self != Damage::None
    }

    /// Whether the change is more than a small one, so the frame counts as motion.
    pub(crate) fn is_motion(self) -> bool {
        match self {
            Damage::None => false,
            Damage::Area(f) => f > SMALL_AREA,
            Damage::Unknown => true,
        }
    }
}

/// What the cleanup policy decided for one region's frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cleanup {
    None,
    /// Refresh predicted from the picture the client holds, at the paint-over quantizer.
    Refresh,
    /// Key frame at the paint-over quantizer.
    Key,
}

/// The still-screen cleanup of one region (a whole frame, or a stripe): track how long and how
/// much it has been changing, and say when it is due a cleanup and of which kind. `keys` false
/// (JPEG, whose every stripe is a picture of its own, and a constant-rate session cleaned up
/// through its rate control) never answers `Cleanup::Key`.
///
/// Static is read from the content (`damage`), never from what was sent, so a stream that
/// encodes every frame (Turbo) sees the screen go still exactly like one that sends only changes.
/// The cleanup comes in two steps. A region that changed is refreshed once it has held still for
/// `trigger` frames: a frame predicted from the picture the client holds, which re-codes only
/// what changed. Once the change since the last key-frame cleanup adds up to
/// `KEY_CLEANUP_MASS` of a screen and the region has held still for `KEY_STILL_TRIGGERS` trigger
/// periods, it is cleaned up by a key frame, which leaves nothing of the motion behind and
/// resynchronizes every viewer, but costs a whole picture: so it waits for a screen still long
/// enough that the user is reading it, and a caret or a clock, which change little, never pays
/// for one. Nor does a region whose block ledger refined all but `KEY_CLEANUP_MASS` of it since
/// the change (`BlockLedger::unrefined_share`): a video stopping beside text the ledger held
/// clean was keyed at 99 frame budgets at 1080p and 8 Mbit/s, into a picture 2.4 dB worse than
/// the refined one it replaced. A region that keeps changing never holds still, so once `LOW_MOTION_TRIGGERS`
/// trigger periods have passed since it first changed and at most a quarter of its recent frames
/// carried more than a small change (a blinking caret, a ticking clock) it is cleaned up then,
/// by a key frame when the change adds up to one.
///
/// `improves` false (the paint-over is off, or a constant rate already codes the region finer)
/// keeps the bookkeeping and answers `Cleanup::None`, and a cleanup that falls due then restarts
/// the count of frames since the region first changed: the region is clean, so those frames are
/// no low motion, and counted, they would have the first frame of the next large change keyed,
/// the whole picture at the paint-over quantizer the moment a window opens. `now` false (a
/// stripe whose cleanup is staggered to a later frame) answers `Cleanup::None` and leaves the
/// cleanup pending. `start` is the still frames a refresh after motion waits for: `trigger`, or
/// one where the refresh runs through the rate control (`refresh_start`).
pub fn cleanup_due(
    st: &mut StripeState,
    trigger: u32,
    start: u32,
    improves: bool,
    now: bool,
    keys: bool,
    damage: Damage,
) -> Cleanup {
    if damage.is_dirty() {
        st.dirty_run = st.dirty_run.saturating_add(1);
        st.no_motion_frame_count = 0;
        st.paint_over_sent = false;
        if damage.is_motion() {
            st.rate_rerun = false;
            st.cleanup_kbps = 0;
            st.cleanup_kbit = 0.0;
        }
        st.moved |= damage.is_motion();
        st.change_mass += match damage {
            Damage::Area(f) => f,
            _ if st.dirty_run >= UNKNOWN_RUN => UNKNOWN_MASS,
            _ => 0.0,
        };
    } else {
        st.dirty_run = 0;
        st.no_motion_frame_count = st.no_motion_frame_count.saturating_add(1);
    }
    if !st.paint_over_sent {
        st.unclean_frames = st.unclean_frames.saturating_add(1);
    }
    st.motion = recent_motion(st.motion, trigger.max(1), damage.is_motion());
    let due = due_cleanup(
        st,
        trigger.max(1),
        start,
        keys,
        st.no_motion_frame_count,
        st.unclean_frames,
        st.motion,
    );
    if due == Cleanup::None {
        return Cleanup::None;
    }
    if !improves {
        st.unclean_frames = 0;
        return Cleanup::None;
    }
    if !now {
        return Cleanup::None;
    }
    st.paint_over_sent = true;
    st.moved = false;
    st.unclean_frames = 0;
    st.cleanup_keyed = due == Cleanup::Key;
    if due == Cleanup::Key {
        st.change_mass = 0.0;
    }
    due
}

impl StripeState {
    /// A consumer lost a frame of this region's stream (`invalidate_reference`). A cleanup already
    /// sent may be among the frames it lost, and the frame predicting past them is coded at the
    /// stream's own quality, from whatever frame is left to predict from: over a gate that held a
    /// low frame rate's frames back on a long path, the anchor, seconds old, whose picture shows
    /// through the recovery as a ghost. A region that was clean is due its cleanup again, of the
    /// kind it lost (a key frame clears what the anchor left), or the picture would stay as the
    /// loss left it until the region next changes. The blocks refined beside motion are due again
    /// once a frame does without them (`BlockLedger::predicted`), not with the report.
    pub fn lost_frame(&mut self) {
        if self.paint_over_sent {
            self.paint_over_sent = false;
            self.settled = false;
            self.sweep = None;
            self.h264_burst_frames_remaining = 0;
            if self.cleanup_keyed {
                self.change_mass = self.change_mass.max(KEY_CLEANUP_MASS);
            }
        }
    }

    /// A cleanup through the rate control starts, of `frames` at `kbps` and `fps`, on a picture it
    /// has not refined yet, or once more on one it has (`again`).
    pub fn begin_cleanup(&mut self, frames: i32, kbps: i32, fps: f64, again: bool) {
        self.h264_burst_frames_remaining = frames;
        self.cleanup_frames = frames;
        self.cleanup_fps = fps.max(1.0);
        self.cleanup_kbps = kbps;
        if !again {
            self.cleanup_kbit = 0.0;
        }
    }

    /// A frame of a cleanup through the rate control went by with the stream at `kbps` and `fps`.
    pub fn cleanup_frame(&mut self, kbps: i32, fps: f64) {
        if self.cleanup_fps > 0.0 && self.cleanup_kbps > 0 {
            self.cleanup_kbps = self.cleanup_kbps.min(kbps.max(1));
            self.cleanup_kbit += f64::from(kbps) / fps.max(1.0);
        }
    }

    /// A still region's frame came out as a key frame, coded at the rate control's own quality,
    /// whoever asked for it or none did (x264 codes one where no frame its consumers hold is left
    /// to predict from). It replaced the picture the cleanup had refined, so a cleanup running
    /// through the rate control has its whole time again and has spent nothing, and one that ended
    /// is due again. The cleanup's own first frame starts it no differently.
    pub fn key_coded(&mut self, kbps: i32) {
        if self.h264_burst_frames_remaining > 0 && self.cleanup_fps > 0.0 && self.sweep.is_none() {
            self.begin_cleanup(self.cleanup_frames, kbps, self.cleanup_fps, false);
            self.idle_frames = 0;
            self.fine_frames = 0;
        } else {
            self.lost_frame();
        }
    }

    /// The stream's constant rate rose to `kbps` (`X11Pipeline::update_rate`). A cleanup through
    /// the rate control has its whole time again at `CLEANUP_RATE_RISE` times the lowest rate it
    /// came to: one still running goes on for as long, and one that ended runs again on the region's
    /// next still frame (`rate_rerun`), through the rate control as before and without a key frame.
    /// It ended on what the lower rate had made of the picture, and a region that holds still arms
    /// no other. x264's cleanup of dense text at 1080p under a target of 1 Mbit/s ended at 25 dB,
    /// and the page held that once the target came back to 8. It held 20 where the cleanup had begun
    /// at 8 for half a second, and 44 to 48 where its time ran out as the target climbed. The key
    /// frame a cleanup ends on where the rate control cannot refine (`EncoderQuality::ends_on_key`)
    /// is no better: radeonsi's left a page of text at 720p at 25 to 34 dB under 1 Mbit/s.
    ///
    /// A picture that had half of what a whole cleanup spends at `kbps` is left as it is, so a rate
    /// that comes and goes does not keep a still screen encoding.
    pub fn rate_rose(&mut self, kbps: i32) {
        let running = self.h264_burst_frames_remaining > 0;
        if self.cleanup_kbps <= 0 || (running && self.cleanup_fps <= 0.0) {
            return;
        }
        if self.sweep.is_some() {
            self.cleanup_kbps = self.cleanup_kbps.max(kbps);
            return;
        }
        let whole = f64::from(kbps) * f64::from(self.cleanup_frames) / self.cleanup_fps.max(1.0);
        if f64::from(kbps) < CLEANUP_RATE_RISE * f64::from(self.cleanup_kbps)
            || whole < CLEANUP_RATE_RISE * self.cleanup_kbit
        {
            return;
        }
        if running {
            self.h264_burst_frames_remaining = self.cleanup_frames;
            self.cleanup_kbps = kbps;
        } else {
            self.rate_rerun = true;
            self.cleanup_kbps = 0;
        }
    }

    /// The region's frames come at `fps`. A cleanup through the rate control runs for seconds and
    /// counts them in frames, so what it has left grows with a capture rate over the one it was
    /// counted at. Congestion control sheds the capture rate on a short link and climbs back by a
    /// quarter a second: a cleanup begun at 6 frames a second was over in 6 s of that climb, before
    /// the target had come back. A capture rate that falls leaves the count, and the cleanup its
    /// longer time at a rate that is short.
    pub fn capture_rate_rose(&mut self, fps: f64) {
        if self.h264_burst_frames_remaining > 0 && self.cleanup_fps > 0.0 && fps > self.cleanup_fps
        {
            let left = f64::from(self.h264_burst_frames_remaining) * fps / self.cleanup_fps;
            self.h264_burst_frames_remaining = left.round() as i32;
            let whole = f64::from(self.cleanup_frames) * fps / self.cleanup_fps;
            self.cleanup_frames = whole.round() as i32;
            self.cleanup_fps = fps;
        }
    }

    /// A frame of this region's stream was withheld (`ReferenceReport::Withheld`). A cleanup
    /// running through the rate control codes past it, its next frames predicting from what the
    /// consumers hold; one that ended or sweeps is due again as after a loss. Started over at each
    /// drop of a rate budget, NVENC's cleanup of a texture at 0.1 Mbit/s never reached the one
    /// held frame that ends it.
    pub fn withheld_frame(&mut self) {
        if self.h264_burst_frames_remaining <= 0 || self.sweep.is_some() {
            self.lost_frame();
        }
    }

    /// Whether this frame codes the region's scheduled key frame, `due` being the schedule's
    /// (`periodic_idr_due`). One that falls due while the region holds still, or changes only a
    /// little, waits for a frame that `moved`: a key frame is coded at the rate control's own
    /// quality, so on a still screen it would throw away the picture the cleanup refined every
    /// interval, where a decoder holding that picture gains nothing from it, and motion coarsens
    /// the picture anyway. A key frame coded for any other reason pays the debt
    /// (`decide_hw_fullframe`).
    pub fn scheduled_key(&mut self, due: bool, moved: bool) -> bool {
        self.key_owed |= due;
        moved && std::mem::take(&mut self.key_owed)
    }

    /// What a report of the consumers does to this region's cleanup (`lost_frame`,
    /// `withheld_frame`).
    pub fn take_report(&mut self, report: crate::encoders::reference::ReferenceReport) {
        use crate::encoders::reference::ReferenceReport;
        match report {
            ReferenceReport::Lost(_) => self.lost_frame(),
            ReferenceReport::Withheld(_) => self.withheld_frame(),
            ReferenceReport::Held(_) | ReferenceReport::Sent(_) => {}
        }
    }
}

/// The share of a region's recent frames that carried more than a small change, `motion` taking
/// in one more frame: an average over `LOW_MOTION_TRIGGERS` trigger periods.
fn recent_motion(motion: f32, trigger: u32, moved: bool) -> f32 {
    motion + (f32::from(u8::from(moved)) - motion) / (trigger * LOW_MOTION_TRIGGERS) as f32
}

/// The cleanup a region is due with `still` frames held still, `unclean` frames since it first
/// changed after its last cleanup, and `motion` the share of its recent frames in motion.
fn due_cleanup(
    st: &StripeState,
    trigger: u32,
    start: u32,
    keys: bool,
    still: u32,
    unclean: u32,
    motion: f32,
) -> Cleanup {
    let low_motion = !st.paint_over_sent
        && unclean >= trigger * LOW_MOTION_TRIGGERS
        && motion <= LOW_MOTION_SHARE;
    if keys
        && st.change_mass >= KEY_CLEANUP_MASS
        && st.ledger.unrefined_share() >= KEY_CLEANUP_MASS
        && (still >= trigger * KEY_STILL_TRIGGERS || low_motion)
    {
        Cleanup::Key
    } else if !st.paint_over_sent && (still >= if st.moved { start } else { trigger } || low_motion)
    {
        Cleanup::Refresh
    } else {
        Cleanup::None
    }
}

/// Whether `cleanup_due` would answer a cleanup for a frame that changed nothing, without moving
/// the bookkeeping: what an idle frame has to know before it skips a region.
pub fn cleanup_pending(
    st: &StripeState,
    trigger: u32,
    start: u32,
    enabled: bool,
    keys: bool,
) -> bool {
    let unclean = st
        .unclean_frames
        .saturating_add(u32::from(!st.paint_over_sent));
    let motion = recent_motion(st.motion, trigger.max(1), false);
    st.rate_rerun
        || enabled
            && due_cleanup(
                st,
                trigger.max(1),
                start,
                keys,
                st.no_motion_frame_count.saturating_add(1),
                unclean,
                motion,
            ) != Cleanup::None
}

/// The still frames a refresh after the region moved waits for (`cleanup_due`'s `start`): a refresh
/// through the rate control (`converges`) is that rate control's own frames, each within its
/// budget, so it starts on the first still frame, where waiting `trigger` frames only left the
/// picture as the motion did; a refresh held at the paint-over quantizer waits for the screen to
/// stay still. A region that changed only a little (a caret, a keystroke) waits `trigger` either
/// way, or a caret blinking on a clean screen would send every frame.
pub fn refresh_start(trigger: u32, converges: bool) -> u32 {
    if converges { 1 } else { trigger.max(1) }
}

/// What an encoder says about the frames it codes, which the cleanup reads: the quality index
/// its rate control last coded a frame at, where it reports one (`FrameEncoder::last_quality`),
/// the bytes of that frame, where it reports them too (`FrameEncoder::last_size`), whether it
/// holds a frame at a quantizer it is asked for (`FrameEncoder::holds_quantizer`), whether a
/// change of its constant quality re-opens it on a key frame (`FrameEncoder::reopens_on_quality`),
/// whether its constant-rate cleanup ends on a key frame (`FrameEncoder::cleans_up_with_key`),
/// where it holds a band of a frame at that quantizer (`FrameEncoder::band_size`), the
/// bytes of its last held frame, where it measures a frame's reconstruction against its
/// source when asked (`FrameEncoder::measures`), the last measurement, and where it took its last
/// frame back for coming out past its cap and coded it again (`FrameEncoder::refit`), how far
/// that frame's held band then reached, or 0 for a frame of its rate control's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EncoderQuality {
    pub last: Option<u32>,
    pub bytes: Option<usize>,
    pub holds: bool,
    pub reopens: bool,
    pub keys: bool,
    pub band: Option<usize>,
    /// The quality steps coarser than the refresh a sweep's first pass is held at, or 0 for one
    /// pass alone (`FrameEncoder::coarse_pass`).
    pub coarse_pass: u32,
    pub measures: bool,
    pub psnr: Option<f32>,
    pub refit: Option<f64>,
    /// Whether it codes a still screen's cleanup frame at the rate its cap runs at
    /// (`FrameEncoder::follows_cap`), so the frame is judged against the cleanup's budget.
    pub follows_cap: bool,
    /// The quantizer steps finer than the paint-over one at which its rate control's frames
    /// come to the paint-over quality (`FrameEncoder::reach_finer`).
    pub finer: u32,
    /// Whether its cleanup through the rate control ends on a key frame held at the paint-over
    /// quantizer (`FrameEncoder::ends_cleanup_on_key`).
    pub ends_on_key: bool,
    /// The least rate its cleanup through the rate control is coded at (`FrameEncoder::fine`).
    pub fine: Option<FineRate>,
}

impl EncoderQuality {
    /// What `encoder` says.
    pub fn of(encoder: &FrameEncoder) -> Self {
        Self {
            last: encoder.last_quality(),
            bytes: encoder.last_size(),
            holds: encoder.holds_quantizer(),
            reopens: encoder.reopens_on_quality(),
            keys: encoder.cleans_up_with_key(),
            band: encoder.band_size(),
            coarse_pass: encoder.coarse_pass(),
            measures: encoder.measures(),
            psnr: encoder.last_psnr(),
            refit: encoder.refit(),
            follows_cap: encoder.follows_cap(),
            finer: encoder.reach_finer(),
            ends_on_key: encoder.ends_cleanup_on_key(),
            fine: encoder.fine(),
        }
    }

    /// Whether a constant-rate cleanup runs through this encoder's rate control: it says the
    /// bytes of its frames, so the cleanup can tell when the rate control has stopped refining
    /// a still screen, and with their quantizer whether that is at the paint-over quality.
    pub fn converges(&self) -> bool {
        self.bytes.is_some()
    }
}

/// Where a rate control that the cleanup runs through stands after its last frame, of `bytes`
/// at quality index `last`, against the paint-over quantizer and `budget` bytes a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Convergence {
    /// Still refining: its last frame carried a share of the budget.
    Refining,
    /// A small frame at the paint-over quantizer or finer: nothing left to refine.
    Converged,
    /// A small frame at a coarser quantizer, or at one the encoder does not say: refining
    /// nothing more this frame.
    Idle,
}

/// Where the rate control stands (`Convergence`).
pub fn convergence(
    last: Option<u32>,
    bytes: Option<usize>,
    paint: u32,
    budget: f64,
) -> Convergence {
    match bytes {
        Some(b) if (b as f64) <= budget * CONVERGED_SHARE => {
            if last.is_some_and(|q| q <= paint) {
                Convergence::Converged
            } else {
                Convergence::Idle
            }
        }
        _ => Convergence::Refining,
    }
}

/// Trigger periods between two measurements of a picture a constant-rate cleanup is refining
/// (`FrameEncoder::last_psnr`), the gain in dB under which one finds the picture level with
/// the one before, and the level measurements in a row after which the rate control is done
/// with it. A rate control that has a whole screen of dense text to refine at 2 Mbit/s at
/// 1080p gains 0.2 dB a second at first, coding a few blocks of it a frame, and one that is
/// done with a screen under 0.06.
const PLATEAU_TRIGGERS: u32 = 4;
const PLATEAU_GAIN_DB: f32 = 0.05;
const PLATEAU_CHECKS: u32 = 2;

/// Seconds of a link at the cleanup's rate a cleanup's frame may take to cross it (`cleanup_cap`):
/// the session's buffer at 8 fps, under the backpressure gate's allowance.
pub(crate) const CLEANUP_FRAME_S: f64 = 0.2;

/// The most a cleanup runs at, in multiples of the session's rate (`cleanup_rate`): a sweep at
/// 8 fps and 500 kbps over a fast path codes bands of two to six budgets.
const CLEANUP_RATE_MAX: i32 = 4;

/// The most a sweep's first pass runs at where another follows it (`coarse_rate`), in multiples of
/// the session's rate: on one thread its 1080p frames still take under 23 ms to code.
const COARSE_RATE_MAX: i32 = 16;

/// What AMD's VCN has to code for a page of text to come to 45 dB, in frames of the finest rate
/// (`EncoderQuality::fine`): 10 to 13 bits a pixel in H.264 and 3 to 4 in HEVC, whatever the size,
/// the rate and the frame rate. A low rate takes longer for it than `CONVERGE_S`.
const FINE_FRAMES: f64 = 45.0;

/// The share of the finest rate (`EncoderQuality::fine`) from which a cleanup is done with its first
/// small frames: AMD's VCN has taken a page of text to 44 dB by then. Once it has settled it would go
/// on at a budget a frame, 20 s of all the path carries for 3 dB more.
const DONE_SHARE: f64 = 0.6;

/// The time a first pass that has more than the session's rate takes to cover the picture
/// (`coarse_steps`), no coarser than that asks. 720p text at 2 Mbit/s over a path of 43 is at 47 dB
/// 0.75 s after it stops, 31 where the pass keeps to `CLEANUP_RATE_MAX` and its coarsest; half the
/// time leaves it at 34 there, and twice it at 21 at 0.6 s against 24.
const COARSE_S: f64 = 0.25;

/// The most quality steps coarser than the paint-over a change beside a band is held at
/// (`change_steps`), which reaches the coarsest quantizers.
const CHANGE_COARSEST: f64 = 40.0;

/// Bytes a frame of the constant-rate target, at `kbps` and `fps`.
pub fn frame_budget(kbps: i32, fps: f64) -> f64 {
    f64::from(kbps.max(1)) * 125.0 / fps.max(1.0)
}

/// The bytes a constant-rate cleanup's frame may come to: the session's own buffer, what its rate
/// control holds a frame to, or `CLEANUP_FRAME_S` of the cleanup's rate (`cleanup_rate`) where that
/// is more. A still screen's frames past what the path carries queue on it, where congestion
/// control reads them as the path falling behind; at 60 fps and 500 kbps NVENC's rate control
/// refines a 1080p page a budget a frame, and now and then mispredicts one at fifty.
fn cleanup_cap(settings: &CaptureSettings) -> usize {
    let vbv = (crate::encoders::vbv_bits(
        (settings.video_bitrate_kbps.max(1) as u32).saturating_mul(1000),
        settings.target_fps,
        settings.keyframe_interval_s,
        settings.video_vbv_multiplier,
    ) / 8) as usize;
    vbv.max((f64::from(cleanup_rate(settings)) * 125.0 * CLEANUP_FRAME_S) as usize)
}

/// The rate (kbps) a constant-rate cleanup's sweep is paced to and its frames capped by: what the
/// path carries (`CaptureSettings::video_link_kbps`), never under the session's rate nor over
/// `CLEANUP_RATE_MAX` times it, and the session's rate where the path's is not known. A still
/// screen's refresh at the paint-over quantizer is many seconds of a low rate (1080p text at
/// 500 kbps, 20 s), which a path faster than the stream carries at once and one near its rate
/// only at that rate.
pub fn cleanup_rate(settings: &CaptureSettings) -> i32 {
    let rate = settings.video_bitrate_kbps.max(1);
    settings
        .video_link_kbps
        .clamp(rate, rate.saturating_mul(CLEANUP_RATE_MAX))
}

/// The least rate (kbps) a cleanup's frames through `encoder`'s rate control are coded at
/// (`EncoderQuality::fine`), each waited out at what the path carries (`coded_rate`): none where the
/// rate control has settled at the cleanup's rate and refines a picture there
/// (`EncoderQuality::ends_on_key`), and none in turbo, which sends every frame and waits none out.
fn coded_finer(settings: &CaptureSettings, encoder: EncoderQuality) -> Option<i32> {
    let fine = encoder.fine.filter(|_| !settings.video_streaming_mode)?;
    let settled = fine.settled_kbps == Some(cleanup_rate(settings));
    (encoder.ends_on_key || !settled).then_some(fine.kbps)
}

/// Whether the small frames of a cleanup coded finer (`coded_finer`) say nothing of the picture yet:
/// under `DONE_SHARE` of the finest rate they leave it short of what the rate control makes of it
/// once it has settled there.
fn settling(settings: &CaptureSettings, encoder: EncoderQuality) -> bool {
    let rate = f64::from(coded_rate(settings, encoder));
    coded_finer(settings, encoder).is_some_and(|fine| rate < DONE_SHARE * f64::from(fine))
        && encoder.fine.is_some_and(|fine| fine.settled_kbps.is_none())
}

/// The rate (kbps) a cleanup's frames through the rate control are coded at: the cleanup's
/// (`cleanup_rate`), or `encoder`'s least (`coded_finer`) where that is more, each frame then waited
/// out at the cleanup's rate (`StripeState::cleanup_debt`) and no longer than `CLEANUP_FRAME_S` of
/// it.
fn coded_rate(settings: &CaptureSettings, encoder: EncoderQuality) -> i32 {
    let rate = cleanup_rate(settings);
    let most = f64::from(rate) * CLEANUP_FRAME_S * settings.target_fps.max(1.0);
    coded_finer(settings, encoder).map_or(rate, |fine| rate.max(fine.min(most as i32)))
}

/// Whether a cleanup through `encoder`'s rate control ends on a key frame held at the paint-over
/// quantizer (`EncoderQuality::ends_on_key`): not where its frames are coded finer (`coded_finer`),
/// which refines the picture at any rate.
fn ends_on_key(settings: &CaptureSettings, encoder: EncoderQuality) -> bool {
    encoder.ends_on_key && coded_finer(settings, encoder).is_none()
}

/// The bytes a cleanup's frame through the rate control may come to: `cleanup_cap`, or
/// `CLEANUP_FRAME_S` of the rate it is coded at (`coded_rate`), which is the rate an encoder that
/// follows its cap takes (`FrameEncoder::follows_cap`).
fn coded_cap(settings: &CaptureSettings, encoder: EncoderQuality) -> usize {
    let bytes = f64::from(coded_rate(settings, encoder)) * 125.0 * CLEANUP_FRAME_S;
    cleanup_cap(settings).max(bytes as usize)
}

/// The rate (kbps) the first pass of a sweep of two is paced to: what the path carries, as
/// `cleanup_rate` but up to `COARSE_RATE_MAX` times the session's.
fn coarse_rate(settings: &CaptureSettings) -> i32 {
    let rate = settings.video_bitrate_kbps.max(1);
    settings
        .video_link_kbps
        .clamp(rate, rate.saturating_mul(COARSE_RATE_MAX))
}

/// The quality steps coarser than the refresh, six a halving, a first pass codes the picture left
/// to it at to stay within `room` bytes, where it comes to `bytes` at the refresh's: one at least,
/// `most` at most.
fn coarse_steps(bytes: f64, room: f64, most: u32) -> u32 {
    ((6.0 * (bytes / room).log2()).ceil().max(1.0) as u32).min(most)
}

/// The quality steps coarser than the paint-over a change of `area` of the picture is held at beside
/// a sweep's band, for half the `pace` bytes a frame has: the rate control has no say in such a
/// frame, and a small video beside a page is one every frame.
fn change_steps(st: &StripeState, area: f64, pace: f64) -> u32 {
    let steps = 6.0 * (st.change_cost * area / (pace / 2.0)).log2();
    steps.ceil().clamp(0.0, CHANGE_COARSEST) as u32
}

/// What a frame's band and the change beside it are to come to (`StripeState::change_held`), where
/// the bands so far say what one does.
fn held_beside(band: f64, change: f64) -> Option<(f64, f64)> {
    (band > 0.0).then_some((band, change))
}

/// The share of the picture the next band of a sweep covers, after one of `size` whose held frame
/// came out at `bytes` (`FIRST_BAND` onward): `BAND_BUDGETS` of `budget`, at most doubling or
/// halving a frame.
fn band_share(size: f64, bytes: Option<usize>, budget: f64) -> f64 {
    let next = match bytes {
        Some(b) if b > 0 => (size * BAND_BUDGETS * budget / b as f64).clamp(size / 2.0, size * 2.0),
        _ => size,
    };
    next.clamp(LEAST_BAND, 1.0)
}

/// One frame of a cleanup that measures the picture it is refining, where the encoder can
/// (`FrameEncoder::measure`): whether this frame is to be measured, one every `period`, and
/// whether the measurement of the last such frame, `psnr`, was the `PLATEAU_CHECKS`th in a
/// row to gain less than `PLATEAU_GAIN_DB` on the one before, the rate control having
/// nothing left to give the picture.
fn plateau(st: &mut StripeState, psnr: Option<f32>, period: u32) -> (bool, bool) {
    if std::mem::take(&mut st.measuring)
        && let Some(now) = psnr
    {
        let level = st
            .measured
            .is_some_and(|before| now - before < PLATEAU_GAIN_DB);
        st.level_checks = if level { st.level_checks + 1 } else { 0 };
        st.measured = Some(now);
    }
    if st.measure_in == 0 {
        st.measure_in = period;
        st.measuring = true;
    } else {
        st.measure_in -= 1;
    }
    (st.measuring, st.level_checks >= PLATEAU_CHECKS)
}

/// Frames a constant-rate cleanup through the rate control flows at most (`CONVERGE_S`).
pub fn converge_frames(settings: &CaptureSettings) -> i32 {
    (CONVERGE_S * settings.target_fps.max(1.0)).round() as i32
}

/// Frames a constant-rate cleanup through a rate control that says its quantizer flows at most,
/// with no refresh to fall back to (`REFINE_S`).
pub fn refine_frames(settings: &CaptureSettings) -> i32 {
    (REFINE_S * settings.target_fps.max(1.0)).round() as i32
}

/// `converge_frames` for the session `encoder` describes (`REFINE_S`), on AMD's VCN at least as many
/// as `FINE_FRAMES` take at the cleanup's rate, or `refine_frames` where its frames are coded finer
/// than the path carries (`coded_finer`): they come out small once the picture is done, and at
/// 500 kbit/s a page of text at 720p takes 20 s to be.
pub fn cleanup_frames(settings: &CaptureSettings, encoder: EncoderQuality) -> i32 {
    let silent = encoder.last.is_none() && !encoder.measures;
    let longest = refine_frames(settings);
    if encoder.holds || (silent && coded_finer(settings, encoder).is_none()) {
        let least = encoder.fine.map_or(0.0, |fine| {
            FINE_FRAMES * f64::from(fine.kbps) / f64::from(cleanup_rate(settings))
        });
        converge_frames(settings).max(least as i32).min(longest)
    } else {
        longest
    }
}

/// Whether a cleanup improves the picture at all: at a constant quality where the paint-over
/// quality is finer than the session's (the cleanup then moves the session's quality, see
/// `decide_constant_quality`); at a constant rate where it is finer than the quality index the
/// rate control last coded at, less the steps its frames need to come to the paint-over quality
/// (`EncoderQuality::finer`), or the encoder does not say. A rate control that has already
/// refined a still screen past it (a constant rate refines every frame it sends) is left alone:
/// holding the paint-over quantizer there would coarsen the picture. A constant-rate encoder
/// that holds no quantizer is cleaned up by the rate control's own frames, a refresh and its
/// burst, which it refines; a key frame there would come out at the rate control's quantizer,
/// which a small buffer starves.
pub fn paint_over_improves(settings: &CaptureSettings, encoder: EncoderQuality) -> bool {
    let paint = settings.video_paintover_crf.max(0) as u32;
    settings.cleans_up()
        && if settings.video_cbr_mode {
            encoder.last.is_none_or(|q| q + encoder.finer > paint)
        } else {
            settings.video_paintover_crf < settings.video_crf
        }
}

/// Whether the path has room for a cleanup frame now (`CaptureSettings::cleanup_room`), of a frame's
/// budget, or of what the last frame came to, `bytes`, where that is less: asked for a whole
/// budget, a path waits for room most of these frames do not need.
pub fn cleanup_room(settings: &CaptureSettings, bytes: usize) -> bool {
    let budget = frame_budget(settings.video_bitrate_kbps, settings.target_fps) as usize;
    let len = if bytes > 0 { bytes.min(budget) } else { budget };
    settings.cleanup_room.takes(len)
}

/// Outcome of the full-frame send decision produced by `decide_hw_fullframe`.
pub struct HwFrameDecision {
    pub send: bool,
    pub force_idr: bool,
    /// The session quality index the frame is encoded at.
    pub target_qp: u32,
    /// The quality index this frame is held at whatever the rate control: the cleanup of a
    /// still screen, handed to the encoder's `hold_quantizer`.
    pub hold_qp: Option<u32>,
    /// The share of the picture, from and to in raster order, `hold_qp` covers, the rest of the
    /// frame held at the coarsest quantizer; `None` for the whole picture.
    pub hold_band: Option<(f64, f64)>,
    /// The blocks that changed in a frame that holds a band, in raster order, and the quality index
    /// they are held at beside it, which `plan_refinement` names; `None` where nothing did.
    pub hold_change: Option<(u32, Vec<bool>)>,
    /// Whether the encoder is asked to measure this frame's reconstruction
    /// (`FrameEncoder::measure`).
    pub measure: bool,
    /// The bytes a still screen's cleanup frame may come to (`FrameEncoder::cap`).
    pub cap: Option<usize>,
    /// The blocks this frame refines (`plan_refinement`).
    pub refine: Option<crate::ledger::Refinement>,
    /// The blocks this frame may code as skips without analysis, in raster order
    /// (`plan_refinement`, `BlockLedger::constant`); `None` where none may be.
    pub constant: Option<Vec<bool>>,
    /// The coarse blocks of a capped constant quality whose peak let go that this frame codes
    /// again at the session's own quality, and the ones left for later frames, which it holds
    /// as skips (`BlockLedger::refresh`, `FrameEncoder::defer_blocks`).
    pub refresh: Option<crate::ledger::BlockPlan>,
    pub defer: Option<crate::ledger::BlockPlan>,
}

impl HwFrameDecision {
    /// A frame that sends nothing.
    fn idle(settings: &CaptureSettings) -> Self {
        Self {
            send: false,
            force_idr: false,
            target_qp: settings.video_crf as u32,
            hold_qp: None,
            hold_band: None,
            hold_change: None,
            measure: false,
            cap: None,
            refine: None,
            constant: None,
            refresh: None,
            defer: None,
        }
    }

    /// The quality the whole frame is coded at in place of the session's `normal` one: a
    /// quantizer held for it, or a constant quality's paint-over one.
    pub(crate) fn cleanup_quality(&self, normal: u32) -> Option<u32> {
        self.hold_qp
            .filter(|_| self.hold_band.is_none())
            .or((self.target_qp != normal).then_some(self.target_qp))
    }

    /// Tell `encoder` what the decision asks of the frame it is about to code: the quantizer
    /// it is held at and whether its reconstruction is measured.
    pub fn prepare(&self, encoder: &mut FrameEncoder) {
        if let Some(q) = self.hold_qp {
            encoder.hold_quantizer(q, self.hold_band);
        }
        if let Some((q, changed)) = &self.hold_change {
            encoder.hold_change(*q, changed);
        }
        if let Some(bytes) = self.cap {
            encoder.cap(bytes);
        }
        if self.measure {
            encoder.measure();
        }
        if let Some(refinement) = &self.refine {
            encoder.refine_blocks(refinement);
        }
        encoder.constant_blocks(self.constant.as_deref().unwrap_or(&[]));
        encoder.defer_blocks(self.defer.as_ref());
    }
}

/// The block ledger's part of a full-frame decision `d` (`ledger`): take this frame's change
/// into `st`'s ledger, from where the source says it changed (`changed`, in the frame's
/// coordinates, read with whether the region's hash saw it change, `StripeState::hash_changed`,
/// through `BlockLedger::frame_reported`), or the whole frame where the source cannot say and
/// `damage` says something changed; and where the frame goes at the session's own quality while the region moves, on a
/// session that refines (`refines`, how: `ledger::Refiner`) with the cleanup armed, name the
/// blocks it refines, the offset taken from the quality index the rate control last coded at
/// (`last`) where a rate binds the session (`bound`, `FrameEncoder::rate_bound`), paced against
/// the frame budget (`ledger::RefinePace`), or from the session's own at a constant quality no
/// peak binds. A capped constant quality its peak let go codes again the blocks it coded while
/// bound that held still since, so many a frame at its own quality (`BlockLedger::refresh`,
/// `ledger::RefreshPace`), the rest held as skips, sending a still screen's frames for it, and
/// first, at the paint-over quality, the blocks owed it (`BlockLedger::refresh_owed`): a
/// cleanup it spent under the binding peak, or one falling due on blocks it has yet to refresh
/// or refreshed at its own quality, which it takes in place of that cleanup's frame; it refines
/// nothing on those frames and waits while the peak binds again.
#[allow(clippy::too_many_arguments)]
pub fn plan_refinement(
    st: &mut StripeState,
    settings: &CaptureSettings,
    d: &mut HwFrameDecision,
    damage: Damage,
    changed: Option<&[Rectangle<i32, Physical>]>,
    refines: Option<crate::ledger::Refiner>,
    last: Option<u32>,
    bound: bool,
) {
    st.ledger.fit(settings.width, settings.height);
    match changed {
        Some(rects) => st
            .ledger
            .frame_reported(rects, damage.is_dirty(), st.hash_changed),
        None if damage.is_dirty() => st.ledger.frame_all(),
        None => st.ledger.frame([]),
    }
    // A Turbo frame can be decided on the hash of the one before: a change its rectangles name is
    // then held beside its band though it was decided for none, and the next, decided for that
    // change with none to name, holds its band alone.
    let named = changed.is_some_and(|rects| !rects.is_empty());
    let late = std::mem::replace(&mut st.change_named, named)
        && settings.video_streaming_mode
        && changed.is_some_and(<[_]>::is_empty);
    if d.hold_change.is_some() && late {
        d.hold_change = None;
    } else if d.hold_change.is_some() || (named && d.hold_band.is_some() && st.sweep_beside) {
        let blocks: Vec<bool> = st.ledger.unchanged().map(|still| !still).collect();
        let area = blocks.iter().filter(|&&changed| changed).count() as f64 / blocks.len() as f64;
        // A small change the ledger puts everywhere is one nothing located: the frame goes at the
        // rate control's quality, and the next takes its band.
        if area <= f64::from(4.0 * SMALL_AREA) {
            let q = d.hold_change.take().map_or_else(
                || {
                    let pace = frame_budget(cleanup_rate(settings), settings.target_fps);
                    settings.video_paintover_crf as u32 + change_steps(st, area, pace)
                },
                |(q, _)| q,
            );
            d.hold_change = Some((q, blocks));
            st.sweep_blocked = 0;
        } else {
            let (from, to) = d.hold_band.take().unwrap_or((0.0, 0.0));
            (d.hold_qp, d.hold_change, d.cap) = (None, None, None);
            (st.sweep_held, st.cleanup_paced, st.change_held) = (false, false, None);
            st.sweep_blocked += 1;
            match st.sweep {
                Some((next, _)) if next == to => {
                    st.sweep = Some((from, (to - from).max(LEAST_BAND)));
                }
                Some(_) => st.sweep_again = true,
                None => st.sweep = Some((0.0, FIRST_BAND)),
            }
        }
    }
    let normal = settings.video_crf as u32;
    // A cleanup that falls due on a capped constant quality while its peak binds, or once it let
    // go with blocks it coded bound yet to refresh or refreshed at its own quality since, is
    // owed to the still blocks instead, which the refresh codes at the paint-over quality within
    // the peak once it lets go: coded under the peak, the rate control walks it down over frames
    // and leaves it short of the uncapped session's one pass; coded whole after, it would code
    // the coarse picture again in one frame past the peak, or leave the refreshed one coarser
    // than that pass, which starts from coarser.
    let capped_bound = bound && !settings.video_cbr_mode;
    if (capped_bound || st.ledger.coarse() || st.ledger.fresh())
        && d.send
        && !d.force_idr
        && d.refresh.is_none()
        && d.cleanup_quality(normal).is_some_and(|q| q < normal)
    {
        if st.ledger.spent() {
            st.refresh = Default::default();
        }
        d.send = false;
        d.hold_qp = None;
        d.hold_band = None;
        d.cap = None;
        d.target_qp = normal;
    }
    let most = if !bound
        && st.ledger.coarse()
        && !d.force_idr
        && d.hold_qp.is_none()
        && (d.target_qp == normal || !d.send)
    {
        st.refresh.most(st.ledger.blocks())
    } else {
        0
    };
    // The blocks owed their paint-over (`BlockLedger::spent`) go first, at the paint-over
    // quality as a refinement codes it, on a frame that changes nothing, so a frame that moves
    // carries none of them (Turbo's still frames included); the rest at the session's own, a
    // refresh's steps finer (`Codec::refresh_index`).
    let owed = if most > 0 && !damage.is_dirty() {
        st.ledger.refresh_owed(most)
    } else {
        None
    };
    let paint = owed.is_some();
    if let Some((now, wait)) =
        owed.or_else(|| (most > 0).then(|| st.ledger.refresh(most)).flatten())
    {
        d.send = true;
        let quality = d.target_qp as i32;
        let finer = match (paint, refines) {
            (true, Some(r)) => settings.video_paintover_crf - r.finer as i32,
            (true, None) => settings.video_paintover_crf,
            (false, _) => settings.codec.refresh_index(quality),
        };
        // An encoder that refines blocks codes the refreshed ones finer than the frame; one that
        // does not (libvpx's VP9) codes the frame finer, every still block but the refreshed
        // ones held as a skip.
        let constant: Vec<bool> = match refines {
            Some(r) => {
                d.refine = Some(crate::ledger::Refinement {
                    plan: now.clone(),
                    target: finer,
                    from: quality,
                    reach: r.reach,
                });
                st.ledger
                    .constant()
                    .enumerate()
                    .map(|(i, c)| c || wait.refines(i % wait.cols, i / wait.cols))
                    .collect()
            }
            None => {
                d.target_qp = finer.max(0) as u32;
                st.ledger
                    .unchanged()
                    .enumerate()
                    .map(|(i, c)| c && !now.refines(i % now.cols, i / now.cols))
                    .collect()
            }
        };
        d.constant = constant.contains(&true).then_some(constant);
        d.refresh = Some(now);
        d.defer = (wait.count > 0).then_some(wait);
        return;
    }
    let own_quality = settings.cleans_up()
        && d.send
        && !d.force_idr
        && d.hold_qp.is_none()
        && d.target_qp == normal;
    if own_quality {
        let constant: Vec<bool> = st.ledger.constant().collect();
        if constant.contains(&true) {
            d.constant = Some(constant);
        }
    }
    let Some(refiner) = refines else {
        return;
    };
    if !(own_quality && damage.is_dirty()) {
        return;
    }
    let blocks = st.ledger.blocks();
    let most = st.refine.most(blocks, bound);
    if let Some(plan) = st
        .ledger
        .plan(settings.paint_over_trigger(), most, refiner.runs)
    {
        let from = match (bound, last) {
            (true, Some(q)) => q as i32,
            _ => normal as i32,
        };
        d.refine = Some(crate::ledger::Refinement {
            plan,
            target: settings.video_paintover_crf - refiner.finer as i32,
            from,
            reach: refiner.reach,
        });
    }
}

/// What a full-frame frame decided as `d` left in `st`'s ledger once coded in `bytes`, the
/// encoder now reporting `quality`, and `coded_as` the frame's id and what it predicted from: the
/// blocks cleaned since that reference are unclean again (`BlockLedger::predicted`); its refined
/// blocks are clean where the rate control's quality index put them at the target
/// (`BlockLedger::refinement_coded`) and, where a rate binds the session (`bound`, as
/// `plan_refinement` takes it), the pace follows the rate control (`RefinePace`); a frame held
/// whole at the paint-over quality, or the region's cleanup having run its course, cleans the
/// region, and a key frame at the rate control's own leaves it unclean. A frame coded under a
/// capped constant quality's binding peak (`capped`,
/// `FrameEncoder::coded_capped`) leaves the blocks it coded coarse and cleans nothing; one coded
/// without it takes the blocks it refreshed (`HwFrameDecision::refresh`) off the coarse ones and
/// paces the refresh against the peak's frame budget (`ledger::RefreshPace`), where it came out
/// at all (`bytes` above 0). The last block owed the paint-over (`BlockLedger::spent`,
/// `plan_refinement`) refreshed, the cleanup falls due again.
#[allow(clippy::too_many_arguments)]
pub fn refinement_coded(
    st: &mut StripeState,
    settings: &CaptureSettings,
    d: &HwFrameDecision,
    quality: EncoderQuality,
    coded_as: (u16, Reference),
    bytes: usize,
    bound: bool,
    capped: bool,
) {
    let normal = settings.video_crf as u32;
    let refine = d.refine.as_ref().filter(|_| d.refresh.is_none());
    // A frame the encoder refused, or coded to nothing, reached no one: the blocks it would have
    // coded keep what the ledger had for them.
    if d.send && bytes > 0 {
        st.ledger.predicted(coded_as.0, coded_as.1);
        st.ledger.coded(capped, d.force_idr);
        // One held at the cleanup's quality, which a session that reopens to hold it codes as a key
        // frame, is the cleanup's own.
        if settings.video_cbr_mode
            && !d.force_idr
            && d.hold_qp.is_none()
            && coded_as.1 == Reference::None
        {
            st.key_coded(settings.video_bitrate_kbps);
        }
        if let Some(plan) = d.refresh.as_ref().filter(|_| !capped) {
            // The last owed block refreshed, the cleanup the peak spent falls due again: its
            // frames refine the picture the refresh brought to the paint-over quality further,
            // as the uncapped session's burst does, at a cost a frame of it already holds.
            let owed = st.ledger.owed();
            st.ledger.refreshed(plan);
            if owed && !st.ledger.owed() {
                st.paint_over_sent = false;
            }
            let blocks = st.ledger.blocks();
            st.refresh.coded(
                bytes,
                frame_budget(settings.video_bitrate_kbps, settings.target_fps),
                blocks,
            );
        }
    }
    // A capped constant quality bound to its peak codes no block finer than its own quality
    // (NVENC's minQP, libvpx's floored quantizer): a refinement to a finer target leaves its
    // blocks short of it, to be refined again once the peak lets go.
    if let Some(refinement) =
        refine.filter(|r| !bound || settings.video_cbr_mode || r.target >= normal as i32)
    {
        let coded = if bound {
            quality.last.map_or(i32::MAX, |q| q as i32)
        } else {
            normal as i32
        };
        st.ledger.refinement_coded(refinement, coded);
    }
    if bound
        && d.send
        && d.hold_qp.is_none()
        && !d.force_idr
        && let Some(coded) = quality.last
    {
        let blocks = st.ledger.blocks();
        st.refine.coded(
            refine.is_some(),
            coded as i32,
            bytes,
            frame_budget(settings.video_bitrate_kbps, settings.target_fps),
            blocks,
        );
    }
    let paint = settings.video_paintover_crf.max(0) as u32;
    let cleanup_ended =
        st.paint_over_sent && st.h264_burst_frames_remaining <= 0 && st.sweep.is_none();
    if !capped
        && d.refresh.is_none()
        && (d.cleanup_quality(normal).is_some_and(|q| q <= paint) || cleanup_ended)
    {
        st.ledger.cleaned();
    } else if d.force_idr {
        st.ledger.coarsened();
    }
}

/// Whether a scheduled keyframe is due this tick.
///
/// The default (`keyframe_interval_s <= 0`) is an infinite GOP with no scheduled IDRs. A positive
/// interval buys a fixed ~N-second recovery cadence for consumers that cannot request one on demand.
///
/// # Arguments
///
/// * `settings` - Capture settings; reads `keyframe_interval_s` and `target_fps`.
/// * `frame_counter` - Current frame number (wrapping `u16`).
///
/// # Returns
///
/// `true` if a periodic IDR should be forced on this frame.
pub fn periodic_idr_due(settings: &CaptureSettings, frame_counter: u16) -> bool {
    let secs = settings.keyframe_interval_s;
    if secs <= 0.0 {
        return false;
    }
    let safe_fps = settings.target_fps.max(1.0);
    let interval = ((safe_fps * secs).round() as u64).max(1);
    u64::from(frame_counter).is_multiple_of(interval)
}

/// The quality index a refresh held in one frame (a predicted frame) is coded at: the paint-over
/// one, or, where a constant rate last coded far coarser, as much finer than that as
/// `HELD_KEY_BUDGET_S` of the target allows at six steps a doubling, since a refresh of a whole
/// screen at the paint-over quantizer after heavy motion at a low rate would cost many frames of
/// budget at once. The bands of the sweep a cleanup through the rate control falls back to, each
/// sized to a frame's budget, are coded at the paint-over quantizer instead: counted from the rate
/// control's last quantizer, which a key frame after a loss leaves at the coarsest, the sweep
/// ended up to 13 dB short of it at 8 fps.
pub fn held_refresh_quality(settings: &CaptureSettings, encoder: EncoderQuality) -> u32 {
    refresh_quality(settings, encoder, 1.0)
}

/// `held_refresh_quality` from a rate control's last frame of `spent` frame budgets rather than
/// one: a rate control pinned at its coarsest quantizer (`OVERSHOOT_BUDGETS`) refreshed in one
/// held frame, which then costs that much more.
fn refresh_quality(settings: &CaptureSettings, encoder: EncoderQuality, spent: f64) -> u32 {
    let paint = settings.video_paintover_crf.max(0) as u32;
    match (settings.video_cbr_mode, encoder.last) {
        (true, Some(last)) => {
            let frames = (crate::encoders::HELD_KEY_BUDGET_S * settings.target_fps
                / spent.max(1.0))
            .max(1.0);
            paint.max(last.saturating_sub((6.0 * frames.log2()).floor() as u32))
        }
        _ => paint,
    }
}

/// The send / quality / keyframe policy every full-frame encoder obeys. A constant-quality
/// session takes `decide_constant_quality`; what follows is the constant-rate one.
///
/// The GOP is left infinite and an IDR is forced only when a consumer genuinely needs a fresh
/// decode entry point or a still screen is cleaned up. Every full-frame encoder shares this one
/// function so they cannot drift apart; the CPU path applies the same policy per region inside
/// `encode_cpu`.
///
/// 1. **Cleanup** (`cleanup_due`): once the content stops changing, whatever Turbo sends, a
///    refresh and, after a large change and a longer stillness, a key frame where the encoder's
///    cleanup ends on one (`EncoderQuality::keys`), each encoded at the paint-over quantizer held
///    for it (`hold_qp`, which the encoder applies under any rate control; a refresh of a
///    constant-rate session coarsened to `held_refresh_quality`, a key frame capped by the encoder
///    at `HELD_KEY_BUDGET_S`) and followed by a recovery burst. A constant-rate session whose rate
///    control reports its frames' bytes (`EncoderQuality::converges`) is cleaned up through that
///    rate control instead, NVENC's like this:
///    the frames keep flowing, each within the rate control's budget, until it codes the screen
///    at the paint-over quantizer or finer in a frame under `CONVERGED_SHARE` of the budget
///    (`convergence`), for `CONVERGE_S` at most. A frame held at the paint-over quantizer the
///    size of a whole refresh would otherwise queue for up to half a second on a link near the
///    stream's rate; the rate control reaches the same picture in about a second at the
///    default rate with every frame within its budget. Only where it stops refining short of
///    convergence, its finest quantizer standing or its frames small at a coarser one for
///    `STALL_TRIGGERS` periods, as where the rate is low for the resolution, or a frame of it
///    comes out past its cap (`cleanup_cap`), is the picture refreshed, which ends the cleanup: a
///    band a frame at the paint-over quantizer where the encoder holds one (`FIRST_BAND`,
///    `BAND_BUDGETS`) until the sweep has covered it, twice where a coarse pass goes first
///    (`EncoderQuality::coarse_pass`), or motion ends it, else one held frame at
///    `held_refresh_quality`. The bands are sized to the rate the path carries (`cleanup_rate`) and kept to
///    it, as the rate control's frames are outside Turbo, one past its budget waited out before the
///    next, and each cleanup frame, the rate
///    control's and the sweep's, is held to its cap: the encoder takes one back that comes out
///    past it and codes it again, a band in a shorter one and the rate control's frame refining
///    nothing (`FrameEncoder::cap`). At 8 fps and 500 kbps NVENC's rate control refines a 1080p
///    page a quantizer step every two frames for seconds, each frame within a budget, and bands
///    of three to five budgets queue on a link a quarter faster than the rate, where congestion
///    control reads them as the path falling behind. A sweep whose rest would take it
///    past `REFINE_S` at its bands' pace, once they are sized to the budget, is coded a step
///    coarser a band until the pace fits, and ends where that reaches the rate control's own
///    quantizer: dense text at 0.1 and 0.25 Mbit/s never finished in 40 s at the paint-over
///    one. At 2 Mbit/s at 1080p a key frame
///    capped to `HELD_KEY_BUDGET_S` of the target came out coarser than the picture it cleaned
///    (35.9 dB), where the refresh reached 44.2. A rate control whose frames of the still screen
///    run over `OVERSHOOT_BUDGETS` for a trigger period, none finer than the finest before (the
///    frames refining a recovery key frame run as far over), is pinned at its coarsest quantizer
///    and refines nothing within the rate, and every frame of a sweep would carry the rest of the
///    picture at that cost: NVENC's at 0.1 Mbit/s codes a still 1080p screen of texture in
///    16-budget frames, and its sweep sent 4.7 MB in 40 s without ending. Such a screen is
///    refreshed at once in one held frame, coarsened to what `HELD_KEY_BUDGET_S` buys at those
///    frames' size and coded again to fit it where it comes out past `HELD_REFRESH_LIMIT_S`, as
///    dense text does, and a burst that has no refresh to fall back to ends. A session that reports
///    its frames' bytes but holds no quantizer at a constant rate (VA-API, x265, kvazaar, libvpx's
///    VP9) has no refresh to fall back to, so its frames flow, each the rate control's, until the
///    picture is done: where the session measures its reconstruction against its source (VA-API,
///    `plateau`) until that stops improving, else after a trigger period of frames at the
///    paint-over quantizer, or as much finer as its frames need to come to the paint-over
///    quality (`EncoderQuality::finer`: six steps for x265 and kvazaar), or once the finest
///    quantizer it has coded at has stood for `LEVEL_S`; and in either case after
///    `STALL_TRIGGERS` periods of small frames or `REFINE_S`. Where its rate control cannot
///    refine the picture at all (`EncoderQuality::ends_on_key`: radeonsi at a frame budget
///    of a few hundredths of a bit a pixel), a key frame held at the paint-over quantizer, with
///    a budget of its own, ends it after a large change and a longer stillness, as the key-frame
///    cleanup of a session that holds its frames does. Where it refines the picture only as far as
///    its target goes (`EncoderQuality::fine`: AMD's VCN), the frames are coded at a finer one
///    than the path carries, waited out at the path's (`coded_finer`), and no key frame follows
///    them; where the path holds that rate down, small frames end it only once the rate control
///    has settled (`settling`). A fixed burst left such a screen where the motion did (19 to 27 dB at
///    2 Mbit/s at 1080p on iHD, x265, and SVT-AV1, each frame within its budget), and a
///    reported quantizer alone ends it early or never: iHD's H.264 average reads 26 through
///    a refinement from 23 to 50 dB. That cleanup then counts as settled
///    (`StripeState::settled`), and only a change of more than a small area arms another, so
///    a caret blinking on a clean screen costs its own frames and no more. A session that
///    reports no bytes (Tegra, a stateful V4L2 device) gets the refresh and burst at its rate
///    control's own quality, and no key frame. A change of more than a small area ends a
///    cleanup through the rate control; a caret blinking or a clock ticking on the screen
///    does not, so constant low motion is cleaned up the same way.
/// 2. **Recovery keyframe**: a requested or scheduled IDR, at the rate control's own quality: it
///    answers a join or a loss, often on a link that just fell behind, where a key frame the
///    size of a cleanup would only fall behind again. A scheduled one waits for motion
///    (`StripeState::scheduled_key`), so only a requested one lands on a still screen, and
///    any key frame coded pays a scheduled one owed. On a still screen it opens the burst,
///    which lasts until the rate control converges where the cleanup runs through it, or is
///    pinned (`OVERSHOOT_BUDGETS`).
/// 3. **Recovery burst**: the frames after a keyframe or cleanup on a still screen keep flowing
///    so rate control settles, until motion resumes: after a cleanup held at the refresh's
///    quantizer where the paint-over one still improves on the rate control's, so they go on
///    refining the picture (a key frame capped to its budget below the paint-over quality
///    included), and so after any keyframe of a constant-quality session; after a recovery key
///    frame of a constant-rate session they are the rate control's.
/// 4. **Motion**, Turbo (`video_streaming_mode`), and animated overlays send at the session's
///    quality; a still screen outside all of the above sends nothing.
///
/// # Arguments
///
/// * `st` - Per-region state carrying the cleanup and burst bookkeeping.
/// * `settings` - Capture settings; reads CRF, paint-over CRF, burst frames, trigger frames,
///   streaming mode, and keyframe interval.
/// * `frame_counter` - Current frame number (wrapping `u16`).
/// * `damage` - What changed, from compositor damage, the X server, the driver, or a content hash.
/// * `is_animated` - Forces a send for animated overlays.
/// * `requested_idr` - On-demand IDR request (client join / reset / recording cadence).
/// * `encoder` - What the encoder says of its frames (`EncoderQuality`).
///
/// # Returns
///
/// [`HwFrameDecision`] with `send`, `force_idr`, `target_qp` (the session quality index),
/// `hold_qp` (the quantizer a cleanup holds its frame at), and `hold_band` (the share of the
/// picture it covers).
pub fn decide_hw_fullframe(
    st: &mut StripeState,
    settings: &CaptureSettings,
    frame_counter: u16,
    damage: Damage,
    is_animated: bool,
    requested_idr: bool,
    encoder: EncoderQuality,
) -> HwFrameDecision {
    // Turbo sends every frame and waits none out, so its cleanup goes as on an encoder without one.
    let encoder = EncoderQuality {
        fine: encoder.fine.filter(|_| !settings.video_streaming_mode),
        ..encoder
    };
    let scheduled = st.scheduled_key(
        periodic_idr_due(settings, frame_counter),
        damage.is_motion(),
    );
    let recovery_idr = requested_idr || scheduled;
    // A frame of a cleanup through the rate control the path has no room for waits for it, the
    // cleanup standing where it was.
    if settings.video_cbr_mode
        && settings.cleans_up()
        && encoder.converges()
        && !damage.is_dirty()
        && !recovery_idr
        && !is_animated
        && !settings.video_streaming_mode
        && (st.h264_burst_frames_remaining > 0
            || st.sweep.is_some()
            || cleanup_pending(
                st,
                settings.paint_over_trigger(),
                refresh_start(settings.paint_over_trigger(), true),
                paint_over_improves(settings, encoder),
                ends_on_key(settings, encoder),
            ))
        && !cleanup_room(settings, encoder.bytes.unwrap_or(0))
    {
        return HwFrameDecision::idle(settings);
    }
    let d = if settings.video_cbr_mode {
        decide_constant_rate(
            st,
            settings,
            damage,
            is_animated,
            requested_idr,
            recovery_idr,
            encoder,
        )
    } else {
        decide_constant_quality(st, settings, damage, is_animated, recovery_idr, encoder)
    };
    if d.force_idr {
        st.key_owed = false;
    }
    d
}

/// `decide_hw_fullframe` for a constant-rate session, `recovery_idr` the key frame a consumer
/// asked for or the schedule's.
fn decide_constant_rate(
    st: &mut StripeState,
    settings: &CaptureSettings,
    damage: Damage,
    is_animated: bool,
    requested_idr: bool,
    recovery_idr: bool,
    encoder: EncoderQuality,
) -> HwFrameDecision {
    let paint_qp = settings.video_paintover_crf as u32;
    let burst = settings.video_paintover_burst_frames;
    let improves = paint_over_improves(settings, encoder);
    let converges = encoder.converges() && settings.cleans_up();
    let holds = encoder.holds && !converges && settings.cleans_up();
    // A session that holds its refresh and a band of a frame (libvpx's VP8) sweeps the refresh
    // a band a frame, as a converging one's fallback does, rather than holding it whole.
    let sweeps = holds && encoder.band.is_some();
    if converges {
        st.capture_rate_rose(settings.target_fps);
    }
    let cleanup = cleanup_due(
        st,
        settings.paint_over_trigger(),
        refresh_start(settings.paint_over_trigger(), converges),
        improves,
        true,
        (holds && encoder.keys) || (converges && ends_on_key(settings, encoder)),
        damage,
    );
    let refresh_qp = held_refresh_quality(settings, encoder);
    // A cleanup through the rate control that ended at a lower rate runs again (`rate_rose`).
    let rerun = converges && !damage.is_dirty() && std::mem::take(&mut st.rate_rerun);
    // The bands of a sweep, each sized to a frame's budget, are coded at the paint-over quantizer:
    // the fallback of a cleanup through the rate control, and a held refresh swept outside Turbo
    // (libvpx's VP8 at 8 fps 0.5 Mbit/s 37.6 -> 42.8 dB). Under Turbo, whose frames between the
    // bands flow at the rate control's quality, VP8's bands pinned that fine had those frames come
    // out at up to 242 kB, so a held refresh's sweep there keeps the refresh's quantizer.
    let band_qp = if converges || !settings.video_streaming_mode {
        paint_qp
    } else {
        refresh_qp
    };
    let cleanup_qp = match cleanup {
        Cleanup::Refresh if holds => Some(refresh_qp),
        Cleanup::Key => Some(paint_qp),
        _ => None,
    };
    let mut d = HwFrameDecision::idle(settings);
    // What the last band came to, of a frame that held a change beside it by what each was to.
    if encoder.coarse_pass > 0 {
        let held = encoder.band.unwrap_or(0) as f64;
        let of = match st.change_held.take() {
            Some((band, change)) if band + change > 0.0 => {
                let off = held / (band + change);
                st.change_cost *= off.clamp(0.25, 4.0);
                band * off
            }
            _ => held,
        };
        // Read once, in the frame after it: an empty band's follow while it is waited out.
        if st.sweep_held && st.sweep_bytes.is_none() {
            st.sweep_bytes = Some(of as usize);
        }
    } else {
        st.sweep_bytes = encoder.band;
    }
    // What the change beside a sweep's band is to come to in this frame.
    let mut change = 0.0;
    if damage.is_dirty() {
        if !converges || damage.is_motion() {
            st.h264_burst_frames_remaining = 0;
        }
        // Motion ends a sweep. A small change (a caret) leaves it to finish: one that started
        // over at every blink would never cover the picture.
        if damage.is_motion() {
            st.sweep = None;
            st.settled = false;
        }
        d.send = true;
        d.force_idr = recovery_idr || cleanup == Cleanup::Key;
        d.hold_qp = cleanup_qp;
        if sweeps && cleanup == Cleanup::Refresh && !d.force_idr {
            sweep_refresh(st, &mut d, band_qp, encoder.coarse_pass);
        }
        // A small change goes beside the sweep's next band where the session holds both, or a page
        // with a spinner would never be swept.
        if encoder.coarse_pass == 0 || st.sweep.is_none() {
            return d;
        }
        if d.force_idr {
            // A key frame codes what the sweep had passed at the rate control's quality again.
            start_sweep(st, &mut d, band_qp, encoder.coarse_pass);
            (d.hold_qp, d.hold_band) = (None, None);
            st.sweep = Some((0.0, FIRST_BAND));
            (st.sweep_held, st.cleanup_paced) = (false, false);
            return d;
        }
        if st.sweep_blocked > settings.paint_over_trigger() {
            // Changes nothing locates leave the sweep no frame: one held frame takes its place.
            st.sweep = None;
            st.sweep_blocked = 0;
            (d.hold_qp, d.hold_band) = (Some(refresh_qp), None);
            return d;
        }
        let area = match damage {
            Damage::Area(area) => f64::from(area),
            _ => f64::from(SMALL_AREA),
        };
        if st.change_cost == 0.0 {
            st.change_cost = st.sweep_cost;
        }
        let steps = change_steps(
            st,
            area,
            frame_budget(cleanup_rate(settings), settings.target_fps),
        );
        d.hold_change = Some((paint_qp + steps, Vec::new()));
        change = st.change_cost * area * 0.5f64.powf(f64::from(steps) / 6.0);
        if let Some((from, to)) = d.hold_band {
            st.change_held = held_beside((to - from) * st.sweep_cost, change);
            return d;
        }
    } else if cleanup != Cleanup::None || recovery_idr || rerun {
        // A key frame asked for codes a clean region again at the stream's own quality: it is due
        // its cleanup again, as after a loss, a trigger period on. A periodic one is not: a cleanup
        // each interval would cost a held key frame each interval where the cleanup keys.
        if requested_idr && cleanup == Cleanup::None {
            st.lost_frame();
        }
        d.send = true;
        d.force_idr = recovery_idr || cleanup == Cleanup::Key;
        d.hold_qp = cleanup_qp;
        // A key frame ends a cleanup through the rate control: it restores the picture whole, though
        // no further than its rate lets it.
        if converges && cleanup == Cleanup::Key && !recovery_idr {
            st.h264_burst_frames_remaining = 0;
            st.settled = true;
            st.cleanup_kbps = settings.video_bitrate_kbps;
            return d;
        }
        if recovery_idr {
            st.sweep = None;
        } else if sweeps && cleanup == Cleanup::Refresh && !d.force_idr {
            if st.sweep.is_some() {
                d.hold_qp = None;
                st.sweep_again = encoder.coarse_pass > 0;
                hold_empty_band(st, &mut d, band_qp, encoder.coarse_pass);
            } else {
                start_sweep(st, &mut d, band_qp, encoder.coarse_pass);
            }
        }
        if converges && (cleanup != Cleanup::None || rerun) && !d.force_idr {
            d.cap = Some(coded_cap(settings, encoder));
            st.cleanup_paced = true;
        }
        if converges && (cleanup != Cleanup::None || rerun || (burst > 0 && recovery_idr)) {
            if (st.h264_burst_frames_remaining <= 0 && !st.settled) || recovery_idr || rerun {
                let frames = cleanup_frames(settings, encoder);
                st.begin_cleanup(
                    frames,
                    settings.video_bitrate_kbps,
                    settings.target_fps,
                    rerun && !recovery_idr,
                );
                st.idle_frames = 0;
                st.over_frames = 0;
                st.same_frames = 0;
                st.rc_bytes = 0;
                // The frame that made the region due its cleanup may be the overshoot repaid in it.
                st.rc_debt = (encoder.bytes.unwrap_or(0) as f64
                    - frame_budget(settings.video_bitrate_kbps, settings.target_fps))
                .max(0.0);
                st.finest = None;
                st.finest_frames = 0;
                st.fine_frames = 0;
                st.measured = None;
                st.level_checks = 0;
                st.measuring = false;
                st.measure_in = 0;
            }
            st.burst_held = false;
        } else if burst > 0 && (d.force_idr || cleanup != Cleanup::None) && st.sweep.is_none() {
            // A sweep spends a budget a frame and leaves the rate control nothing to settle, so no
            // burst follows it, which would hold whole frames again once it ends.
            st.h264_burst_frames_remaining = burst;
            st.burst_held =
                holds && (cleanup != Cleanup::None || (improves && !settings.video_cbr_mode));
        }
        return d;
    }
    // A band the encoder took back for coming out past its cap covered only so far. One it took
    // back before the last band began (a band two frames old, its report late) leaves the sweep
    // the least band to size the next from: a negative one panicked `band_share`'s clamp, which
    // ended the capture and froze the stream.
    if let Some((from, size)) = st.sweep.as_mut()
        && let Some(end) = encoder.refit.filter(|&end| end > 0.0 && end < *from)
    {
        *size = (*size - (*from - end)).max(LEAST_BAND);
        *from = end;
    }
    // A cleanup's frames, a sweep's bands and outside Turbo the rate control's, are kept to the
    // cleanup's rate: a budget they ran past is waited out before the next, the wait counting
    // toward the sweep's and the burst's time. At 0.1 Mbit/s NVENC's rate control codes a still
    // 720p texture in 5 kB frames, 14 budgets, and a band sent right behind one ran past what
    // WebRTC's sender lets through, which dropped it.
    // A first pass runs at what the path carries, its last band waited out at that.
    let opening = st
        .sweep
        .is_some_and(|(from, _)| st.sweep_opening || from == 0.0);
    let rate = if opening {
        coarse_rate(settings)
    } else {
        cleanup_rate(settings)
    };
    let pace = frame_budget(rate, settings.target_fps);
    let last = if st.sweep.is_some() {
        encoder.band
    } else {
        encoder.bytes
    };
    let spent = if std::mem::take(&mut st.cleanup_paced) {
        last.unwrap_or(0)
    } else {
        0
    };
    st.cleanup_debt = (st.cleanup_debt + spent as f64 - pace).max(0.0);
    let bursting =
        converges && st.h264_burst_frames_remaining > 0 && !settings.video_streaming_mode;
    if (st.sweep.is_some() || bursting) && st.cleanup_debt >= pace {
        if st.sweep.is_some() {
            st.sweep_frames = st.sweep_frames.saturating_add(1);
        } else {
            // The burst's last frame is left to end it.
            st.h264_burst_frames_remaining = (st.h264_burst_frames_remaining - 1).max(1);
            st.cleanup_frame(settings.video_bitrate_kbps, settings.target_fps);
        }
        d.send |= settings.video_streaming_mode || is_animated;
        if d.send {
            hold_empty_band(st, &mut d, band_qp, encoder.coarse_pass);
        }
        if d.hold_change.is_some() {
            st.change_held = Some((0.0, change));
            st.cleanup_paced = true;
        }
        return d;
    }
    if let Some((mut from, size)) = st.sweep {
        let held = std::mem::take(&mut st.sweep_held).then(|| st.sweep_bytes.unwrap_or(0));
        // The finer pass (`coarse_pass`) opens at the top, the figures of the one before it
        // saying nothing of its own.
        let held = held.filter(|_| from > 0.0);
        if from == 0.0 {
            st.sweep_frames = 0;
            st.sweep_coarser = 0;
            st.sweep_cost = 0.0;
            st.sweep_first = 0.0;
        }
        // What the whole picture comes to at the refresh's quantizer by the bands so far, each at
        // what it came out, six steps coarser a halving.
        let finer = |steps: u32| 0.5f64.powf(f64::from(steps) / 6.0);
        if let Some(bytes) = held.filter(|&b| b > 0 && size > 0.0) {
            let cost = bytes as f64 / size / finer(st.sweep_pass + st.sweep_coarser);
            if st.sweep_cost == 0.0 {
                st.sweep_first = cost;
            }
            st.sweep_cost = if st.sweep_cost > 0.0 {
                (st.sweep_cost + cost) / 2.0
            } else {
                cost
            };
        }
        // A least band whose frame still comes out past its budget, at more than twice what the
        // band comes to at the first band's cost, pays for the rest of the frame: NVENC's HEVC
        // codes a still 1080p texture in 2.8 kB frames whatever the band, five budgets at 0.25
        // Mbit/s, and its sweep crawled on without end; at 720p and 0.5 Mbit/s it stepped coarser
        // to the rate control's quantizer and ended at 8.9 levels. The rest of the picture is
        // refreshed in one held frame instead, as a pinned rate control's is.
        let band = st.sweep_first * size * finer(st.sweep_pass + st.sweep_coarser);
        if let Some(bytes) = held.filter(|&b| {
            size <= LEAST_BAND && b as f64 > BAND_BUDGETS * pace && b as f64 > 2.0 * band
        }) {
            let target = frame_budget(settings.video_bitrate_kbps, settings.target_fps);
            st.sweep = None;
            d.send = true;
            d.hold_qp = Some(refresh_quality(settings, encoder, bytes as f64 / target));
            if converges {
                d.cap = Some(cleanup_cap(settings));
            }
            return d;
        }
        let mut size = band_share(size, st.sweep_bytes, pace);
        if from == 0.0 {
            size = size.min(FIRST_BAND);
        }
        // Where the path has shown it carries more than the session's rate, the first pass is only
        // as coarse as covers the picture in `COARSE_S`: at the refresh's quantizer, and alone,
        // where that does.
        if st.sweep_opening
            && st.sweep_cost > 0.0
            && coarse_rate(settings) > settings.video_bitrate_kbps
        {
            let frames = COARSE_S * settings.target_fps - f64::from(st.sweep_frames);
            let room = frames.max(1.0) * pace;
            let steps = if st.sweep_cost <= room {
                if st.sweep_twice {
                    from = 0.0;
                    st.sweep_twice = false;
                }
                0
            } else {
                st.sweep_twice = true;
                coarse_steps((1.0 - from) * st.sweep_cost, room, encoder.coarse_pass)
            };
            size = (size * finer(st.sweep_pass) / finer(steps)).clamp(LEAST_BAND, 1.0);
            st.sweep_pass = steps;
        }
        let to = (from + size).min(1.0);
        st.sweep_frames = st.sweep_frames.saturating_add(1);
        let left = (REFINE_S * settings.target_fps.max(1.0)).round() - f64::from(st.sweep_frames);
        let paced = st
            .sweep_bytes
            .is_some_and(|b| b as f64 <= 2.0 * BAND_BUDGETS * pace);
        // The rest of the picture at that cost against the frames left: a step coarser where it
        // would run past them, a step finer where a step finer still ends well within them. At
        // 0.2 Mbit/s at 1080p a first band far past its budget had the bands after it, sized down
        // a halving a frame, read as more than the window holds frame after frame, which stepped
        // them to quantizer 43 and ended the sweep at 32.5 dB in 9 s of a 30 s window.
        if paced && st.sweep_cost > 0.0 {
            let frames =
                |coarser: u32| (1.0 - to) * st.sweep_cost * finer(st.sweep_pass + coarser) / pace;
            if frames(st.sweep_coarser) > left.max(1.0) {
                st.sweep_coarser += 1;
            } else if st.sweep_coarser > 0
                && frames(st.sweep_coarser - 1) < SWEEP_FINER_SHARE * left
            {
                st.sweep_coarser -= 1;
            }
        }
        let q = band_qp + st.sweep_pass + st.sweep_coarser;
        if encoder.last.is_some_and(|last| q >= last) {
            st.sweep = None;
            return d;
        }
        st.sweep = if to < 1.0 {
            Some((to, size))
        } else if std::mem::take(&mut st.sweep_opening) && st.sweep_twice {
            // The finer pass opens on what the last band of this one comes to at its quantizer.
            let size = size * finer(st.sweep_pass);
            st.sweep_pass = 0;
            Some((0.0, size))
        } else if std::mem::take(&mut st.sweep_again) {
            // What changed behind the sweep is refreshed by one more pass, the rest as it stands.
            st.sweep_pass = 0;
            Some((0.0, FIRST_BAND))
        } else {
            None
        };
        st.sweep_held = true;
        st.sweep_bytes = None;
        st.cleanup_paced = true;
        if d.hold_change.is_some() {
            let band = (to - from) * st.sweep_cost * finer(st.sweep_pass + st.sweep_coarser);
            st.change_held = held_beside(band, change);
        } else {
            st.sweep_blocked = 0;
        }
        d.send = true;
        d.hold_qp = Some(q);
        d.hold_band = Some((from, to));
        d.cap = Some(cleanup_cap(settings));
        return d;
    }
    // A frame coded at the cleanup's rate is measured against that rate's budget.
    let budget = frame_budget(
        if encoder.follows_cap {
            coded_rate(settings, encoder)
        } else {
            settings.video_bitrate_kbps
        },
        settings.target_fps,
    );
    let trigger = settings.paint_over_trigger();
    if converges && st.h264_burst_frames_remaining > 0 {
        // Only a frame no finer than the burst's finest refines nothing: after a recovery key frame
        // coded at the coarsest quantizer, the rate control's frames run as far over their budgets
        // while it refines the picture from it.
        st.over_frames = if encoder
            .bytes
            .is_some_and(|b| b as f64 > budget * OVERSHOOT_BUDGETS)
            && encoder
                .last
                .is_none_or(|q| st.finest.is_none_or(|finest| q >= finest))
        {
            st.over_frames.saturating_add(1)
        } else {
            0
        };
    }
    let pinned = converges && st.h264_burst_frames_remaining > 0 && st.over_frames >= trigger;
    if pinned && !(improves && encoder.holds) {
        st.h264_burst_frames_remaining = 0;
        st.settled = !encoder.holds;
    }
    // A rate control repays a frame it coded far over the target with ones under it at its
    // coarsest, which say nothing of where it stops refining: kvazaar's at 60 fps 0.5 Mbit/s
    // spends 59 budgets on the frame after a scroll and then holds quantizer 51 for a second. One
    // whose coarsest stays over the target is not repaying. One that has yet to settle is waited for
    // as well, and so are the empty frames of one that refines on after them (`FineRate::repaying`): at
    // 8 frames a second it can owe more of them than `STALL_TRIGGERS` leaves it.
    if converges && st.h264_burst_frames_remaining > 0 {
        st.rc_debt = (st.rc_debt + encoder.bytes.unwrap_or(0) as f64 - budget).max(0.0);
    }
    let under = |share: f64| encoder.bytes.is_some_and(|b| (b as f64) < budget * share);
    let waited = settling(settings, encoder)
        || (encoder.fine.is_some_and(|fine| fine.repaying) && under(CONVERGED_SHARE));
    let repaying = waited || (st.rc_debt > budget && under(1.0));
    if converges && st.h264_burst_frames_remaining > 0 {
        // The quantizer the rate control's frames come to the paint-over quality at.
        let reach_qp = paint_qp.saturating_sub(encoder.finer);
        match convergence(encoder.last, encoder.bytes, reach_qp, budget) {
            Convergence::Converged if !encoder.measures => {
                st.h264_burst_frames_remaining = 0;
                st.change_mass = 0.0;
                st.settled = !encoder.holds;
            }
            Convergence::Idle if repaying => {}
            Convergence::Converged | Convergence::Idle => {
                st.idle_frames = st.idle_frames.saturating_add(1)
            }
            Convergence::Refining => st.idle_frames = 0,
        }
        st.fine_frames = if encoder.last.is_some_and(|q| q <= reach_qp) {
            st.fine_frames.saturating_add(1)
        } else {
            0
        };
    }
    if st.h264_burst_frames_remaining > 0 {
        st.h264_burst_frames_remaining -= 1;
        if converges {
            st.cleanup_frame(settings.video_bitrate_kbps, settings.target_fps);
        }
        d.send = true;
        d.hold_qp = (st.burst_held && improves).then_some(refresh_qp);
        let stalled = st.idle_frames >= STALL_TRIGGERS * trigger;
        if converges && let Some(q) = encoder.last {
            if st.finest.is_none_or(|finest| q < finest) {
                st.finest = Some(q);
                st.finest_frames = 0;
            } else {
                st.finest_frames = st.finest_frames.saturating_add(1);
            }
        }
        if converges && !encoder.holds {
            let reached = settings.cleans_up() && st.fine_frames >= trigger;
            let (measure, level) = plateau(st, encoder.psnr, PLATEAU_TRIGGERS * trigger);
            d.measure = measure;
            let done = if encoder.measures { level } else { reached };
            let bytes = encoder.bytes.unwrap_or(0);
            let share = encoder
                .fine
                .map_or(SAME_FRAME_SHARE, |_| SAME_FINE_FRAME_SHARE);
            st.same_frames = if bytes > 0
                && !waited
                && bytes.abs_diff(st.rc_bytes) as f64 <= st.rc_bytes as f64 * share
            {
                st.same_frames.saturating_add(1)
            } else {
                0
            };
            st.rc_bytes = bytes;
            // A session that says no quantizer and measures nothing (radeonsi's VCE) has the
            // sizes alone: at a constant rate it codes frames of the same size once it is done
            // with a still screen (60 fps at 8 Mbit/s: 16 kB frames for 8 s after the picture
            // stopped at 54 dB), where frames it still refines with vary.
            let same = !repaying
                && f64::from(st.same_frames) >= EMPTY_S * settings.target_fps
                && encoder.last.is_none_or(|q| q >= SAME_FRAME_QUALITY);
            let level = f64::from(st.finest_frames) >= LEVEL_S * settings.target_fps;
            if ((stalled || same || level) && !encoder.measures)
                || done
                || st.h264_burst_frames_remaining == 0
            {
                st.h264_burst_frames_remaining = 0;
                st.settled = true;
            }
        } else if converges
            && improves
            && (stalled
                || pinned
                || st.finest_frames >= STALL_TRIGGERS * trigger
                || encoder.refit == Some(0.0))
        {
            d.hold_qp = Some(if pinned {
                refresh_quality(
                    settings,
                    encoder,
                    encoder.bytes.unwrap_or(0) as f64 / budget,
                )
            } else {
                refresh_qp
            });
            st.h264_burst_frames_remaining = 0;
            if encoder.band.is_some() && !pinned {
                start_sweep(st, &mut d, band_qp, encoder.coarse_pass);
            }
        }
        if converges {
            d.cap = Some(coded_cap(settings, encoder));
            st.cleanup_paced = true;
        }
        return d;
    }
    d.send = settings.video_streaming_mode || is_animated;
    d
}

/// Start a refresh sweep at the top of the picture, `coarse_pass` steps coarser where another pass
/// at `qp` follows it: its first band in this frame at that quantizer, the rest
/// a band a frame after it (`FIRST_BAND`, `band_share`).
fn start_sweep(st: &mut StripeState, d: &mut HwFrameDecision, qp: u32, coarse_pass: u32) {
    d.hold_qp = Some(qp + coarse_pass);
    d.hold_band = Some((0.0, FIRST_BAND));
    st.sweep = Some((FIRST_BAND, FIRST_BAND));
    st.sweep_frames = 0;
    st.sweep_coarser = 0;
    st.sweep_pass = coarse_pass;
    st.sweep_opening = coarse_pass > 0;
    st.sweep_twice = true;
    st.sweep_again = false;
    st.sweep_beside = coarse_pass > 0;
    st.cleanup_debt = 0.0;
    st.sweep_cost = 0.0;
    st.sweep_first = 0.0;
    st.sweep_held = true;
    st.sweep_bytes = None;
    st.cleanup_paced = true;
}

/// Hold an empty band at the sweep's place in a frame that changes nothing and codes none of its
/// bands, where the session's rate control runs its quantizer fine on still frames (SVT-AV1's,
/// `coarse_pass`) and would code the picture still ahead of the sweep at it: 720p text at 4 Mbit/s
/// in a Turbo frame of 166 kB, and 1080p text at 1 Mbit/s in one of 88 kB where a caret's cleanup
/// fell due.
fn hold_empty_band(st: &StripeState, d: &mut HwFrameDecision, qp: u32, coarse_pass: u32) {
    if let Some((from, _)) = st.sweep.filter(|_| coarse_pass > 0) {
        d.hold_qp = Some(qp);
        d.hold_band = Some((from, from));
    }
}

/// A refresh due on a session that sweeps it (`decide_hw_fullframe`'s `sweeps`): a sweep from the
/// top, or, with one under way, which is already refreshing the picture, nothing held, the frame
/// going at the rate control's quality: a sweep started over at every change of a blinking caret
/// would never cover the picture, and a whole held frame is what the sweep spreads. A session that
/// sweeps twice (`coarse_pass`) holds the change beside the sweep's next band instead, and covers
/// the picture once more after, since the sweep may have passed the change.
fn sweep_refresh(st: &mut StripeState, d: &mut HwFrameDecision, qp: u32, coarse_pass: u32) {
    if st.sweep.is_some() {
        d.hold_qp = None;
        st.sweep_again = coarse_pass > 0;
    } else {
        start_sweep(st, d, qp, coarse_pass);
    }
}

/// `decide_hw_fullframe` for a constant-quality session: the cleanup moves the session's own
/// quality to the paint-over one, as main's paint-over did, rather than holding a frame at a
/// quantizer. Each encoder then codes the cleanup the way it codes any frame at that quality:
/// x264's and x265's rate factor give a key frame their intra offset (about three steps finer
/// than the paint-over index), SVT-AV1 its key-frame qindex, and the encoders whose quality
/// change re-opens the session (x265, SVT-AV1, kvazaar) open on a key frame at it. A frame held
/// at the paint-over quantizer itself came out coarser than main's (SVT-AV1 49.6 against 61.0 dB,
/// x264 53.7 against 56.5 dB).
///
/// The session stays at the paint-over quality while the region stays clean: from its cleanup
/// until motion (more than a small change), so the frames Turbo sends of a still screen, or a
/// caret blinking on it, do not take a re-opening encoder back to the session's quality, a key
/// frame at it, after `QP_HYSTERESIS_LIMIT` frames. The refresh and the bursts come when
/// `cleanup_due` says, as at a constant rate, and no key-frame cleanup follows: on NVENC at CRF 25
/// and paint-over 18 it lifted the end 0.8 dB for five times the bytes, one key frame of 415 kB
/// where the refresh is 100. A requested or scheduled key frame is coded at the session's own
/// quality, as on main, and its burst at the paint-over one. An encoder whose quality change
/// re-opens it (`EncoderQuality::reopens`: x265, kvazaar, SVT-AV1) codes the refresh that moves it
/// as a key frame, as main's paint-over did.
fn decide_constant_quality(
    st: &mut StripeState,
    settings: &CaptureSettings,
    damage: Damage,
    is_animated: bool,
    recovery_idr: bool,
    encoder: EncoderQuality,
) -> HwFrameDecision {
    let normal_qp = settings.video_crf as u32;
    let paint_qp = settings.video_paintover_crf as u32;
    let burst = settings.video_paintover_burst_frames;
    let improves =
        settings.use_paint_over_quality && settings.video_paintover_crf < settings.video_crf;
    let mut cleanup = cleanup_due(
        st,
        settings.paint_over_trigger(),
        settings.paint_over_trigger(),
        improves,
        true,
        false,
        damage,
    );
    if damage.is_motion() || !improves {
        st.clean_quality = false;
    }
    if cleanup == Cleanup::Refresh && encoder.reopens && !st.clean_quality {
        cleanup = Cleanup::Key;
        st.change_mass = 0.0;
    }
    if cleanup != Cleanup::None {
        st.clean_quality = true;
    }
    let quality = if st.clean_quality {
        paint_qp
    } else {
        normal_qp
    };
    let mut d = HwFrameDecision {
        send: false,
        force_idr: false,
        target_qp: quality,
        hold_qp: None,
        hold_band: None,
        hold_change: None,
        measure: false,
        cap: None,
        refine: None,
        constant: None,
        refresh: None,
        defer: None,
    };
    if recovery_idr && cleanup == Cleanup::None {
        d.target_qp = normal_qp;
    }
    if damage.is_dirty() {
        st.h264_burst_frames_remaining = 0;
        d.send = true;
        d.force_idr = recovery_idr || cleanup == Cleanup::Key;
        return d;
    }
    if cleanup != Cleanup::None || recovery_idr {
        d.send = true;
        d.force_idr = recovery_idr || cleanup == Cleanup::Key;
        if burst > 0 {
            st.h264_burst_frames_remaining = burst;
            st.burst_held = improves;
        }
        return d;
    }
    if st.h264_burst_frames_remaining > 0 {
        st.h264_burst_frames_remaining -= 1;
        d.send = true;
        if st.burst_held {
            d.target_qp = paint_qp;
        }
        return d;
    }
    d.send = settings.video_streaming_mode || is_animated;
    d
}

/// Rows per band of the content hash a full-frame X11 session reads its damage from. A change
/// counts as every band it reaches into, so the bands are thinner than a caret is tall: one of 18
/// rows counts as four bands at most, within `SMALL_AREA` of a screen from 512 rows up, so a caret
/// or a clock reads as the small change it is wherever it stands.
pub(crate) const DAMAGE_BAND_ROWS: usize = 8;

/// Which bands of `DAMAGE_BAND_ROWS` rows of a host frame (`stride` bytes per row, `height` rows)
/// changed against the frame before, read from a content hash per band
/// (`StripeState::content_dirty`, one state per band in `bands`, with its damage blocks). The
/// bands hash in turn on the calling thread: a band takes microseconds, less than waking
/// the rayon pool for it costs, which on a many-core host spent several times the hash in CPU
/// and added milliseconds waiting on the slowest worker.
fn hash_bands(
    bands: &mut Vec<StripeState>,
    pixels: &[u8],
    stride: usize,
    height: usize,
    threshold: u32,
    duration: i32,
) -> Vec<bool> {
    let n = height.div_ceil(DAMAGE_BAND_ROWS).max(1);
    if bands.len() != n {
        bands.clear();
        bands.resize_with(n, StripeState::default);
    }
    bands
        .iter_mut()
        .enumerate()
        .map(|(i, band)| {
            let end = ((i + 1) * DAMAGE_BAND_ROWS).min(height) * stride;
            let bytes =
                &pixels[(i * DAMAGE_BAND_ROWS * stride).min(pixels.len())..end.min(pixels.len())];
            band.content_dirty(bytes, threshold, duration)
        })
        .collect()
}

/// The bands that changed by hashes taken where the frame was uploaded (`hash_next_upload`),
/// read through each band's state as the CPU's own hashes are (`StripeState::hash_dirty`).
fn hashed_bands(
    bands: &mut Vec<StripeState>,
    hashes: &[u64],
    threshold: u32,
    duration: i32,
) -> Vec<bool> {
    if bands.len() != hashes.len() {
        bands.clear();
        bands.resize_with(hashes.len(), StripeState::default);
    }
    bands
        .iter_mut()
        .zip(hashes)
        .map(|(band, &hash)| band.hash_dirty(hash, threshold, duration))
        .collect()
}

/// The damage a band hash (`hash_bands`) reads: the fraction of the bands that changed. No bands
/// read yet, before a capture's first hash, is all new.
fn band_damage(dirty: &[bool]) -> Damage {
    let changed = dirty.iter().filter(|&&d| d).count();
    if dirty.is_empty() {
        Damage::Area(1.0)
    } else if changed == 0 {
        Damage::None
    } else {
        Damage::Area(changed as f32 / dirty.len() as f32)
    }
}

/// The damage of a frame whose bands were hashed where it lies (NvFBC's, on the GPU) against the
/// hashes of the frame before, which `last` keeps: the share of the bands that changed. No hashes
/// before is all new.
pub(crate) fn hashed_damage(last: &mut Vec<u64>, hashes: Vec<u64>) -> Damage {
    let dirty: Vec<bool> = if last.len() == hashes.len() {
        hashes
            .iter()
            .zip(last.iter())
            .map(|(a, b)| a != b)
            .collect()
    } else {
        Vec::new()
    };
    *last = hashes;
    band_damage(&dirty)
}

/// The damage of a host frame against the one before it, from its band hash (`hash_bands`).
pub(crate) fn hash_damage(
    bands: &mut Vec<StripeState>,
    pixels: &[u8],
    stride: usize,
    height: usize,
    threshold: u32,
    duration: i32,
) -> Damage {
    band_damage(&hash_bands(
        bands, pixels, stride, height, threshold, duration,
    ))
}

/// The rows a band hash (`hash_bands`) found changed in a `width` x `height` frame, as
/// full-width rectangles, one per run of changed bands: the CPU path's dirty map. No bands
/// read yet is the whole frame.
fn band_rects(dirty: &[bool], width: i32, height: i32) -> Vec<Rectangle<i32, Physical>> {
    if dirty.is_empty() {
        return vec![Rectangle::new((0, 0).into(), (width, height).into())];
    }
    let mut rects = Vec::new();
    let mut run = None;
    for (i, &changed) in dirty.iter().chain(std::iter::once(&false)).enumerate() {
        match (changed, run) {
            (true, None) => run = Some(i),
            (false, Some(first)) => {
                let top = (first * DAMAGE_BAND_ROWS) as i32;
                let bottom = ((i * DAMAGE_BAND_ROWS) as i32).min(height);
                rects.push(Rectangle::new(
                    (0, top).into(),
                    (width, bottom - top).into(),
                ));
                run = None;
            }
            _ => {}
        }
    }
    rects
}

/// Run `encode` on this thread while a thread of its own hashes the frame's bands (`hash_bands`),
/// and return what `encode` returned with the bands that changed: a Turbo frame's hash kept off
/// its encode's path. A scoped thread per frame rather than the rayon pool, whose idle workers
/// spin after every wake; where no thread starts, the hash runs here after the encode. The
/// thread keeps to the CPUs sharing this one's last-level cache (`share_cache_with`)
/// on Linux.
#[allow(clippy::too_many_arguments)]
fn hash_beside<R>(
    bands: &mut Vec<StripeState>,
    pixels: &[u8],
    stride: usize,
    height: usize,
    threshold: u32,
    duration: i32,
    encode: impl FnOnce() -> R,
) -> (R, Vec<bool>) {
    #[cfg(target_os = "linux")]
    let cpu = unsafe { libc::sched_getcpu() };
    let (out, hashed) = std::thread::scope(|s| {
        let hashing = std::thread::Builder::new()
            .name("pxf-x11-hash".into())
            .spawn_scoped(s, || {
                #[cfg(target_os = "linux")]
                share_cache_with(cpu);
                hash_bands(bands, pixels, stride, height, threshold, duration)
            });
        let out = encode();
        (out, hashing.ok().map(|h| h.join().unwrap_or_default()))
    });
    let dirty =
        hashed.unwrap_or_else(|| hash_bands(bands, pixels, stride, height, threshold, duration));
    (out, dirty)
}

/// Keep this thread to the CPUs it may run on that share `cpu`'s last-level cache.
///
/// A thread started per frame is placed on the least loaded CPU, on a host of several caches
/// often under another one: its read of a frame leaves the frame's lines there, and the X
/// server's next grab into that surface waits on every one of them (a 1280x720 grab took 2.0 ms
/// against 0.9 on a four-node EPYC, the frame published that much later), while the read
/// evicts whatever else runs there. Beside the encode, which has just read the same frame, it
/// costs neither. A CPU whose caches the kernel does not list, or a cache of no CPU this thread
/// may use, leaves it where it is.
#[cfg(target_os = "linux")]
fn share_cache_with(cpu: i32) {
    static CACHES: std::sync::Mutex<std::collections::BTreeMap<i32, Option<libc::cpu_set_t>>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    if cpu < 0 {
        return;
    }
    let Some(cache) = *CACHES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(cpu)
        .or_insert_with(|| last_cache_cpus(cpu))
    else {
        return;
    };
    let size = std::mem::size_of::<libc::cpu_set_t>();
    unsafe {
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size, &mut allowed) != 0 {
            return;
        }
        let mut keep: libc::cpu_set_t = std::mem::zeroed();
        for c in 0..libc::CPU_SETSIZE as usize {
            if libc::CPU_ISSET(c, &cache) && libc::CPU_ISSET(c, &allowed) {
                libc::CPU_SET(c, &mut keep);
            }
        }
        if libc::CPU_COUNT(&keep) > 0 && !libc::CPU_EQUAL(&keep, &allowed) {
            libc::sched_setaffinity(0, size, &keep);
        }
    }
}

/// The CPUs sharing `cpu`'s last-level cache, the highest level its sysfs cache entries list.
#[cfg(target_os = "linux")]
fn last_cache_cpus(cpu: i32) -> Option<libc::cpu_set_t> {
    let (_, list) = std::fs::read_dir(format!("/sys/devices/system/cpu/cpu{cpu}/cache"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let dir = entry.path();
            let level: u32 = std::fs::read_to_string(dir.join("level"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            Some((
                level,
                std::fs::read_to_string(dir.join("shared_cpu_list")).ok()?,
            ))
        })
        .max_by_key(|(level, _)| *level)?;
    cpu_list(&list)
}

/// A kernel CPU list ("0-3,32-35") as a set.
#[cfg(target_os = "linux")]
fn cpu_list(list: &str) -> Option<libc::cpu_set_t> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for part in list.trim().split(',').filter(|p| !p.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        for c in first.parse::<usize>().ok()?..=last.parse::<usize>().ok()? {
            if c < libc::CPU_SETSIZE as usize {
                unsafe { libc::CPU_SET(c, &mut set) };
            }
        }
    }
    (unsafe { libc::CPU_COUNT(&set) } > 0).then_some(set)
}

/// Everything the X11 host-ARGB path has to remember between frames.
///
/// Unlike the Wayland backend, X11 capture over XShm has no compositor to report every change, so
/// this context holds the state that stands in for that missing damage signal: the per-stripe
/// hashes and the persistent encoder session that let `process()` discover damage by comparing
/// content frame-to-frame. A source that does report every change (the shared framebuffer's
/// watch) is read through `process_reported` instead, as Wayland's compositor damage is. A
/// full-frame encoder runs through `decide_hw_fullframe`; the CPU path (striped JPEG, or software
/// H.264) runs through `encode_cpu` with `hash_damage=true`.
///
/// Recording fan-out (socket sink and MP4 recorder) is handled at the delivery layer; a
/// consumer needing a keyframe goes through [`X11Pipeline::request_idr`] like everyone else.
pub struct X11Pipeline {
    settings: CaptureSettings,
    stripes: Vec<StripeState>,
    /// The full-frame encoder, or `None` for the CPU path.
    hw: Option<FrameEncoder>,
    hw_state: StripeState,
    /// The content hashes of a full-frame session, one per band of `DAMAGE_BAND_ROWS` rows.
    bands: Vec<StripeState>,
    /// The bands of the Turbo frames hashed on the CPU before their encode where the session
    /// hashes its frames on the device (`FrameEncoder::hash_next_upload`): kept apart from
    /// `bands`, which holds the device's hashes, a different function of the same picture.
    checked: Vec<StripeState>,
    /// The bands the content hash found changed in the frame before this one, which a Turbo
    /// frame reads (`process`); empty until the first hash.
    turbo_dirty: Vec<bool>,
    /// Whether the next frame whose source reports every change (`process_reported`) counts as
    /// changed whole whatever it reports: the first this pipeline codes, or the first at a new
    /// size, which the source reports against a picture the pipeline never had.
    report_whole: bool,
    frame_counter: u16,
    pending_force_idr: bool,
    /// Consecutive hardware encode failures and whether this pipeline already spent its one
    /// rebuild; together they drive `recover_hw`.
    hw_error_streak: u32,
    hw_rebuilt: bool,
    /// The cleanup quality (`HwFrameDecision::cleanup_quality`) and key frame the last full frame
    /// was decided on, and the ones it was coded with.
    #[cfg(test)]
    hold: [(Option<u32>, bool); 2],
    /// Where the frames come from, which a fallback changes to the host.
    source: FrameSource,
    /// The backend the log lines name.
    tag: &'static str,
}

/// The full-frame encoder of `settings` for frames from `source`, or, where nothing reads that
/// source, for host frames, which `source` then says.
fn select_reading(
    settings: &mut CaptureSettings,
    source: &mut FrameSource,
    tag: &str,
) -> Option<FrameEncoder> {
    let selected = encoders::select_frame_encoder(settings, *source, None, tag);
    if selected.is_some() || matches!(source, FrameSource::Host { .. }) {
        return selected;
    }
    *source = FrameSource::Host { rgba: false };
    encoders::select_frame_encoder(settings, *source, None, tag)
}

impl X11Pipeline {
    /// Build the context, choosing the full-frame encoder for the X11 host-BGRA path through
    /// the shared ladder (`select_frame_encoder`): the hardware backend the encode node's driver
    /// selects, then the codec's software encoder, or the CPU path for JPEG and
    /// H.264. A codec no backend serves falls through to the video codecs the host does serve,
    /// JPEG last.
    pub fn new(settings: CaptureSettings) -> Self {
        Self::reading(settings, FrameSource::Host { rgba: false }, "X11")
    }

    /// [`Self::new`] for another capture, whose frames come from `source` and whose log lines name
    /// it (`tag`). Where no session reads that source, the pipeline takes host BGRA frames
    /// ([`Self::source`]).
    pub fn reading(
        mut settings: CaptureSettings,
        mut source: FrameSource,
        tag: &'static str,
    ) -> Self {
        let hw = select_reading(&mut settings, &mut source, tag);
        let pipeline = Self {
            settings,
            stripes: Vec::new(),
            hw,
            hw_state: StripeState::default(),
            bands: Vec::new(),
            checked: Vec::new(),
            turbo_dirty: Vec::new(),
            report_whole: true,
            frame_counter: 0,
            pending_force_idr: false,
            hw_error_streak: 0,
            hw_rebuilt: false,
            #[cfg(test)]
            hold: [(None, false); 2],
            source,
            tag,
        };
        pipeline.record_stream();
        pipeline
    }

    /// Put the session this pipeline settled on into the capture's report.
    fn record_stream(&self) {
        crate::report::stream(
            &self.settings,
            encoders::software::stripe_count(self.settings.height, self.settings.codec),
            self.hw
                .as_ref()
                .map(|enc| (enc.backend_name(), enc.is_hardware())),
            encoders::session_fullcolor(self.hw.as_ref(), &self.settings),
            encoders::session_full_range(self.hw.as_ref(), &self.settings),
        );
        crate::report::bit_depth(encoders::session_bit_depth(
            self.hw.as_ref(),
            &self.settings,
        ));
        crate::report::capped(encoders::session_capped(self.hw.as_ref(), &self.settings));
    }

    /// React to a streak of hardware encode failures: rebuild the session once with the startup
    /// selection, and demote to the software encoder when a fresh session fails the same way.
    /// A session whose encodes keep failing still constructs, so the rebuild only counts as
    /// recovery until an encode succeeds; otherwise the stream would rebuild in a loop and never
    /// demote. Streaming nothing forever is not an option.
    ///
    /// The demote is the last rung: the software path has no encode-error streak of its own, so
    /// once the pipeline lands there it is never re-entered.
    fn recover_hw(&mut self) {
        self.hw_error_streak = 0;
        if self.hw_rebuilt {
            eprintln!(
                "[{}] HW encoder unrecoverable; demoting to software encoding ({}).",
                self.tag,
                crate::encoders::software_library(self.settings.codec)
            );
            // The broken session is released before its replacement is built: these failures
            // are usually device memory pressure, and holding both at once is what would make
            // the replacement fail too.
            self.hw = None;
            self.settings.use_cpu = true;
            self.source = FrameSource::Host { rgba: false };
            self.hw = select_reading(&mut self.settings, &mut self.source, self.tag);
            crate::report::encoder_reason(
                "the hardware encoder failed repeatedly and was given up",
            );
        } else {
            eprintln!(
                "[{}] rebuilding HW encoder after repeated encode errors.",
                self.tag
            );
            self.hw = None;
            self.hw = select_reading(&mut self.settings, &mut self.source, self.tag);
            self.hw_rebuilt = true;
        }
        self.record_stream();
        self.hw_state = StripeState::default();
        self.stripes.clear();
        self.pending_force_idr = true;
    }

    /// Continue a stream another encoder began at its next frame number, so its clients see the
    /// numbers run on.
    pub fn renumber_from(&mut self, next_frame: u16) {
        self.frame_counter = next_frame;
    }

    /// Request an on-demand keyframe on the next processed frame.
    pub fn request_idr(&mut self) {
        self.pending_force_idr = true;
    }

    /// Apply what the consumers say of a frame (`FrameEncoder::take_report`): a loss leaves it and
    /// every frame after it out of the predictions, a key frame where the encoder cannot.
    pub fn take_report(&mut self, report: crate::encoders::reference::ReferenceReport) {
        use crate::encoders::reference::ReferenceReport;
        self.hw_state.take_report(report);
        self.stripes
            .iter_mut()
            .for_each(|st| st.take_report(report));
        let taken = match (self.hw.as_mut(), report) {
            (Some(enc), report) => enc.take_report(report),
            (None, ReferenceReport::Lost(frame_id) | ReferenceReport::Withheld(frame_id)) => {
                invalidate_reference(&mut self.stripes, frame_id)
            }
            (None, ReferenceReport::Held(frame_id)) => {
                acknowledge_reference(&mut self.stripes, frame_id, true);
                true
            }
            (None, ReferenceReport::Sent(frame_id)) => {
                acknowledge_reference(&mut self.stripes, frame_id, false);
                true
            }
        };
        if !taken {
            self.pending_force_idr = true;
        }
    }

    /// The encoder's name for the stream log: the hardware backend, the software library of a
    /// full-frame session, or `CPU` with the library of the CPU path.
    pub fn encoder_name(&self) -> String {
        match &self.hw {
            Some(enc) if enc.is_hardware() => enc.backend_name().to_string(),
            Some(enc) => format!("CPU ({})", enc.backend_name()),
            None if !self.settings.codec.is_video() => "CPU (turbojpeg)".to_string(),
            None => format!("CPU ({})", crate::encoders::software_library(Codec::H264)),
        }
    }

    /// Where the pipeline reads its frames from now: host frames once no session reads what it was
    /// made for.
    pub fn source(&self) -> FrameSource {
        self.source
    }

    /// Whether the session streams video with its chroma subsampled, which a still screen's
    /// exact pixels (`still`) are laid over.
    pub fn subsamples(&self) -> bool {
        self.settings.codec.is_video()
            && !encoders::session_fullcolor(self.hw.as_ref(), &self.settings)
    }

    /// Whether the session codes H.264 in software, whose frames wait for room
    /// (`CaptureSettings::frame_room`).
    pub fn waits_for_room(&self) -> bool {
        self.hw.is_none() && self.settings.codec.is_video()
    }

    /// The codec the pipeline actually emits, after any demotion.
    pub fn codec(&self) -> Codec {
        self.settings.codec
    }

    /// Whether the pipeline encodes on a GPU.
    pub fn is_hardware(&self) -> bool {
        self.hw.as_ref().is_some_and(|enc| enc.is_hardware())
    }

    /// Whether the session runs its constant quality under the peak of its bitrate
    /// (`encoders::session_capped`), for this pipeline's stream log.
    pub fn capped(&self) -> bool {
        encoders::session_capped(self.hw.as_ref(), &self.settings)
    }

    /// The encoder's one rate control where its backend has one alone
    /// (`FrameEncoder::fixed_rate_control`), for this pipeline's stream log.
    pub fn fixed_rate_control(&self) -> Option<&'static str> {
        self.hw.as_ref().and_then(FrameEncoder::fixed_rate_control)
    }

    /// Whether the encoder holds a cleanup at the quantizer asked for
    /// (`FrameEncoder::holds_quantizer`, `software::stripes_hold_quantizer`), for this
    /// pipeline's stream log.
    pub fn holds_quantizer(&self) -> bool {
        self.hw.as_ref().map_or_else(
            || crate::encoders::software::stripes_hold_quantizer(&self.settings),
            FrameEncoder::holds_quantizer,
        )
    }

    /// The `Colorspace:` field for this pipeline's stream log, describing what its encoder settled
    /// on: a hardware session only reaches 4:4:4 when the device carries it, the software path
    /// only when the build's encoder for the codec does.
    pub fn colorspace_desc(&self) -> &'static str {
        let fullcolor = encoders::session_fullcolor(self.hw.as_ref(), &self.settings);
        crate::encoders::colorspace_desc(
            fullcolor,
            encoders::session_full_range(self.hw.as_ref(), &self.settings),
        )
    }

    /// The `Stream settings active` line of the log for this pipeline, made for `settings`.
    pub fn settings_line(&self, settings: &CaptureSettings) -> String {
        let mut line = format!(
            "[{}] Stream settings active -> Res: {}x{} | FPS: {:.1} | Encoder: {}",
            self.tag,
            settings.width,
            settings.height,
            settings.target_fps,
            self.encoder_name()
        );
        let fixed = self.fixed_rate_control();
        let paint_over = encoders::paint_over_desc(settings, fixed, self.holds_quantizer());
        if self.codec().is_video() {
            line.push_str(&format!(
                " | Mode: {} | {}",
                self.codec().display(),
                encoders::rate_desc(settings, fixed, self.capped())
            ));
        } else {
            line.push_str(&format!(
                " | Mode: JPEG | Quality: {}",
                settings.jpeg_quality
            ));
        }
        if let Some(paint_over) = paint_over {
            line.push_str(&format!(" | {paint_over}"));
        }
        if self.codec().is_video() {
            line.push_str(&format!(" | Colorspace: {}", self.colorspace_desc()));
        }
        line.push_str(&format!(
            " | Damage Thresh: {}f | Damage Dur: {}f",
            settings.damage_block_threshold, settings.damage_block_duration
        ));
        line
    }

    /// Stop reading any memory or texture of the capture's, ahead of its end: a session keeps
    /// what it registered with its device until told.
    pub fn leave_source(&mut self) {
        self.release_input();
        if let Some(FrameEncoder::Nvenc(enc)) = &mut self.hw {
            enc.release_pinned_hosts();
        }
    }

    /// Adapt the live pipeline to recreated capture surfaces without rebuilding it.
    ///
    /// # Arguments
    ///
    /// * `settings` - New geometry plus current live rates.
    /// * `size_changed` - Whether the capture dimensions changed.
    ///
    /// # Returns
    ///
    /// `true` if the pipeline was successfully adapted in place; `false` when the active encoder
    /// cannot follow (VAAPI on resize), or the CPU path stands where an engine
    /// may take the new size (one that refused the old size, past its maximum), and the caller
    /// must rebuild.
    pub fn reshape(&mut self, settings: &CaptureSettings, size_changed: bool) -> bool {
        // A demotion (`recover_hw`) holds for the pipeline's life.
        let demoted = self.settings.use_cpu;
        self.report_whole |= size_changed;
        if !size_changed {
            if let Some(FrameEncoder::Nvenc(enc)) = &mut self.hw {
                enc.release_pinned_hosts();
            }
            self.settings = settings.clone();
            self.settings.use_cpu |= demoted;
            return true;
        }
        match &mut self.hw {
            Some(FrameEncoder::Nvenc(enc)) => {
                if let Err(e) = enc.reconfigure_resolution(settings) {
                    eprintln!(
                        "[{}] NVENC in-place resize unavailable ({e}); rebuilding",
                        self.tag
                    );
                    return false;
                }
            }
            None => {
                if self.settings.codec.is_video()
                    && self.settings.codec == settings.codec
                    && !demoted
                    && encoders::engine_may_serve(settings)
                {
                    return false;
                }
            }
            _ => return false,
        }
        let codec = self.settings.codec;
        self.settings = settings.clone();
        self.settings.codec = codec;
        self.settings.use_cpu |= demoted;
        self.stripes.clear();
        self.hw_state = StripeState::default();
        self.turbo_dirty.clear();
        true
    }

    /// Apply a runtime rate-control / framerate change: the CBR target bitrate + VBV (kbps /
    /// kb; ignored unless CBR is active) and the target fps. NVENC and libvpx reconfigure their
    /// live session; SVT-AV1 and x265 take a new bitrate live where the library can and re-open
    /// otherwise, as kvazaar always does; a VA-API session takes a constant-rate target
    /// with the next picture and starts a new sequence for any other change; the CPU path
    /// picks the new values up on the next `process()` (encode_cpu reads the updated settings
    /// and reconfigures its encoder).
    pub fn update_rate(&mut self, bitrate_kbps: i32, vbv_multiplier: f64, fps: f64) {
        self.settings.video_bitrate_kbps = bitrate_kbps;
        if self.settings.video_cbr_mode {
            self.hw_state.rate_rose(bitrate_kbps);
            self.stripes
                .iter_mut()
                .for_each(|st| st.rate_rose(bitrate_kbps));
        }
        self.settings.video_vbv_multiplier = vbv_multiplier;
        if fps > 0.0 {
            self.settings.target_fps = fps;
        }
        if let Some(enc) = self.hw.as_mut()
            && let Err(e) = enc.reconfigure_rate(&self.settings)
        {
            // The failed re-open left the session without a codec context, so it goes
            // through the rebuild-or-demote ladder instead of being encoded into.
            eprintln!("[{}] rate reconfigure failed: {e}", self.tag);
            self.recover_hw();
        }
    }

    /// Take the rate the path carries (`CaptureSettings::video_link_kbps`), which the next
    /// process() reads.
    pub fn set_link_rate(&mut self, kbps: i32) {
        self.settings.video_link_kbps = kbps;
    }

    /// Apply live per-frame tunables (quality, paint-over, streaming mode, keyframe
    /// cadence); every encoder re-reads them from the settings on the next process(), but for a
    /// hardware session's reference depth (`FrameEncoder::deepen_references`).
    pub fn update_tunables(&mut self, t: &crate::LiveTunables) {
        t.apply_to(&mut self.settings);
        if let Some(enc) = self.hw.as_mut() {
            enc.deepen_references(&self.settings);
        }
    }

    /// Encode one host-ARGB frame and return the encoded stripes.
    ///
    /// Damage is read from the content hash (`hash_bands`). Without Turbo the hash decides whether
    /// a frame (or a stripe) is sent, so it runs first. Turbo sends every video frame, and only
    /// its cleanup reads the damage, so there the frame's hash runs beside its encode
    /// (`hash_beside`) and the cleanup reads the frame before's (`turbo_dirty`; the CPU path
    /// as the rows it maps onto its regions): the hash, a millisecond and a half at 1080p and six
    /// at 4K, stays off the path to the client. A frame the cleanup codes at its own quality is
    /// hashed before its encode instead, so a change landing on it is coded at the session's.
    /// With the paint-over off nothing reads it, and Turbo hashes nothing.
    ///
    /// # Arguments
    ///
    /// * `argb` - Packed BGRA pixel buffer (B,G,R,A byte order, `stride` bytes per row).
    /// * `stride` - Bytes per row (must equal `width * 4` for the software path).
    ///
    /// # Returns
    ///
    /// Vec of [`EncodedStripe`] — empty when nothing changed.
    pub fn process(&mut self, argb: &[u8], stride: usize) -> Vec<EncodedStripe> {
        self.process_damaged(argb, stride, &[])
    }

    /// [`Self::process`] for a frame whose source says where it changed (`changed`, in the
    /// frame's coordinates), which places the change within each region for its block ledger
    /// (`ledger`); the content hash still decides which regions changed, and one it finds
    /// changed that no rectangle reaches counts as changed whole.
    pub fn process_damaged(
        &mut self,
        argb: &[u8],
        stride: usize,
        changed: &[Rectangle<i32, Physical>],
    ) -> Vec<EncodedStripe> {
        self.process_frame(
            Payload::bgra(argb, stride),
            None,
            Changed::At(changed),
            false,
        )
    }

    /// [`Self::process`] for a frame whose source reports every change it made (`changed`):
    /// the rectangles decide what changed, as a compositor's damage does on Wayland, and no
    /// content hash is taken. Hashing the frame only to learn what the source already said cost
    /// 0.84 ms of every 2560x1600 frame on the capture's critical path.
    pub fn process_reported(
        &mut self,
        argb: &[u8],
        stride: usize,
        changed: &[Rectangle<i32, Physical>],
    ) -> Vec<EncodedStripe> {
        self.process_frame(
            Payload::bgra(argb, stride),
            None,
            Changed::At(changed),
            true,
        )
    }

    /// [`Self::process_reported`] for a frame its capture already converted to the picture the
    /// session encodes (`planes`, in [`Self::host_planes`]' layout); `argb` is left unread. An
    /// x264 session reads the picture through the next frame's encode ([`Self::held_input`]);
    /// libvpx, the software HEVC session, and SVT-AV1 copy it in as they encode.
    pub fn process_reported_planes(
        &mut self,
        argb: &[u8],
        stride: usize,
        planes: &HostPlanes,
        changed: &[Rectangle<i32, Physical>],
    ) -> Vec<EncodedStripe> {
        self.process_frame(
            Payload::bgra(argb, stride),
            Some(planes),
            Changed::At(changed),
            true,
        )
    }

    /// Encode one picture of a capture (`capturer`) from where it lies. Its capture reports every
    /// change, so what it says is where the picture changed; one it cannot place is found by the
    /// content hash in rows, and taken as a change of unknown extent in a texture.
    pub fn process_picture(
        &mut self,
        payload: Payload<'_>,
        changed: Changed<'_>,
    ) -> Vec<EncodedStripe> {
        let hashed =
            matches!(changed, Changed::Somewhere) && matches!(payload, Payload::Rows { .. });
        if hashed {
            self.report_whole = false;
        }
        self.process_frame(payload, None, changed, !hashed)
    }

    /// The picture the session still reads after the last frame's encode returned, by its
    /// [`HostPlanes::id`], which its owner leaves unchanged until a later encode stops naming it
    /// or [`Self::release_input`].
    pub fn held_input(&self) -> Option<*const u8> {
        held_input(&self.stripes)
    }

    /// Stop the session reading the picture it holds ([`Self::held_input`]).
    pub fn release_input(&mut self) {
        release_input(&mut self.stripes);
    }

    /// Whether the session's device reads the packed frames it is handed by DMA
    /// (`FrameEncoder::reads_by_dma`), no CPU reading them.
    pub fn reads_by_dma(&self) -> bool {
        self.hw.as_ref().is_some_and(FrameEncoder::reads_by_dma)
    }

    /// The 8-bit 4:2:0 picture a capture may convert for this pipeline itself, in the layout its
    /// session encodes: NV12 laid out for x264 (`Nv12Planes`) for the x264 session of the CPU
    /// path, the planes libvpx, the software HEVC session, and SVT-AV1 copy in for theirs
    /// (`FrameEncoder::host_planes`), and none for any other.
    pub fn host_planes(&self) -> Option<PlaneLayout> {
        match &self.hw {
            Some(enc) => enc.host_planes(),
            None => (cfg!(feature = "gpl")
                && self.settings.codec == Codec::H264
                && !self.settings.video_fullcolor
                && encoders::software::h264_bit_depth(&self.settings) == 8)
                .then_some(PlaneLayout::Nv12),
        }
    }

    /// Every entry point above: a frame whose changes its source reports where `reported`, else
    /// found by the content hash, from `planes` where the capture converted the frame itself.
    fn process_frame(
        &mut self,
        payload: Payload<'_>,
        planes: Option<&HostPlanes>,
        changed: Changed<'_>,
        reported: bool,
    ) -> Vec<EncodedStripe> {
        let (argb, stride) = payload.rows();
        let width = self.settings.width;
        let height = self.settings.height;
        let whole = [Rectangle::new((0, 0).into(), (width, height).into())];
        let changed = if reported && std::mem::take(&mut self.report_whole) {
            Changed::At(&whole)
        } else {
            changed
        };
        // Where the frame changed: a change of unknown place counts as none where the content hash
        // finds it, and is told apart where nothing does.
        let (changed, placed) = match changed {
            Changed::At(rects) => (rects, true),
            Changed::Nothing => (&[][..], true),
            Changed::Somewhere => (&[][..], !reported),
        };
        let requested = self.pending_force_idr;
        let threshold = self.settings.damage_block_threshold;
        let duration = self.settings.damage_block_duration as i32;

        let out = if self.hw.is_some() {
            let turbo = self.settings.video_streaming_mode;
            let damage = if !placed {
                Damage::Unknown
            } else if reported {
                Damage::of_rects(changed, width, height)
            } else if turbo {
                band_damage(&self.turbo_dirty)
            } else {
                hash_damage(
                    &mut self.bands,
                    argb,
                    stride,
                    height as usize,
                    threshold,
                    duration,
                )
            };
            if self
                .hw
                .as_mut()
                .is_some_and(FrameEncoder::take_lost_cleanup)
            {
                self.hw_state.lost_frame();
            }
            let quality = EncoderQuality::of(self.hw.as_ref().unwrap());
            let mut d = decide_hw_fullframe(
                &mut self.hw_state,
                &self.settings,
                self.frame_counter,
                damage,
                false,
                requested,
                quality,
            );
            // A Turbo frame is decided on the hash of the one before, so a frame coded whole at
            // a cleanup's quality, or capped and coded again at the coarsest, could carry a change
            // it was not decided for, coded at that quality. Such a frame is hashed before it is
            // encoded instead of beside it, and one that moved is coded as motion is: at the
            // session's quality, uncapped, and a key frame only where one is due. A held band
            // needs none of this: the rest of its frame is held at the coarsest quantizer.
            let normal = self.settings.video_crf as u32;
            #[cfg(test)]
            let decided = (d.cleanup_quality(normal), d.force_idr);
            let mut hashed = None;
            let on_device = turbo
                && !reported
                && self.settings.cleans_up()
                && d.send
                && self
                    .hw
                    .as_mut()
                    .unwrap()
                    .hash_next_upload(DAMAGE_BAND_ROWS as u32);
            if turbo
                && !reported
                && self.settings.cleans_up()
                && d.send
                && (d.cleanup_quality(normal).is_some() || d.cap.is_some() && d.hold_band.is_none())
            {
                let dirty = hash_bands(
                    if on_device {
                        &mut self.checked
                    } else {
                        &mut self.bands
                    },
                    argb,
                    stride,
                    height as usize,
                    threshold,
                    duration,
                );
                if band_damage(&dirty).is_motion() {
                    d.hold_qp = None;
                    d.cap = None;
                    d.target_qp = normal;
                    d.force_idr = requested
                        || self.hw_state.scheduled_key(
                            periodic_idr_due(&self.settings, self.frame_counter),
                            true,
                        );
                }
                hashed = Some(dirty);
            }
            #[cfg(test)]
            {
                self.hold = [decided, (d.cleanup_quality(normal), d.force_idr)];
            }
            self.hw_state.hash_changed = self
                .bands
                .iter()
                .chain(&self.checked)
                .any(|band| band.hash_changed);
            // Whether a rate binds the frame, read once before it is coded: the encode may bind
            // or release the session, and the frame was coded as it stood before.
            let bound = self
                .hw
                .as_ref()
                .unwrap()
                .rate_bound(self.settings.video_cbr_mode);
            {
                let enc = self.hw.as_ref().unwrap();
                plan_refinement(
                    &mut self.hw_state,
                    &self.settings,
                    &mut d,
                    damage,
                    placed.then_some(changed),
                    enc.refines(),
                    enc.last_quality(),
                    bound,
                );
            }
            let fc = u64::from(self.frame_counter);
            if !d.send && !self.hw.as_ref().unwrap().holds_frame() {
                self.hw.as_mut().unwrap().idle();
            }
            if d.send || self.hw.as_ref().unwrap().holds_frame() {
                let force_idr = d.force_idr;
                let enc = self.hw.as_mut().unwrap();
                d.prepare(enc);
                // A Turbo paint-over reads the bands the frame before changed: hashed on the
                // device where NVENC uploads the frame, beside its encode, else on a thread
                // beside it (`hash_beside`).
                let beside = hashed.is_none() && turbo && !reported && self.settings.cleans_up();
                let mut encode = || {
                    if !d.send {
                        enc.push_held(fc)
                    } else if let Some(planes) = planes.and_then(HostPlanes::i420) {
                        enc.encode_planes(planes, fc, d.target_qp, force_idr)
                    } else {
                        enc.encode(payload, fc, d.target_qp, force_idr)
                    }
                };
                let res = if on_device {
                    let res = encode();
                    self.turbo_dirty = match (enc.take_upload_hashes(), hashed) {
                        (Some(hashes), _) => {
                            hashed_bands(&mut self.bands, &hashes, threshold, duration)
                        }
                        (None, Some(dirty)) => dirty,
                        (None, None) => hash_bands(
                            &mut self.bands,
                            argb,
                            stride,
                            height as usize,
                            threshold,
                            duration,
                        ),
                    };
                    res
                } else if let Some(dirty) = hashed {
                    self.turbo_dirty = dirty;
                    encode()
                } else if beside {
                    let (res, dirty) = hash_beside(
                        &mut self.bands,
                        argb,
                        stride,
                        height as usize,
                        threshold,
                        duration,
                        encode,
                    );
                    self.turbo_dirty = dirty;
                    res
                } else {
                    self.turbo_dirty.clear();
                    encode()
                };
                let bytes = res.as_ref().map_or(0, Vec::len);
                refinement_coded(
                    &mut self.hw_state,
                    &self.settings,
                    &d,
                    EncoderQuality::of(enc),
                    (self.frame_counter, enc.last_reference()),
                    bytes,
                    bound,
                    enc.coded_capped(),
                );
                match res {
                    Ok(data) if !data.is_empty() => {
                        self.hw_error_streak = 0;
                        self.hw_rebuilt = false;
                        let codec = self.settings.codec;
                        enc.delivered_units(data, self.frame_counter)
                            .into_iter()
                            .map(|(data, id, reference)| EncodedStripe {
                                data: Arc::new(data),
                                codec,
                                stripe_y_start: 0,
                                stripe_height: height,
                                frame_id: i32::from(id),
                                timing: Default::default(),
                                reference,
                            })
                            .collect()
                    }
                    Ok(_) => {
                        self.hw_error_streak = 0;
                        self.hw_rebuilt = false;
                        Vec::new()
                    }
                    Err(e) => {
                        // One line per recovery window: a session failing at frame rate would
                        // otherwise write a line per frame for the life of the capture.
                        if self
                            .hw_error_streak
                            .is_multiple_of(crate::HW_ERROR_RECOVERY_THRESHOLD)
                        {
                            eprintln!("[{}] HW encode error: {e}", self.tag);
                        }
                        self.hw_error_streak = self.hw_error_streak.saturating_add(1);
                        if self.hw_error_streak >= crate::HW_ERROR_RECOVERY_THRESHOLD {
                            self.recover_hw();
                        }
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            }
        } else {
            debug_assert_eq!(
                stride,
                width as usize * 4,
                "software encode path assumes tightly-packed rows (stride == width*4)"
            );
            if self.settings.codec.is_video() && self.settings.video_streaming_mode && !reported {
                // As a full frame above: a frame that codes a stripe at the paint-over quality
                // while it holds still, or that a constant rate's cleanup or burst sends, is
                // hashed before it is encoded, and decided on its own change as well as the one
                // before. Only that frame's rectangles are its own change, outside which the
                // encoder may code blocks as constant.
                let hashed = (self.settings.cleans_up()
                    && (stripes_held_still(&self.stripes, &self.settings)
                        || stripes_in_burst(&self.stripes, &self.settings)))
                .then(|| {
                    hash_bands(
                        &mut self.bands,
                        argb,
                        stride,
                        height as usize,
                        threshold,
                        duration,
                    )
                });
                let rects = match &hashed {
                    Some(dirty) => {
                        let seen: Vec<bool> = dirty
                            .iter()
                            .enumerate()
                            .map(|(i, &d)| d || self.turbo_dirty.get(i).is_none_or(|&b| b))
                            .collect();
                        band_rects(&seen, width, height)
                    }
                    None => band_rects(&self.turbo_dirty, width, height),
                };
                let (stripes, settings) = (&mut self.stripes, &self.settings);
                let current = hashed.is_some();
                let mut encode = || {
                    encode_cpu_from(
                        stripes,
                        argb,
                        None,
                        width,
                        height,
                        &rects,
                        current,
                        settings,
                        self.frame_counter,
                        false,
                        false,
                        requested,
                    )
                };
                if let Some(dirty) = hashed {
                    self.turbo_dirty = dirty;
                    encode()
                } else if self.settings.cleans_up() {
                    let (out, dirty) = hash_beside(
                        &mut self.bands,
                        argb,
                        stride,
                        height as usize,
                        threshold,
                        duration,
                        encode,
                    );
                    self.turbo_dirty = dirty;
                    out
                } else {
                    self.turbo_dirty.clear();
                    encode()
                }
            } else {
                encode_cpu_from(
                    &mut self.stripes,
                    argb,
                    planes.and_then(HostPlanes::nv12),
                    width,
                    height,
                    changed,
                    true,
                    &self.settings,
                    self.frame_counter,
                    false,
                    !reported,
                    requested,
                )
            }
        };

        // An unserved request stays armed: on an infinite GOP an IDR lost to an encode
        // error or skip would never self-heal, leaving a joining consumer with an
        // undecodable stream. A rebuilt or demoted encoder arms one the same way, which
        // is what the second read of the flag picks up.
        self.pending_force_idr = (requested || self.pending_force_idr) && out.is_empty();
        self.frame_counter = self.frame_counter.wrapping_add(1);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An encoder that holds a quantizer and reports no quality of its own.
    const HOLDS: EncoderQuality = EncoderQuality {
        last: None,
        bytes: None,
        holds: true,
        reopens: false,
        keys: true,
        band: None,
        coarse_pass: 0,
        measures: false,
        psnr: None,
        refit: None,
        follows_cap: false,
        finer: 0,
        ends_on_key: false,
        fine: None,
    };

    /// A settings block for the hardware full-frame policy: a constant rate, whose cleanup holds
    /// its frames (`HOLDS` reports no quality of its own, so the cleanup always improves),
    /// paint-over on and clearly finer than normal, a short burst, a short trigger, and no
    /// scheduled IDR. `crf_settings` is the constant-quality one.
    fn hw_settings() -> CaptureSettings {
        CaptureSettings {
            codec: Codec::H264,
            video_cbr_mode: true,
            video_crf: 25,
            video_paintover_crf: 10,
            video_paintover_burst_frames: 3,
            paint_over_trigger_frames: 2,
            use_paint_over_quality: true,
            video_streaming_mode: false,
            keyframe_interval_s: 0.0,
            target_fps: 60.0,
            ..Default::default()
        }
    }

    /// `hw_settings` at a constant quality.
    fn crf_settings() -> CaptureSettings {
        CaptureSettings {
            video_cbr_mode: false,
            ..hw_settings()
        }
    }

    /// Drive the policy through `frames` frames of `damage`, returning the decisions.
    fn run(
        st: &mut StripeState,
        s: &CaptureSettings,
        damage: Damage,
        frames: usize,
    ) -> Vec<HwFrameDecision> {
        (0..frames)
            .map(|i| decide_hw_fullframe(st, s, i as u16 + 1, damage, false, false, HOLDS))
            .collect()
    }

    /// Once motion stops a constant-rate session's screen is cleaned up whether Turbo sends every
    /// frame or not: a refresh held at the paint-over quantizer after the trigger, a key frame
    /// held there once it has held still four trigger periods, each followed by the recovery
    /// burst, then silence (or Turbo's frames at the session quality).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_kernel_cpu_list_reads_as_its_cpus() {
        let set = cpu_list("0-3,32-35\n").unwrap();
        let cpus: Vec<usize> = (0..64)
            .filter(|&c| unsafe { libc::CPU_ISSET(c, &set) })
            .collect();
        assert_eq!(cpus, [0, 1, 2, 3, 32, 33, 34, 35]);
        assert!(cpu_list("").is_none());
        assert!(cpu_list("x").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_hash_thread_keeps_to_cpus_it_was_allowed() {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let cpu = unsafe { libc::sched_getcpu() };
        let (before, after) = std::thread::spawn(move || unsafe {
            let mut before: libc::cpu_set_t = std::mem::zeroed();
            libc::sched_getaffinity(0, size, &mut before);
            share_cache_with(cpu);
            let mut after: libc::cpu_set_t = std::mem::zeroed();
            libc::sched_getaffinity(0, size, &mut after);
            (before, after)
        })
        .join()
        .unwrap();
        let within = |set: &libc::cpu_set_t, of: &libc::cpu_set_t| {
            (0..libc::CPU_SETSIZE as usize)
                .all(|c| unsafe { !libc::CPU_ISSET(c, set) || libc::CPU_ISSET(c, of) })
        };
        assert!(unsafe { libc::CPU_COUNT(&after) } > 0 && within(&after, &before));
        if let Some(cache) = last_cache_cpus(cpu) {
            assert!(within(&after, &cache) || unsafe { libc::CPU_EQUAL(&after, &before) });
        }
    }

    #[test]
    fn a_still_screen_is_cleaned_up_whatever_turbo_sends() {
        for turbo in [false, true] {
            let s = CaptureSettings {
                video_streaming_mode: turbo,
                ..hw_settings()
            };
            let paint = Some(s.video_paintover_crf as u32);
            let mut st = StripeState::default();
            let moving = run(&mut st, &s, Damage::Area(1.0), 3);
            assert!(
                moving
                    .iter()
                    .all(|d| d.send && !d.force_idr && d.hold_qp.is_none()),
                "motion sends at the session quality"
            );
            let still = run(&mut st, &s, Damage::None, 16);
            let sent: Vec<(usize, bool, Option<u32>)> = still
                .iter()
                .enumerate()
                .filter(|(_, d)| d.send)
                .map(|(i, d)| (i + 1, d.force_idr, d.hold_qp))
                .collect();
            let cleanups = vec![
                (2, false, paint),
                (3, false, paint),
                (4, false, paint),
                (5, false, paint),
                (8, true, paint),
                (9, false, paint),
                (10, false, paint),
                (11, false, paint),
            ];
            if !turbo {
                assert_eq!(
                    sent, cleanups,
                    "a refresh at the trigger and a key four triggers in, each with its burst held"
                );
            } else {
                assert_eq!(sent.len(), 16, "Turbo sends every frame");
                let held: Vec<(usize, bool, Option<u32>)> =
                    sent.into_iter().filter(|r| r.2.is_some()).collect();
                assert_eq!(held, cleanups, "the same cleanups under Turbo");
            }
            assert!(
                still.iter().all(|d| d.target_qp == s.video_crf as u32),
                "the session's own quality is left alone"
            );
        }
    }

    /// Under a constant rate the refresh and its burst are held at what the budget allows below the
    /// rate control's last quantizer, the key frame at the paint-over one (the encoder caps it to
    /// its budget), and the burst behind the key frame at the refresh's again, so a key frame the
    /// cap coarsened is refined back.
    #[test]
    fn a_constant_rate_cleanup_keeps_to_its_budget() {
        let s = CaptureSettings {
            video_cbr_mode: true,
            ..hw_settings()
        };
        let coarse = EncoderQuality {
            last: Some(40),
            bytes: None,
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        for i in 0..3u16 {
            decide_hw_fullframe(&mut st, &s, i, Damage::Area(1.0), false, false, coarse);
        }
        let still: Vec<HwFrameDecision> = (0..12u16)
            .map(|i| decide_hw_fullframe(&mut st, &s, 10 + i, Damage::None, false, false, coarse))
            .collect();
        let refresh_qp = held_refresh_quality(&s, coarse);
        assert_eq!(
            refresh_qp, 10,
            "35 steps under the rate control's 40 is past the paint-over quality"
        );
        assert_eq!(
            still[1].hold_qp,
            Some(refresh_qp),
            "the refresh at the budget's quality"
        );
        assert!(
            (2..5).all(|i| still[i].hold_qp == Some(refresh_qp)),
            "its burst at the same"
        );
        assert!(
            still[7].force_idr && still[7].hold_qp == Some(s.video_paintover_crf as u32),
            "the key at the paint-over one"
        );
        assert!(
            (8..11).all(|i| still[i].send && still[i].hold_qp == Some(refresh_qp)),
            "its burst at the refresh's"
        );
    }

    /// A small change is cleaned up by a refresh alone; one covering half a screen since the last
    /// key frame earns a key frame once the screen holds still long enough.
    #[test]
    fn a_small_change_is_refreshed_and_a_large_one_keyed() {
        let s = CaptureSettings {
            video_paintover_burst_frames: 0,
            ..hw_settings()
        };
        let keys = |st: &mut StripeState, damage: Damage, frames: usize| -> (usize, usize) {
            run(st, &s, damage, frames);
            let still = run(st, &s, Damage::None, 12);
            (
                still
                    .iter()
                    .filter(|d| d.hold_qp.is_some() && !d.force_idr)
                    .count(),
                still.iter().filter(|d| d.force_idr).count(),
            )
        };
        let mut st = StripeState::default();
        assert_eq!(
            keys(&mut st, Damage::Area(1.0), 2),
            (1, 1),
            "a scroll is refreshed, then keyed"
        );
        assert_eq!(
            keys(&mut st, Damage::Area(0.001), 1),
            (1, 0),
            "a caret is refreshed, never keyed"
        );
        assert_eq!(
            keys(&mut st, Damage::Area(0.3), 2),
            (1, 1),
            "0.6 of a screen changed since the last key frame"
        );
    }

    /// An encoder whose held refresh restores the picture whole (libvpx's VP8) is never keyed:
    /// after a large change and a long stillness its refresh and burst are the whole cleanup,
    /// where one that holds only key frames (an SVT-AV1 without its bands) ends on a key frame.
    #[test]
    fn a_refresh_that_restores_the_picture_is_not_followed_by_a_key_frame() {
        let s = CaptureSettings {
            video_paintover_burst_frames: 0,
            ..hw_settings()
        };
        for (encoder, keyed) in [
            (
                EncoderQuality {
                    keys: false,
                    ..HOLDS
                },
                0,
            ),
            (HOLDS, 1),
        ] {
            let mut st = StripeState::default();
            for i in 0..2u16 {
                decide_hw_fullframe(&mut st, &s, i, Damage::Area(1.0), false, false, encoder);
            }
            let still: Vec<HwFrameDecision> = (0..40u16)
                .map(|i| {
                    decide_hw_fullframe(&mut st, &s, 10 + i, Damage::None, false, false, encoder)
                })
                .collect();
            assert_eq!(
                still
                    .iter()
                    .filter(|d| d.hold_qp.is_some() && !d.force_idr)
                    .count(),
                1,
                "keys {}: one refresh",
                encoder.keys
            );
            assert_eq!(
                still.iter().filter(|d| d.force_idr).count(),
                keyed,
                "keys {}: the key frames",
                encoder.keys
            );
        }
    }

    /// The trigger is counted at 60 fps: a slower session waits as long for its cleanup, not as
    /// many frames.
    #[test]
    fn a_slower_session_waits_as_long_for_its_cleanup() {
        for (fps, frames) in [(120.0, 15), (60.0, 15), (30.0, 8), (8.0, 2), (1.0, 1)] {
            let s = CaptureSettings {
                paint_over_trigger_frames: 15,
                target_fps: fps,
                ..hw_settings()
            };
            assert_eq!(s.paint_over_trigger(), frames, "{fps} fps");
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, HOLDS);
            let first = (1..40u16)
                .position(|i| {
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, HOLDS).send
                })
                .expect("a cleanup");
            assert_eq!(first + 1, frames as usize, "{fps} fps: due at the trigger");
        }
    }

    /// A cleanup through the rate control starts on the first still frame after motion, its frames
    /// the rate control's own within its budget, where a held one, and one after a change as small
    /// as a caret's, still waits for the trigger.
    #[test]
    fn a_cleanup_through_the_rate_control_starts_on_the_first_still_frame() {
        let s = CaptureSettings {
            paint_over_trigger_frames: 15,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let rate = EncoderQuality {
            last: Some(40),
            bytes: Some(budget),
            ..HOLDS
        };
        for (change, encoder, first) in [(1.0, rate, 1), (1.0, HOLDS, 15), (0.01, rate, 15)] {
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(change), false, false, encoder);
            let sent = (1..40u16)
                .position(|i| {
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, encoder).send
                })
                .expect("a cleanup");
            assert_eq!(sent + 1, first, "{change} {encoder:?}");
        }
    }

    /// A consumer that lost frames after a cleanup gets the cleanup again on the next still frame:
    /// the frame predicting past its losses carries the stream's own quality, and without this the
    /// picture would stay as the motion left it until the screen next changes.
    #[test]
    fn a_cleanup_a_consumer_lost_is_coded_again() {
        let s = hw_settings();
        let still = |st: &mut StripeState, from: u16| -> Vec<bool> {
            (from..from + 300)
                .map(|i| decide_hw_fullframe(st, &s, i, Damage::None, false, false, HOLDS).send)
                .collect()
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, HOLDS);
        let first = still(&mut st, 1);
        let cleaned = first.iter().filter(|&&sent| sent).count();
        assert!(cleaned > 0, "a cleanup");
        assert!(
            first[240..].iter().all(|&sent| !sent),
            "then a quiet still screen"
        );
        // A whole screen changed, so the cleanup ended on a key frame after its refresh.
        let keyed = st.cleanup_keyed;
        assert!(keyed, "the last cleanup a key frame");
        st.lost_frame();
        st.lost_frame();
        let again = decide_hw_fullframe(&mut st, &s, 301, Damage::None, false, false, HOLDS);
        assert!(
            again.send && again.hold_qp.is_some(),
            "the lost cleanup is coded again: {} {:?}",
            again.send,
            again.hold_qp
        );
        assert_eq!(again.force_idr, keyed, "and as the kind it was");
        let rest = still(&mut st, 302);
        assert!(
            rest[240..].iter().all(|&sent| !sent),
            "and the screen is quiet again"
        );
        assert!(
            rest.iter().filter(|&&sent| sent).count() < cleaned,
            "two losses re-arm one cleanup, no larger than the first"
        );
        // A loss while the region still changes owes nothing yet: its cleanup is still to come.
        let mut moving = StripeState::default();
        decide_hw_fullframe(&mut moving, &s, 0, Damage::Area(1.0), false, false, HOLDS);
        moving.lost_frame();
        assert!(!moving.paint_over_sent);
    }

    /// The blocks refined beside motion are refined again once a frame predicts from before that,
    /// past a loss, while the motion still runs: it codes them at the stream's own quality. A
    /// report alone refines nothing, nor does a frame predicting past a later loss, whose
    /// reference holds them refined.
    #[test]
    fn blocks_refined_beside_motion_are_refined_again_after_a_loss() {
        use crate::encoders::reference::ReferenceReport;
        let s = CaptureSettings {
            width: 64,
            height: 32,
            ..crf_settings()
        };
        let refiner = crate::ledger::Refiner {
            finer: 3,
            reach: 10,
            runs: usize::MAX,
        };
        let moving = [Rectangle::new((0, 0).into(), (16, 16).into())];
        // Frame `past` predicts from frame `from`, every other one from the frame before it.
        let refined = |st: &mut StripeState, frames: std::ops::Range<u16>, past: u16, from: u16| {
            frames
                .map(|i| {
                    let damage = Damage::Area(0.125);
                    let mut d = decide_hw_fullframe(st, &s, i, damage, false, false, HOLDS);
                    plan_refinement(
                        st,
                        &s,
                        &mut d,
                        damage,
                        Some(&moving),
                        Some(refiner),
                        None,
                        false,
                    );
                    let reference = if i == past { from } else { i.wrapping_sub(1) };
                    let coded_as = (i, Reference::Frame(reference));
                    refinement_coded(st, &s, &d, HOLDS, coded_as, 100, false, false);
                    d.refine.map_or(0, |r| r.plan.count)
                })
                .sum::<usize>()
        };
        let mut st = StripeState::default();
        assert_eq!(refined(&mut st, 0..20, 0, 0), 7, "all but the moving, once");
        st.take_report(ReferenceReport::Lost(1));
        assert_eq!(refined(&mut st, 20..30, 20, 0), 7, "predicted from before");
        st.take_report(ReferenceReport::Lost(2));
        assert_eq!(refined(&mut st, 30..40, 0, 0), 0, "reported once more");
        st.take_report(ReferenceReport::Lost(38));
        assert_eq!(refined(&mut st, 40..50, 40, 37), 0, "a later loss");
    }

    /// A still screen the rate control codes finer than the paint-over quantizer owes no cleanup,
    /// so its still frames are no low motion: the first frames of the next large change (a
    /// window opening) go out at the session quality, and the key frame waits for the screen to
    /// hold still after it.
    #[test]
    fn a_constant_rate_cleanup_runs_through_a_rate_control_that_converges() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let trigger = s.paint_over_trigger_frames as u16;
        let refining = |i: u16| EncoderQuality {
            last: Some(40 - u32::from(i / trigger)),
            bytes: Some(budget),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let converged = EncoderQuality {
            last: Some(8),
            bytes: Some(budget / 8),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let window = 1 + 6 * trigger;
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, refining(0));
        let still: Vec<HwFrameDecision> = (1..window)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, refining(i)))
            .collect();
        assert!(
            still.iter().all(|d| d.hold_qp.is_none() && !d.force_idr),
            "no frame held, no key frame"
        );
        let first = still.iter().position(|d| d.send).expect("a cleanup");
        assert_eq!(first, 0, "due on the first still frame");
        assert!(
            still[first..].iter().all(|d| d.send),
            "the frames keep flowing while it refines"
        );
        let d = decide_hw_fullframe(&mut st, &s, window, Damage::None, false, false, converged);
        assert!(
            !d.send,
            "and stop once it codes a small frame at the paint-over quality"
        );
        assert!((window + 1..window + 100).all(|i| {
            !decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, converged).send
        }));
    }

    /// A rate control that cannot refine a still screen (`EncoderQuality::ends_on_key`) runs
    /// its cleanup until a large change has held still for `KEY_STILL_TRIGGERS` periods, then
    /// ends it on a key frame held at the paint-over quantizer, and nothing follows it; one that
    /// can never keys.
    #[test]
    fn a_rate_control_that_cannot_refine_ends_its_cleanup_on_a_key_frame() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let paint = s.video_paintover_crf as u32;
        let turbo = CaptureSettings {
            video_streaming_mode: true,
            ..hw_settings()
        };
        let encoder = |ends_on_key: bool, fine: Option<FineRate>| EncoderQuality {
            last: None,
            bytes: Some(budget / 2),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: true,
            finer: 0,
            ends_on_key,
            fine,
        };
        let run = |s: &CaptureSettings, ends_on_key: bool, fine: Option<FineRate>| {
            let mut st = StripeState::default();
            decide_hw_fullframe(
                &mut st,
                s,
                0,
                Damage::Area(1.0),
                false,
                false,
                encoder(true, fine),
            );
            (1..400u16)
                .map(|i| {
                    decide_hw_fullframe(
                        &mut st,
                        s,
                        i,
                        Damage::None,
                        false,
                        false,
                        encoder(ends_on_key, fine),
                    )
                })
                .collect::<Vec<_>>()
        };
        let keyed = run(&s, true, None);
        let key = keyed.iter().position(|d| d.force_idr).expect("a key frame");
        let trigger = s.paint_over_trigger() as usize;
        assert!(
            key + 1 >= KEY_STILL_TRIGGERS as usize * trigger,
            "after the stillness ({key})"
        );
        assert_eq!(keyed[key].hold_qp, Some(paint));
        assert!(keyed[..key].iter().all(|d| d.send && d.hold_qp.is_none()));
        assert!(keyed[key + 1..].iter().all(|d| !d.send), "nothing after it");
        assert!(run(&s, false, None).iter().all(|d| !d.force_idr));
        // Frames coded finer than the path carries refine the picture at any rate. Turbo has none.
        let fine = Some(FineRate {
            kbps: 12_000,
            settled_kbps: None,
            repaying: false,
        });
        assert!(run(&s, true, fine).iter().all(|d| !d.force_idr));
        assert!(run(&turbo, true, fine).iter().any(|d| d.force_idr));
    }

    /// A rate control whose frames need a quantizer finer than the paint-over one to come to its
    /// quality (`EncoderQuality::finer`, x265's and kvazaar's) is refined past it: a trigger
    /// period of frames at the paint-over quantizer goes on, one at as much finer ends the
    /// cleanup, and a still screen coded between the two still owes one.
    #[test]
    fn a_rate_control_that_needs_a_finer_quantizer_is_refined_past_the_paint_over_one() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let at = |last: u32| EncoderQuality {
            last: Some(last),
            bytes: Some(budget),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 6,
            ends_on_key: false,
            fine: None,
        };
        let trigger = s.paint_over_trigger_frames as u16;
        let paint = s.video_paintover_crf as u32;
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, at(30));
        for i in 1..4 * trigger {
            decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(30));
        }
        let start = 4 * trigger;
        assert!(
            (start..start + 4 * trigger).all(|i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(paint)).send
            }),
            "frames at the paint-over quantizer go on"
        );
        let finer = start + 4 * trigger;
        assert!(
            (finer..finer + trigger).all(|i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(paint - 6)).send
            }),
            "a trigger period of frames six steps finer"
        );
        assert!(
            (finer + trigger..finer + 100).all(|i| {
                !decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(paint - 6)).send
            }),
            "ends it"
        );
        assert!(paint_over_improves(&s, at(paint)));
        assert!(!paint_over_improves(&s, at(paint - 6)));
    }

    /// A session that holds no quantizer has no refresh to fall back to: its cleanup flows
    /// through the rate control past the periods of a level quantizer a holding one is given,
    /// and ends after a trigger period of frames coded at the paint-over quantizer, whatever
    /// their size, or once its finest quantizer has stood for `LEVEL_S`.
    #[test]
    fn a_session_that_holds_no_quantizer_is_refined_until_it_reaches_the_paint_over_quality() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let at = |last: u32| EncoderQuality {
            last: Some(last),
            bytes: Some(budget),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let trigger = s.paint_over_trigger_frames as u16;
        let past = 13 * trigger;
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, at(40));
        let still: Vec<HwFrameDecision> = (1..past)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(40)))
            .collect();
        assert!(still.iter().all(|d| d.hold_qp.is_none() && !d.force_idr));
        assert!(still[trigger as usize - 1..].iter().all(|d| d.send));
        let fine = s.video_paintover_crf as u32;
        assert!(
            (past..past + trigger).all(|i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(fine)).send
            }),
            "a trigger period of frames at it"
        );
        assert!((past + trigger..past + 100).all(|i| {
            !decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(fine)).send
        }));
        let window = |encoder: EncoderQuality| {
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, encoder);
            (1..u16::MAX)
                .filter(|&i| {
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, encoder).send
                })
                .count() as f64
                / s.target_fps
        };
        assert!(
            (window(at(40)) - LEVEL_S).abs() < 1.0,
            "a quantizer that stands ends it"
        );
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, at(44));
        let step = (2.0 * s.target_fps) as u32;
        let refining = (1..u16::MAX)
            .filter(|&i| {
                let q = 44 - (u32::from(i) / step).min(20);
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, at(q)).send
            })
            .count() as f64
            / s.target_fps;
        assert!(
            (refining - REFINE_S).abs() < 1.0,
            "one a step finer every two seconds runs the window"
        );
        // Frames of one size end it sooner (`same_sized_frames_end_a_cleanup_that_says_no_quantizer`)
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, at(40));
        let silent = (1..u16::MAX)
            .filter(|&i| {
                let varying = EncoderQuality {
                    last: None,
                    bytes: Some(budget / (1 + i as usize % 2)),
                    ..at(40)
                };
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, varying).send
            })
            .count() as f64
            / s.target_fps;
        assert!(
            (silent - CONVERGE_S).abs() < 1.0,
            "one that says no quantizer gets the shorter window"
        );
    }

    /// A region whose change adds up to a key-frame cleanup is keyed once it holds still, unless
    /// its block ledger refined all but a small share of it, where its refresh is the cleanup.
    #[test]
    fn a_key_cleanup_skips_a_region_its_ledger_refined() {
        let cleanups = |refined: bool| {
            let mut st = StripeState {
                ledger: crate::ledger::BlockLedger::new(64, 64),
                ..Default::default()
            };
            let trigger = 4;
            let due = |st: &mut StripeState, damage| {
                cleanup_due(st, trigger, trigger, true, true, true, damage)
            };
            for _ in 0..20 {
                due(&mut st, Damage::Area(0.5));
            }
            if refined {
                let plan = st.ledger.plan(0, usize::MAX, usize::MAX).unwrap();
                st.ledger.refined(&plan);
            }
            (0..trigger * KEY_STILL_TRIGGERS + 1)
                .map(|_| due(&mut st, Damage::None))
                .collect::<Vec<_>>()
        };
        assert!(cleanups(false).contains(&Cleanup::Key));
        let refined = cleanups(true);
        assert!(!refined.contains(&Cleanup::Key));
        assert!(refined.contains(&Cleanup::Refresh));
    }

    /// Such a session whose frames run small has nothing left to refine: the cleanup ends, and
    /// a caret blinking on the settled screen starts no other; motion does.
    #[test]
    fn a_settled_cleanup_is_not_restarted_by_a_caret() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let small = EncoderQuality {
            last: None,
            bytes: Some(budget / 8),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let trigger = s.paint_over_trigger_frames;
        let mut st = StripeState::default();
        let mut frame = 0u16;
        let mut run = |st: &mut StripeState, damage: Damage, frames: u32| {
            (0..frames)
                .filter(|_| {
                    frame += 1;
                    decide_hw_fullframe(st, &s, frame, damage, false, false, small).send
                })
                .count() as u32
        };
        run(&mut st, Damage::Area(1.0), 1);
        let cleanup = run(&mut st, Damage::None, 20 * trigger);
        assert_eq!(cleanup, STALL_TRIGGERS * trigger + 1);
        let mut blinking = 0;
        for _ in 0..10 {
            blinking += run(&mut st, Damage::Area(0.001), 1);
            blinking += run(&mut st, Damage::None, 2 * trigger);
        }
        assert_eq!(blinking, 20, "each blink and its refresh, and no more");
        run(&mut st, Damage::Area(1.0), 1);
        assert_eq!(run(&mut st, Damage::None, 20 * trigger), cleanup);
    }

    /// A cleanup through the rate control that ended at a cut rate is due again once the rate
    /// comes back past `CLEANUP_RATE_RISE` times it, without a key frame; a smaller rise, as a
    /// steer's routine step, arms none.
    #[test]
    fn a_cleanup_ended_at_a_cut_rate_runs_again_once_the_rate_comes_back() {
        let mut s = CaptureSettings {
            video_bitrate_kbps: 1000,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let crawling = EncoderQuality {
            last: Some(38),
            bytes: Some(budget / 2),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        let mut frame = 0u16;
        let mut still = |st: &mut StripeState, s: &CaptureSettings, frames: u16| {
            (0..frames)
                .map(|_| {
                    frame += 1;
                    decide_hw_fullframe(st, s, frame, Damage::None, false, false, crawling)
                })
                .filter(|d| d.send)
                .collect::<Vec<_>>()
        };
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, crawling);
        assert!(!still(&mut st, &s, 200).is_empty());
        assert!(still(&mut st, &s, 200).is_empty(), "the cleanup ended");
        s.video_bitrate_kbps = 1500;
        st.rate_rose(s.video_bitrate_kbps);
        assert!(
            still(&mut st, &s, 200).is_empty(),
            "a small rise arms nothing"
        );
        s.video_bitrate_kbps = 8000;
        st.rate_rose(s.video_bitrate_kbps);
        let again = still(&mut st, &s, 200);
        assert!(!again.is_empty(), "the rate back arms the cleanup again");
        assert!(again.iter().all(|d| !d.force_idr), "no key frame");
        assert!(
            still(&mut st, &s, 200).is_empty(),
            "which ends as the first did"
        );
        st.rate_rose(s.video_bitrate_kbps * 4);
        assert!(
            !still(&mut st, &s, 200).is_empty(),
            "and the next rise is judged against the rate it ran at"
        );
    }

    /// A frame of a running cleanup the path has no room for is neither coded nor counted, and one
    /// that changed or was asked for goes all the same.
    #[test]
    fn a_cleanup_waits_for_room_on_the_path() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let room = std::sync::Arc::new(AtomicBool::new(true));
        let asked = room.clone();
        let s = CaptureSettings {
            cleanup_room: crate::CleanupRoom::new(move |_| asked.load(Ordering::Relaxed)),
            ..hw_settings()
        };
        let mut st = StripeState::default();
        let mut frame = 0u16;
        let mut go = |st: &mut StripeState, damage: Damage, asked: bool| {
            frame += 1;
            let encoder = refining(&s, u32::from(frame));
            decide_hw_fullframe(st, &s, frame, damage, false, asked, encoder)
        };
        go(&mut st, Damage::Area(1.0), false);
        assert!(go(&mut st, Damage::None, false).send, "the cleanup starts");
        assert!(go(&mut st, Damage::None, false).send);
        let left = st.h264_burst_frames_remaining;
        let spent = st.cleanup_kbit;
        room.store(false, Ordering::Relaxed);
        for _ in 0..300 {
            assert!(!go(&mut st, Damage::None, false).send, "no room, no frame");
        }
        assert_eq!(st.h264_burst_frames_remaining, left, "nor any of its time");
        assert_eq!(st.cleanup_kbit, spent);
        assert!(
            go(&mut st, Damage::None, true).force_idr,
            "a key frame asked for goes"
        );
        assert!(go(&mut st, Damage::Area(1.0), false).send, "and a change");
        assert!(
            !go(&mut st, Damage::None, false).send,
            "the next cleanup waits too"
        );
        room.store(true, Ordering::Relaxed);
        assert!(
            go(&mut st, Damage::None, false).send,
            "and starts with the room"
        );
    }

    /// Room is asked for what the last frame came to, and for no more than a frame's budget.
    #[test]
    fn room_is_asked_for_no_more_than_a_frame_needs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let len = std::sync::Arc::new(AtomicUsize::new(0));
        let asked = len.clone();
        let s = CaptureSettings {
            video_bitrate_kbps: 4800,
            cleanup_room: crate::CleanupRoom::new(move |bytes| {
                asked.store(bytes, Ordering::Relaxed);
                true
            }),
            ..hw_settings()
        };
        for (last, want) in [(0, 10_000), (900, 900), (60_000, 10_000)] {
            assert!(cleanup_room(&s, last));
            assert_eq!(len.load(Ordering::Relaxed), want);
        }
    }

    /// A key frame the encoder coded unasked replaced the refined picture: a running cleanup has
    /// its whole time again and nothing spent, one that ended is due again.
    #[test]
    fn a_key_frame_starts_the_cleanup_anew() {
        let mut st = StripeState::default();
        st.begin_cleanup(1800, 8000, 60.0, false);
        for _ in 0..1700 {
            st.h264_burst_frames_remaining -= 1;
            st.cleanup_frame(8000, 60.0);
        }
        st.key_coded(1000);
        assert_eq!(
            (
                st.h264_burst_frames_remaining,
                st.cleanup_kbit,
                st.cleanup_kbps
            ),
            (1800, 0.0, 1000)
        );
        st.h264_burst_frames_remaining = 0;
        st.paint_over_sent = true;
        st.key_coded(1000);
        assert!(!st.paint_over_sent, "the ended one is due again");
    }

    /// A key frame a hardware session coded unasked does so too, and one that is the cleanup's own
    /// held frame does not, which would have it due without end.
    #[test]
    fn a_cleanups_own_key_frame_is_not_cleaned_up_again() {
        let s = hw_settings();
        for (hold, due) in [(None, true), (Some(10), false)] {
            let mut st = StripeState {
                paint_over_sent: true,
                ..Default::default()
            };
            let d = HwFrameDecision {
                send: true,
                hold_qp: hold,
                ..HwFrameDecision::idle(&s)
            };
            refinement_coded(
                &mut st,
                &s,
                &d,
                HOLDS,
                (7, Reference::None),
                100,
                false,
                false,
            );
            assert_eq!(!st.paint_over_sent, due);
        }
    }

    /// What a cleanup spent on a picture a key frame replaced since does not count: one that then
    /// ran out of its time at a cut rate runs again as the rate comes back.
    #[test]
    fn a_cleanup_behind_a_key_frame_runs_again_as_the_rate_comes_back() {
        for (key, again) in [(true, true), (false, false)] {
            let mut st = StripeState::default();
            st.begin_cleanup(1800, 8000, 60.0, false);
            let run = |st: &mut StripeState, frames: i32, kbps: i32| {
                for _ in 0..frames {
                    st.h264_burst_frames_remaining -= 1;
                    st.cleanup_frame(kbps, 60.0);
                }
            };
            run(&mut st, 1200, 8000);
            if key {
                st.key_coded(300);
            }
            let left = st.h264_burst_frames_remaining;
            run(&mut st, left, 300);
            st.rate_rose(8000);
            assert_eq!(st.rate_rerun, again);
        }
    }

    /// So is one that ended on a key frame (`EncoderQuality::ends_on_key`): at the rate it was
    /// coded at that frame left the picture short of the paint-over quality, and the rate that
    /// came back refines it.
    #[test]
    fn a_cleanup_ended_on_a_key_frame_runs_again_once_the_rate_comes_back() {
        let mut s = CaptureSettings {
            video_bitrate_kbps: 1000,
            ..hw_settings()
        };
        let mut st = StripeState::default();
        let mut frame = 0u16;
        let mut run = |st: &mut StripeState, s: &CaptureSettings, damage: Damage, frames: u16| {
            let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
            let encoder = EncoderQuality {
                last: None,
                bytes: Some(budget / 2),
                holds: false,
                reopens: false,
                keys: true,
                band: None,
                coarse_pass: 0,
                measures: false,
                psnr: None,
                refit: None,
                follows_cap: true,
                finer: 0,
                ends_on_key: s.video_bitrate_kbps < 4000,
                fine: None,
            };
            (0..frames)
                .map(|_| {
                    frame += 1;
                    decide_hw_fullframe(st, s, frame, damage, false, false, encoder)
                })
                .filter(|d| d.send)
                .collect::<Vec<_>>()
        };
        run(&mut st, &s, Damage::Area(1.0), 1);
        let ended = run(&mut st, &s, Damage::None, 400);
        assert!(ended.last().is_some_and(|d| d.force_idr), "on a key frame");
        s.video_bitrate_kbps = 1500;
        st.rate_rose(s.video_bitrate_kbps);
        assert!(
            run(&mut st, &s, Damage::None, 200).is_empty(),
            "a small rise arms nothing"
        );
        s.video_bitrate_kbps = 8000;
        st.rate_rose(s.video_bitrate_kbps);
        let again = run(&mut st, &s, Damage::None, 200);
        assert!(!again.is_empty(), "the rate back arms the cleanup again");
        assert!(again.iter().all(|d| !d.force_idr), "no other key frame");
    }

    /// What a session says of frames its rate control still refines a still screen with, none of
    /// the size of the one before: `n` counts them.
    fn refining(s: &CaptureSettings, n: u32) -> EncoderQuality {
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        EncoderQuality {
            last: None,
            bytes: Some(if n.is_multiple_of(2) {
                budget
            } else {
                budget / 2
            }),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: true,
            finer: 0,
            ends_on_key: false,
            fine: None,
        }
    }

    /// A refresh falls due without the region having moved once a key frame was asked for or a
    /// small change came, and finds the cleanup running or over. Either way the picture is the
    /// one that cleanup's rate refined, so the rate that comes back past it still arms another.
    #[test]
    fn a_refresh_due_on_a_still_region_keeps_the_rate_its_cleanup_ran_at() {
        let (still, caret) = (Damage::None, Damage::Area(0.001));
        for (what, cleaned, between, asked, returning) in [
            ("a key frame asked for as it runs", 30, still, true, still),
            ("a small change as it runs", 30, caret, false, still),
            ("a small change after it", 700, caret, false, still),
            ("a change as the rate returns", 700, still, false, caret),
        ] {
            let mut st = StripeState::default();
            let mut frame = 0u16;
            let mut run = |kbps, damage, asked, frames: u32| {
                let s = CaptureSettings {
                    video_bitrate_kbps: kbps,
                    ..hw_settings()
                };
                st.rate_rose(kbps);
                (0..frames)
                    .filter(|&n| {
                        frame += 1;
                        let encoder = refining(&s, n);
                        decide_hw_fullframe(&mut st, &s, frame, damage, false, asked, encoder).send
                    })
                    .count()
            };
            run(1000, Damage::Area(1.0), false, 1);
            assert!(run(1000, still, false, cleaned) >= 30, "{what}");
            run(1000, between, asked, 1);
            run(1000, still, false, 700);
            assert_eq!(run(1000, still, false, 100), 0, "{what}: it ended");
            run(8000, returning, false, 1);
            let again = run(8000, still, false, 100);
            assert!(again > 30, "{what}: {again} frames at the rate back");
        }
    }

    /// The seconds a still screen is encoded for after a change at the first of `rates`, each a rate
    /// and the seconds it holds, and whether any of the last was.
    fn still_seconds(rates: &[(i32, u32)]) -> (f64, bool) {
        let fps = hw_settings().target_fps;
        let mut st = StripeState::default();
        let (mut frame, mut sent, mut last) = (0u16, 0u32, 0);
        for &(kbps, seconds) in rates {
            let s = CaptureSettings {
                video_bitrate_kbps: kbps,
                ..hw_settings()
            };
            st.rate_rose(kbps);
            last = 0;
            for n in 0..seconds * fps as u32 {
                let damage = if frame == 0 {
                    Damage::Area(1.0)
                } else {
                    Damage::None
                };
                frame += 1;
                let d =
                    decide_hw_fullframe(&mut st, &s, frame, damage, false, false, refining(&s, n));
                last += u32::from(d.send);
            }
            sent += last;
        }
        (f64::from(sent) / fps, last > 0)
    }

    /// A target that climbs back while a cleanup runs gives it its whole time at the rate that came
    /// back, and so does one that comes back after it ended, whatever rate it had begun at: a page
    /// that changed just before its path narrowed was left at 20 dB, and one whose cleanup ran out
    /// as the target climbed at 44 to 48.
    #[test]
    fn a_rate_that_comes_back_gives_a_cleanup_its_whole_time() {
        for (what, rates) in [
            ("as it runs", &[(1000, 9), (8000, 30)][..]),
            ("in steps", &[(1000, 7), (1900, 2), (3500, 2), (8000, 30)]),
            ("begun before the cut", &[(8000, 1), (1000, 20), (8000, 30)]),
        ] {
            let spent: u32 = rates[..rates.len() - 1].iter().map(|r| r.1).sum();
            let (seconds, _) = still_seconds(rates);
            let cut = f64::from(spent).min(CONVERGE_S);
            assert!(
                seconds > cut + CONVERGE_S - 1.0,
                "{what}: {seconds} s of it, {cut} under the cut"
            );
        }
    }

    /// A rate that comes and goes does not keep a still screen encoding: what its cleanups spent at
    /// the rate that came back counts, whether they run as it does or ended.
    #[test]
    fn a_rate_that_comes_and_goes_does_not_encode_a_still_screen_for_ever() {
        for (high, low) in [(1, 1), (3, 12), (12, 3), (1, 20)] {
            let mut rates = [(8000, high), (1000, low)].repeat(40);
            rates.push((8000, 30));
            let (seconds, on) = still_seconds(&rates);
            assert!(!on, "{high} s up, {low} s down: still encoding");
            assert!(
                seconds < 8.0 * CONVERGE_S,
                "{high} s up, {low} s down: {seconds} s of cleanup"
            );
        }
    }

    /// x264's cleanup, which each stripe counts down for itself, has its whole time again too.
    #[cfg(feature = "gpl")]
    #[test]
    fn an_x264_cleanup_has_its_whole_time_at_a_rate_that_comes_back() {
        let fps = 10.0;
        let mut p = X11Pipeline::new(CaptureSettings {
            width: 640,
            height: 384,
            codec: Codec::H264,
            use_cpu: true,
            video_cbr_mode: true,
            video_bitrate_kbps: 100,
            use_paint_over_quality: true,
            paint_over_trigger_frames: 15,
            target_fps: fps,
            ..Default::default()
        });
        for i in 0..3u8 {
            p.process(&scattered(i), 640 * 4);
        }
        let still = scattered(42);
        let whole = (REFINE_S * fps) as i32;
        for _ in 0..whole - 50 {
            p.process(&still, 640 * 4);
        }
        let left = p.stripes[0].h264_burst_frames_remaining;
        assert!((1..100).contains(&left), "{left} frames left");
        p.update_rate(800, 1.0, fps);
        p.process(&still, 640 * 4);
        let left = p.stripes[0].h264_burst_frames_remaining;
        assert!(left >= whole - 1, "{left} frames left at the rate back");
    }

    /// A cleanup runs for its seconds (`CONVERGE_S`) while the capture rate, which congestion
    /// control sheds on a short link, climbs back; and one whose capture rate is shed and climbs
    /// back has the frames it began with.
    #[test]
    fn a_cleanup_keeps_its_seconds_as_the_capture_rate_climbs_back() {
        let run = |rate: &dyn Fn(f64) -> f64| {
            let mut s = CaptureSettings {
                video_bitrate_kbps: 1000,
                target_fps: rate(0.0),
                ..hw_settings()
            };
            let mut st = StripeState::default();
            let first = refining(&s, 0);
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, first);
            let (mut t, mut last, mut sent) = (0.0, 0.0, 0);
            for n in 1..3000u16 {
                s.target_fps = rate(t);
                let encoder = refining(&s, n.into());
                let d = decide_hw_fullframe(&mut st, &s, n, Damage::None, false, false, encoder);
                t += 1.0 / s.target_fps;
                if d.send {
                    (last, sent) = (t, sent + 1);
                }
            }
            (last, sent)
        };
        for from in [6.0, 15.0, 60.0] {
            let (seconds, _) = run(&|t| (from * 1.25f64.powf(t.floor())).min(60.0));
            assert!(
                (seconds - CONVERGE_S).abs() < 0.5,
                "{seconds:.1} s of a cleanup begun at {from} frames a second"
            );
        }
        let (_, sent) = run(&|t| if (1.0..3.0).contains(&t) { 6.0 } else { 60.0 });
        assert!((sent - 600i32).abs() < 3, "{sent} frames of one shed to 6");
        // Its frames are counted at 1 a second at least, the two seconds of the first with them.
        let (seconds, _) = run(&|t| if t < 2.0 { 0.5 } else { 60.0 });
        assert!(
            (11.0..12.5).contains(&seconds),
            "{seconds:.1} s of a cleanup begun at half a frame a second"
        );
    }

    #[test]
    fn a_rate_control_that_does_not_converge_gets_one_held_refresh() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let crawling = EncoderQuality {
            last: Some(38),
            bytes: Some(budget / 2),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, crawling);
        let still: Vec<HwFrameDecision> = (1..=200)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, crawling))
            .collect();
        assert!(still.iter().all(|d| !d.force_idr), "no key frame");
        let held: Vec<usize> = still
            .iter()
            .enumerate()
            .filter(|(_, d)| d.hold_qp.is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(held.len(), 1, "{held:?}");
        let trigger = s.paint_over_trigger_frames as usize;
        assert_eq!(
            held[0],
            1 + (STALL_TRIGGERS as usize) * trigger,
            "once its quantizer has stood"
        );
        assert_eq!(
            still[held[0]].hold_qp,
            Some(held_refresh_quality(&s, crawling))
        );
        assert!(still[held[0] + 1..].iter().all(|d| !d.send));
    }

    /// A rate control pinned at its coarsest quantizer on a still screen, its frames many budgets
    /// each, is refreshed by one held frame at once, coarsened to what a second of the target buys
    /// at the bytes its frames take, and the cleanup ends: a band sweep would carry the rest of
    /// every frame at that quantizer.
    #[test]
    fn a_rate_control_pinned_at_its_coarsest_quantizer_is_refreshed_once() {
        let s = CaptureSettings {
            video_bitrate_kbps: 100,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let pinned = EncoderQuality {
            last: Some(51),
            bytes: Some((budget * 16.0) as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(0),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, pinned);
        let still: Vec<HwFrameDecision> = (1..=200)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, pinned))
            .collect();
        let sent: Vec<usize> = still
            .iter()
            .enumerate()
            .filter(|(_, d)| d.send)
            .map(|(i, _)| i)
            .collect();
        let trigger = s.paint_over_trigger_frames as usize;
        let paid = |k: usize| (k as f64 * pinned.bytes.unwrap() as f64 / budget) as usize;
        let refresh = paid(trigger);
        assert_eq!(
            sent,
            (0..=trigger).map(paid).collect::<Vec<_>>(),
            "a trigger period through the rate control, each frame waited out, then the refresh"
        );
        assert_eq!(
            (still[refresh].hold_qp, still[refresh].hold_band),
            (Some(40), None),
            "frames of 16 budgets leave 11 steps of the 35 a second buys"
        );
    }

    /// That rate control's frames withheld by a sender as they go out are coded past: the refresh
    /// comes after the same trigger period. Taken as losses, each started the cleanup over and the
    /// refresh never came.
    #[test]
    fn a_pinned_rate_control_withheld_is_refreshed_all_the_same() {
        use crate::encoders::reference::ReferenceReport;
        let s = CaptureSettings {
            video_bitrate_kbps: 100,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let pinned = EncoderQuality {
            last: Some(51),
            bytes: Some((budget * 16.0) as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(0),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let refresh = |report: fn(u16) -> ReferenceReport| {
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, pinned);
            (1..=200).position(|i| {
                let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, pinned);
                if d.send && d.hold_qp.is_none() {
                    st.take_report(report(i));
                }
                d.hold_qp.is_some()
            })
        };
        let trigger = s.paint_over_trigger_frames as usize;
        let paid = (trigger as f64 * pinned.bytes.unwrap() as f64 / budget) as usize;
        assert_eq!(refresh(ReferenceReport::Withheld), Some(paid));
        assert_eq!(refresh(ReferenceReport::Lost), None);
    }

    /// A key frame asked for on a still screen with nothing for a cleanup to improve (the session
    /// asks for no finer than the coarsest quantizer) opens a burst through the rate control,
    /// which ends at once where the rate control is pinned at its coarsest quantizer.
    #[test]
    fn a_pinned_rate_control_ends_a_recovery_burst() {
        let s = CaptureSettings {
            video_bitrate_kbps: 100,
            video_paintover_crf: 51,
            use_paint_over_quality: false,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let pinned = EncoderQuality {
            last: Some(51),
            bytes: Some((budget * 16.0) as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(0),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, pinned);
        assert!((1..=20).all(|i| {
            !decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, pinned).send
        }));
        let key = decide_hw_fullframe(&mut st, &s, 21, Damage::None, false, true, pinned);
        assert!(key.send && key.force_idr);
        let trigger = s.paint_over_trigger_frames as u16;
        assert!(
            (22..21 + trigger).all(|i| decide_hw_fullframe(
                &mut st,
                &s,
                i,
                Damage::None,
                false,
                false,
                pinned
            )
            .send),
            "its burst until a trigger period over the budget"
        );
        assert!(
            (21 + trigger..=200).all(|i| !decide_hw_fullframe(
                &mut st,
                &s,
                i,
                Damage::None,
                false,
                false,
                pinned
            )
            .send),
            "and no more"
        );
    }

    /// A session that says no quantizer and measures nothing (radeonsi's VCE) ends a cleanup it
    /// codes in frames of one size for `EMPTY_S`, a constant rate's frames once there is nothing
    /// left to refine; one that says a coarse quantizer goes on until it stops getting finer
    /// (`LEVEL_S`).
    #[test]
    fn same_sized_frames_end_a_cleanup_that_says_no_quantizer() {
        let s = CaptureSettings {
            video_bitrate_kbps: 2000,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let frames_sent = |last: Option<u32>| {
            let encoder = EncoderQuality {
                last,
                bytes: Some(budget as usize),
                holds: false,
                reopens: false,
                keys: true,
                band: None,
                coarse_pass: 0,
                measures: false,
                psnr: None,
                refit: None,
                follows_cap: false,
                finer: 0,
                ends_on_key: false,
                fine: None,
            };
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, encoder);
            (1..=1200u16)
                .filter(|&i| {
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, encoder).send
                })
                .count()
        };
        let window = (EMPTY_S * s.target_fps) as usize;
        let (unsaid, coarse) = (frames_sent(None), frames_sent(Some(30)));
        assert!(
            unsaid <= window + 2 * s.paint_over_trigger() as usize
                && coarse >= (LEVEL_S * s.target_fps) as usize,
            "{unsaid} frames without a quantizer, {coarse} at a coarse one"
        );
    }

    /// A session that codes a still screen's cleanup frames at the rate their cap runs at
    /// (`EncoderQuality::follows_cap`, VA-API) has them judged against the cleanup's budget: three
    /// session budgets a frame at a coarse quantizer, which is a rate control pinned past its
    /// target at the session's rate, is a share of the cleanup's at a 2 Mbit/s path's, and the
    /// cleanup carries on.
    #[test]
    fn a_cleanup_frame_coded_at_the_cleanup_rate_is_judged_by_its_budget() {
        let s = CaptureSettings {
            video_bitrate_kbps: 500,
            video_link_kbps: 2000,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let frames_sent = |follows_cap: bool| {
            let encoder = EncoderQuality {
                last: Some(40),
                bytes: Some((budget * 3.0) as usize),
                holds: false,
                reopens: false,
                keys: true,
                band: None,
                coarse_pass: 0,
                measures: false,
                psnr: None,
                refit: None,
                follows_cap,
                finer: 0,
                ends_on_key: false,
                fine: None,
            };
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, encoder);
            (1..=120u16)
                .filter(|&i| {
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, encoder).send
                })
                .count()
        };
        let (session, cleanup) = (frames_sent(false), frames_sent(true));
        assert!(
            session < 10 && cleanup > 60,
            "{session} frames judged by the session's budget, {cleanup} by the cleanup's"
        );
    }

    /// A rate control that refines a still picture no further than its target goes
    /// (`EncoderQuality::fine`) codes the cleanup at a finer rate than the path's. Its frames wait for
    /// each other, so that the cleanup takes no more of the path, and it ends as they come out small,
    /// however long that takes on a slow one. A path that carries more has the cleanup at its own
    /// rate, one so slow that a frame would hold it up for longer than `CLEANUP_FRAME_S` at what that
    /// time carries. Where that is under `DONE_SHARE` of the finer rate, the small frames of a rate
    /// control that has yet to settle end nothing, and it refines on once it has. One settled at the
    /// cleanup's rate goes on at it where that refines a picture, and so does Turbo, which sends every
    /// frame.
    #[test]
    fn a_cleanup_coded_past_the_paths_rate_waits_between_its_frames() {
        const RATE: i32 = 4000;
        const FINE: i32 = 12_000;
        let most = |rate: i32| (f64::from(rate) * CLEANUP_FRAME_S * 60.0) as i32;
        for (rate, link, turbo, settled, coarse, path, coded) in [
            (RATE, 0, false, None, false, RATE, FINE),
            (RATE, 0, false, Some(RATE), false, RATE, RATE),
            (RATE, 0, false, Some(RATE), true, RATE, FINE),
            (RATE, 6000, false, Some(RATE), false, 6000, FINE),
            (RATE, 100_000, false, None, false, 4 * RATE, 4 * RATE),
            (500, 0, false, None, true, 500, most(500)),
            (800, 0, false, None, true, 800, most(800)),
            (RATE, 0, true, None, false, RATE, RATE),
            (RATE, 6000, true, None, false, 6000, 6000),
        ] {
            let plain = turbo || (settled == Some(path) && !coarse);
            let at = format!("{path} kbit/s, turbo {turbo}, settled at {settled:?}");
            let s = CaptureSettings {
                video_bitrate_kbps: rate,
                video_link_kbps: link,
                video_streaming_mode: turbo,
                ..hw_settings()
            };
            let mut encoder = EncoderQuality {
                last: None,
                bytes: Some(frame_budget(rate, s.target_fps) as usize),
                holds: false,
                reopens: false,
                keys: true,
                band: None,
                coarse_pass: 0,
                measures: false,
                psnr: None,
                refit: None,
                follows_cap: true,
                finer: 0,
                ends_on_key: coarse,
                fine: Some(FineRate {
                    kbps: FINE,
                    settled_kbps: settled,
                    repaying: false,
                }),
            };
            let longest = if plain { CONVERGE_S } else { REFINE_S };
            let frames = f64::from(cleanup_frames(&s, encoder));
            assert_eq!(frames, longest * s.target_fps, "{at}");
            let mut st = StripeState::default();
            let mut frame = 0u16;
            // The bytes of a run of still frames where each coded one comes to `size`.
            let mut still = |encoder: &mut EncoderQuality, frames: usize, size: usize| {
                (0..frames)
                    .map(|_| {
                        let damage = if frame == 0 {
                            Damage::Area(1.0)
                        } else {
                            Damage::None
                        };
                        let d =
                            decide_hw_fullframe(&mut st, &s, frame, damage, false, false, *encoder);
                        frame += 1;
                        if let Some(cap) = d.cap {
                            let kbps = cap as f64 / 125.0 / CLEANUP_FRAME_S;
                            assert_eq!(kbps.round() as i32, coded, "{at}");
                        }
                        if d.send {
                            encoder.bytes = Some(size);
                        }
                        usize::from(d.send) * size
                    })
                    .sum::<usize>()
            };
            let size = frame_budget(coded, s.target_fps) as usize;
            still(&mut encoder, 10, size);
            let second = still(&mut encoder, 60, size) as f64;
            let carried = f64::from(path) * 125.0;
            assert!(
                (second - carried).abs() <= size as f64,
                "{second} bytes in a second over {at}"
            );
            let goes_on = turbo || rate == 500;
            still(&mut encoder, 300, size / 16);
            let sent = still(&mut encoder, 60, size / 16) > 0;
            assert_eq!(sent, goes_on, "after small frames, {at}");
            encoder.fine = encoder.fine.map(|fine| FineRate {
                settled_kbps: Some(coded),
                ..fine
            });
            let sent = still(&mut encoder, 60, size) > size;
            assert_eq!(sent, goes_on, "refining once settled, {at}");
            still(&mut encoder, 60, size / 16);
            let sent = still(&mut encoder, 60, size / 16) > 0;
            assert_eq!(sent, turbo, "done, {at}");
        }
    }

    /// Under Turbo the cleanup of a session that names a least rate (`EncoderQuality::fine`) is as
    /// long, and ends on the same frames, as that of one that names none.
    #[test]
    fn a_turbo_cleanup_goes_as_without_a_finest_rate() {
        for repaying in [false, true] {
            let run = |fine: Option<FineRate>| {
                let s = CaptureSettings {
                    video_bitrate_kbps: 1000,
                    video_link_kbps: 4000,
                    video_streaming_mode: true,
                    target_fps: 8.0,
                    ..hw_settings()
                };
                let mut encoder = EncoderQuality {
                    last: None,
                    bytes: Some(1000),
                    holds: false,
                    follows_cap: true,
                    fine,
                    ..HOLDS
                };
                let mut st = StripeState::default();
                (0..400u16)
                    .map(|n| {
                        let damage = match n {
                            0 => Damage::Area(1.0),
                            _ => Damage::None,
                        };
                        let d = decide_hw_fullframe(&mut st, &s, n, damage, false, false, encoder);
                        // Refined for 40 frames, of one size within a tenth, then empty.
                        encoder.bytes = Some(if n < 40 {
                            8000 + usize::from(n % 2) * 800
                        } else {
                            93
                        });
                        (d.send, d.cap, st.h264_burst_frames_remaining, st.settled)
                    })
                    .collect::<Vec<_>>()
            };
            let fine = FineRate {
                kbps: 12_000,
                settled_kbps: repaying.then_some(4000),
                repaying,
            };
            assert!(run(Some(fine)) == run(None), "repaying {repaying}");
        }
    }

    /// A key frame asked for on a clean still screen comes out at the coarsest quantizer, and the
    /// rate control's frames after it run over their budgets while they refine it: the cleanup
    /// carries on into the band sweep, not the one refresh at that quantizer a rate control
    /// pinned at its coarsest gets (NVENC at 0.5 Mbit/s, 8 fps, 1080p text: 25.7 dB for good),
    /// and the sweep's bands are coded at the paint-over quantizer, not one counted from the rate
    /// control's (at 8 fps, 18 steps under it: 25 here, 33 from the key frame's 51).
    #[test]
    fn a_rate_control_refining_a_recovery_key_frame_is_not_pinned() {
        let s = CaptureSettings {
            video_bitrate_kbps: 500,
            target_fps: 8.0,
            video_paintover_crf: 18,
            paint_over_trigger_frames: 15,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let rc = |last: u32, budgets: f64, refit: Option<f64>| EncoderQuality {
            last: Some(last),
            bytes: Some((budget * budgets) as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(700),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState {
            paint_over_sent: true,
            no_motion_frame_count: 100,
            ..Default::default()
        };
        let key = decide_hw_fullframe(&mut st, &s, 0, Damage::None, false, true, rc(42, 0.1, None));
        assert!(key.send && key.force_idr);
        let after = decide_hw_fullframe(
            &mut st,
            &s,
            1,
            Damage::None,
            false,
            false,
            rc(51, 4.3, None),
        );
        assert!(
            after.send && after.hold_qp.is_none(),
            "the burst through the rate control"
        );
        // The frame of 7.5 budgets is waited out first.
        let (n, refit) = (2..)
            .map(|i| {
                let d = decide_hw_fullframe(
                    &mut st,
                    &s,
                    i,
                    Damage::None,
                    false,
                    false,
                    rc(43, 7.5, Some(0.0)),
                );
                (i, d)
            })
            .find(|(_, d)| d.send)
            .unwrap();
        assert_eq!(n, 8);
        assert_eq!(
            (refit.hold_qp, refit.hold_band),
            (Some(18), Some((0.0, FIRST_BAND))),
            "a frame taken back for its cap starts the sweep, at the paint-over quantizer"
        );
        let band = decide_hw_fullframe(
            &mut st,
            &s,
            n + 1,
            Damage::None,
            false,
            false,
            rc(43, 0.1, None),
        );
        assert!(
            band.send
                && band.hold_qp == Some(18)
                && band.hold_band.is_some_and(|(from, _)| from == FIRST_BAND),
            "and so is the next band"
        );
    }

    #[test]
    fn a_blinking_caret_does_not_hold_off_a_converging_cleanup() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let crawling = EncoderQuality {
            last: Some(38),
            bytes: Some(budget / 2),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, crawling);
        let trigger = s.paint_over_trigger_frames as u16;
        let decisions: Vec<HwFrameDecision> = (1..300)
            .map(|i| {
                let damage = if i % 3 == 0 {
                    Damage::Area(0.001)
                } else {
                    Damage::None
                };
                decide_hw_fullframe(&mut st, &s, i, damage, false, false, crawling)
            })
            .collect();
        assert!(decisions.iter().all(|d| !d.force_idr), "no key frame");
        let first = decisions
            .iter()
            .position(|d| d.hold_qp.is_some())
            .expect("a held refresh") as u16
            + 1;
        let bound = trigger * (LOW_MOTION_TRIGGERS + 2 * STALL_TRIGGERS) as u16 * 3 / 2;
        assert!(
            first <= bound,
            "the caret does not hold it off: {first} > {bound}"
        );
        let held = decisions.iter().filter(|d| d.hold_qp.is_some()).count();
        assert!(
            held <= 300 / (trigger as usize * LOW_MOTION_TRIGGERS as usize),
            "{held} held refreshes"
        );
    }

    /// A rate control that coded the frame before a still screen far over its target repays it
    /// with frames under the target at its coarsest, which is no stall: the cleanup runs past the
    /// stall's run until it is repaid, as kvazaar's at 60 fps 0.5 Mbit/s holds quantizer 51 for a
    /// second after 59 budgets, and still ends.
    #[test]
    fn a_rate_control_repaying_an_overshoot_is_not_stalled() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let quality = |bytes: f64, q: u32| EncoderQuality {
            last: Some(q),
            bytes: Some(bytes as usize),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        let mut last = quality(budget * 60.0, 35);
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, last);
        let sent = (1..=400u16)
            .filter(|&i| {
                let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, last);
                if d.send {
                    last = quality(budget / 10.0, 51);
                }
                d.send
            })
            .count();
        let stall = (STALL_TRIGGERS * s.paint_over_trigger_frames) as usize;
        assert!(
            sent > 50 + stall,
            "{sent} frames: the cleanup ran past the repayment"
        );
        assert!(
            sent < (REFINE_S * s.target_fps) as usize,
            "{sent} frames: it still ends"
        );
    }

    #[test]
    fn a_stalled_rate_control_is_held_once_at_the_paint_over_quantizer() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let idle = EncoderQuality {
            last: Some(38),
            bytes: Some(budget / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, idle);
        let still: Vec<HwFrameDecision> = (1..=200)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle))
            .collect();
        let held: Vec<usize> = still
            .iter()
            .enumerate()
            .filter(|(_, d)| d.hold_qp.is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(held.len(), 1, "one held frame: {held:?}");
        assert_eq!(still[held[0]].hold_qp, Some(held_refresh_quality(&s, idle)));
        assert!(!still[held[0]].force_idr, "a refresh, not a key frame");
        let stall = (STALL_TRIGGERS * s.paint_over_trigger_frames) as usize;
        assert!(held[0] + 1 > stall, "after the stall, not at its start");
        assert!(
            still[held[0] + 1..].iter().all(|d| !d.send),
            "which ends the cleanup"
        );
    }

    #[test]
    fn a_stalled_rate_control_that_holds_a_band_sweeps_the_picture_within_the_budget() {
        let s = CaptureSettings {
            video_link_kbps: hw_settings().video_bitrate_kbps,
            ..hw_settings()
        };
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let idle = |held: usize| EncoderQuality {
            last: Some(38),
            bytes: Some(budget as usize / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, idle(0));
        let mut bands: Vec<(f64, f64)> = Vec::new();
        let mut sent_after = 0;
        for i in 1..=600u16 {
            let held = bands
                .last()
                .map_or(0, |(a, b)| ((b - a) * 128.0 * budget) as usize);
            let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle(held));
            assert!(!d.force_idr, "no key frame");
            match d.hold_band {
                Some(band) => {
                    assert!(d.send && d.hold_qp == Some(held_refresh_quality(&s, idle(0))));
                    bands.push(band);
                }
                None => {
                    assert!(d.hold_qp.is_none(), "every held frame is a band");
                    sent_after += u32::from(!bands.is_empty() && d.send);
                }
            }
        }
        assert_eq!(
            bands[0],
            (0.0, FIRST_BAND),
            "the sweep starts at the stall, from the top"
        );
        assert!(
            bands.windows(2).all(|w| w[0].1 == w[1].0),
            "contiguous bands: {bands:?}"
        );
        assert_eq!(bands.last().unwrap().1, 1.0, "that cover the picture");
        assert!(
            bands[2..bands.len() - 1]
                .iter()
                .all(|(a, b)| ((b - a) * 128.0 - 1.0).abs() < 1e-3),
            "each a budget: {bands:?}"
        );
        assert_eq!(sent_after, 0, "which ends the cleanup");
    }

    /// A cleanup runs at what the path carries, never under the session's rate nor over
    /// `CLEANUP_RATE_MAX` times it, and at the session's rate where the path is not known; its
    /// sweep keeps to that rate, a band past its budget waited out before the next.
    #[test]
    fn a_sweep_keeps_to_the_rate_the_path_carries() {
        let at = |link: i32| CaptureSettings {
            video_link_kbps: link,
            ..hw_settings()
        };
        let rate = hw_settings().video_bitrate_kbps;
        assert_eq!(cleanup_rate(&at(0)), rate);
        assert_eq!(cleanup_rate(&at(rate / 2)), rate);
        assert_eq!(cleanup_rate(&at(rate * 2)), rate * 2);
        assert_eq!(cleanup_rate(&at(rate * 100)), rate * CLEANUP_RATE_MAX);
        let s = at(rate);
        let budget = frame_budget(rate, s.target_fps);
        let over = |held: usize| EncoderQuality {
            last: Some(38),
            bytes: Some(budget as usize / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, over(0));
        let sent: Vec<bool> = (1..=400u16)
            .map(|i| {
                let d = decide_hw_fullframe(
                    &mut st,
                    &s,
                    i,
                    Damage::None,
                    false,
                    false,
                    over(3 * budget as usize),
                );
                d.hold_band.is_some()
            })
            .collect();
        let first = sent.iter().position(|&b| b).expect("a sweep");
        let bands: Vec<usize> = sent[first..]
            .iter()
            .enumerate()
            .filter(|(_, b)| **b)
            .map(|(i, _)| i)
            .collect();
        assert!(bands.len() > 3, "{bands:?}");
        assert!(
            bands[1..].windows(2).all(|w| w[1] - w[0] == 3),
            "a band of three budgets every third frame: {bands:?}"
        );
    }

    /// Every frame of a constant-rate cleanup, the rate control's and the sweep's, carries a cap,
    /// the session's buffer or `CLEANUP_FRAME_S` of the cleanup's rate; motion and a key frame
    /// carry none. A frame of the rate control's taken back for coming out past it starts the
    /// sweep on the next frame, and a band taken back resumes where it ended, so the bands still
    /// cover the picture.
    /// A band taken back by a report that ends before the last band began (the encoder's report
    /// of a band two frames old) restarts the sweep there with the least band, where the rewound
    /// band came out negative and `band_share`'s clamp panicked, ending the capture.
    #[test]
    fn a_band_taken_back_before_the_last_band_began_restarts_the_sweep() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let rc = |held: usize, refit: Option<f64>| EncoderQuality {
            last: Some(38),
            bytes: Some(budget as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, rc(0, None));
        decide_hw_fullframe(&mut st, &s, 1, Damage::None, false, false, rc(0, None));
        decide_hw_fullframe(&mut st, &s, 2, Damage::None, false, false, rc(0, None));
        let swept =
            decide_hw_fullframe(&mut st, &s, 3, Damage::None, false, false, rc(0, Some(0.0)));
        assert_eq!(swept.hold_band, Some((0.0, FIRST_BAND)));
        let mut bands = vec![(0.0, FIRST_BAND)];
        for i in 4..=8u16 {
            let (a, b) = *bands.last().unwrap();
            let held = ((b - a) * 128.0 * budget) as usize;
            let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, rc(held, None));
            bands.push(d.hold_band.expect("a band a frame"));
        }
        let (a, _) = *bands.last().unwrap();
        let end = bands[1].0 / 2.0;
        assert!(end < a, "{bands:?}");
        let d = decide_hw_fullframe(
            &mut st,
            &s,
            9,
            Damage::None,
            false,
            false,
            rc(budget as usize, Some(end)),
        );
        let (from, to) = d.hold_band.expect("the sweep goes on");
        assert_eq!(from, end, "it resumes where the band taken back ended");
        assert!(to > from, "with a band of its own: {from}..{to}");
    }

    #[test]
    fn a_cleanup_frame_past_its_cap_is_taken_back() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let cap = Some(cleanup_cap(&s));
        let link = f64::from(cleanup_rate(&s)) * 125.0 * CLEANUP_FRAME_S;
        assert!(
            (cleanup_cap(&s) as f64 - link.max(budget * 1.5)).abs() <= 1.0,
            "{cap:?}"
        );
        let rc = |last: u32, held: usize, refit: Option<f64>| EncoderQuality {
            last: Some(last),
            bytes: Some(budget as usize),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        let moving = decide_hw_fullframe(
            &mut st,
            &s,
            0,
            Damage::Area(1.0),
            false,
            false,
            rc(40, 0, None),
        );
        assert_eq!(moving.cap, None, "motion carries no cap");
        let first =
            decide_hw_fullframe(&mut st, &s, 1, Damage::None, false, false, rc(40, 0, None));
        assert!(first.send && first.hold_qp.is_none() && first.cap == cap);
        let next = decide_hw_fullframe(&mut st, &s, 2, Damage::None, false, false, rc(39, 0, None));
        assert!(next.send && next.hold_band.is_none() && next.cap == cap);
        let swept = decide_hw_fullframe(
            &mut st,
            &s,
            3,
            Damage::None,
            false,
            false,
            rc(38, 0, Some(0.0)),
        );
        assert_eq!(
            swept.hold_band,
            Some((0.0, FIRST_BAND)),
            "the frame taken back starts the sweep"
        );
        assert_eq!(swept.cap, cap);
        let mut bands = vec![(0.0, FIRST_BAND)];
        for i in 4..=400u16 {
            let (a, b) = *bands.last().unwrap();
            let (held, refit) = if bands.len() == 3 {
                (budget as usize, Some(a + (b - a) / 4.0))
            } else {
                (((b - a) * 128.0 * budget) as usize, None)
            };
            let d = decide_hw_fullframe(
                &mut st,
                &s,
                i,
                Damage::None,
                false,
                false,
                rc(38, held, refit),
            );
            let Some(band) = d.hold_band else {
                if st.sweep.is_none() {
                    break;
                }
                continue;
            };
            assert_eq!(d.cap, cap);
            if let Some(end) = refit {
                assert_eq!(band.0, end, "a band taken back resumes where it ended");
                bands.last_mut().unwrap().1 = end;
            }
            bands.push(band);
        }
        assert!(
            bands.windows(2).all(|w| w[0].1 == w[1].0),
            "contiguous bands: {bands:?}"
        );
        assert_eq!(bands.last().unwrap().1, 1.0, "that cover the picture");
        let mut st = StripeState::default();
        decide_hw_fullframe(
            &mut st,
            &s,
            0,
            Damage::Area(1.0),
            false,
            false,
            rc(40, 0, None),
        );
        let key = decide_hw_fullframe(&mut st, &s, 1, Damage::None, false, true, rc(40, 0, None));
        assert!(
            key.force_idr && key.cap.is_none(),
            "a key frame carries none"
        );
    }

    /// A session that holds its refresh rather than converging to it, and holds a band of a frame
    /// (libvpx's VP8), sweeps that refresh a band a frame from the top, each a budget, until it
    /// covers the picture, with no whole held frame; a caret blinking meanwhile leaves the sweep
    /// to finish.
    /// Under Turbo a held refresh's sweep keeps the refresh's quantizer: the rate control's frames
    /// flow between its bands, and VP8's came out at up to 242 kB beside bands pinned at the
    /// paint-over quantizer.
    #[test]
    fn a_held_refresh_swept_under_turbo_keeps_the_refresh_quantizer() {
        let s = CaptureSettings {
            video_streaming_mode: true,
            ..hw_settings()
        };
        let vp8 = EncoderQuality {
            last: Some(38),
            bytes: None,
            holds: true,
            reopens: false,
            keys: false,
            band: Some(0),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, vp8);
        let band = (1..=200u16)
            .map(|i| decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, vp8))
            .find(|d| d.hold_band.is_some())
            .expect("a sweep");
        assert_eq!(band.hold_qp, Some(held_refresh_quality(&s, vp8)));
    }

    #[test]
    fn a_held_refresh_that_holds_a_band_sweeps_the_picture() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let vp8 = |held: usize| EncoderQuality {
            last: Some(38),
            bytes: None,
            holds: true,
            reopens: false,
            keys: false,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, vp8(0));
        let mut bands: Vec<(f64, f64)> = Vec::new();
        let mut caret_in_sweep = false;
        let mut blinked = false;
        for i in 1..=600u16 {
            let held = bands
                .last()
                .map_or(0, |(a, b)| ((b - a) * 128.0 * budget) as usize);
            let caret = !blinked && bands.len() == 20;
            blinked |= caret;
            caret_in_sweep |= caret && st.sweep.is_some();
            let damage = if caret {
                Damage::Area(0.001)
            } else {
                Damage::None
            };
            let d = decide_hw_fullframe(&mut st, &s, i, damage, false, false, vp8(held));
            assert!(!d.force_idr, "no key frame");
            match d.hold_band {
                Some(band) => {
                    assert!(d.send && d.hold_qp == Some(s.video_paintover_crf as u32));
                    bands.push(band);
                }
                None => assert!(d.hold_qp.is_none(), "no whole held frame, frame {i}"),
            }
        }
        assert!(caret_in_sweep, "the caret blinked mid-sweep");
        assert_eq!(bands[0], (0.0, FIRST_BAND), "the sweep starts from the top");
        assert!(
            bands.windows(2).all(|w| w[0].1 == w[1].0),
            "contiguous bands, the caret's frame between two: {bands:?}"
        );
        assert_eq!(bands.last().unwrap().1, 1.0, "that cover the picture");
    }

    /// A session that sweeps twice covers the picture at its coarse pass's quantizer, then again
    /// from the top at the refresh's, each band about a budget, the finer pass's first included,
    /// and goes quiet; a Turbo frame sent between two bands holds an empty one. A small change on the
    /// way goes beside a band, and one more pass takes what the sweep had passed of it.
    #[test]
    fn a_sweep_of_two_passes_covers_the_picture_coarse_then_fine() {
        const COARSE: u32 = 12;
        for turbo in [false, true] {
            let s = CaptureSettings {
                video_streaming_mode: turbo,
                ..hw_settings()
            };
            let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
            let paint = s.video_paintover_crf as u32;
            // 32 budgets the picture at the coarse quantizer, eight times that at the refresh's: twice
            // what the finer pass opens on, so a band is waited out
            let cost = |q: u32, (from, to): (f64, f64)| {
                let budgets = if q == paint { 256.0 } else { 32.0 };
                ((to - from) * budgets * budget) as usize
            };
            let session = |held: usize| EncoderQuality {
                last: None,
                keys: false,
                band: Some(held),
                coarse_pass: COARSE,
                ..HOLDS
            };
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, session(0));
            let (mut bands, mut held, mut waited) = (Vec::new(), 0, 0);
            let mut blinked = 0;
            for i in 1..=1000u16 {
                let sweeping = st.sweep.is_some();
                // A caret's frame holds the sweep's next band, or an empty one, and the caret
                // beside it; the cleanup that falls due on it has one more pass follow
                let caret = sweeping && blinked == 0 && bands.len() == 4;
                let damage = if caret {
                    blinked = i;
                    Damage::Area(0.001)
                } else {
                    Damage::None
                };
                let d = decide_hw_fullframe(&mut st, &s, i, damage, false, false, session(held));
                assert!(!d.force_idr, "no key frame");
                assert_eq!(d.hold_change.is_some(), caret, "frame {i}");
                match d.hold_band {
                    Some((from, to)) if from == to => {
                        let due = i == blinked + s.paint_over_trigger() as u16;
                        assert!(
                            (turbo || due || caret) && sweeping && d.send,
                            "an empty band, frame {i}"
                        );
                        waited += 1;
                    }
                    Some(band) => {
                        let q = d.hold_qp.expect("a quantizer");
                        held = cost(q, band);
                        assert!(held as f64 <= 4.0 * budget, "{band:?} at {q}: {held} bytes");
                        bands.push((q, band));
                    }
                    None => assert!(
                        d.hold_qp.is_none() && !(caret || turbo && sweeping),
                        "frame {i}"
                    ),
                }
            }
            assert!(
                blinked > 0 && waited > 0 && (turbo || waited <= 2),
                "{waited}"
            );
            let starts: Vec<usize> = (0..bands.len()).filter(|&n| bands[n].1.0 == 0.0).collect();
            assert_eq!(starts.len(), 3, "{bands:?}");
            let (coarse, rest) = bands.split_at(starts[1]);
            let (fine, again) = rest.split_at(starts[2] - starts[1]);
            for (pass, q) in [(coarse, paint + COARSE), (fine, paint), (again, paint)] {
                assert!(pass.iter().all(|(at, _)| *at == q), "{pass:?}");
                assert_eq!((pass[0].1.0, pass.last().unwrap().1.1), (0.0, 1.0));
                assert!(pass.windows(2).all(|w| w[0].1.1 == w[1].1.0), "{pass:?}");
            }
            assert!(st.sweep.is_none(), "the sweep ends");
        }
    }

    /// A small change is held beside a sweep's band where the source names it, by its blocks and
    /// coarser the more of the picture it takes; one it cannot name goes at the rate control's
    /// quality with the band left to the next frame, and in every frame ends the sweep in one held
    /// frame. A Turbo frame decided late on a change takes it by the rectangles it came with.
    #[test]
    fn a_change_beside_a_sweep_is_held_where_it_is_named() {
        let session = EncoderQuality {
            last: None,
            keys: false,
            band: Some(1000),
            coarse_pass: 12,
            ..HOLDS
        };
        let sweeping = |s: &CaptureSettings| {
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, s, 0, Damage::Area(1.0), false, false, session);
            let start = (1..200u16).find(|&i| {
                let mut d = decide_hw_fullframe(&mut st, s, i, Damage::None, false, false, session);
                plan_refinement(
                    &mut st,
                    s,
                    &mut d,
                    Damage::None,
                    Some(&[]),
                    None,
                    None,
                    true,
                );
                st.sweep.is_some_and(|(from, _)| from > 0.1)
            });
            (st, start.expect("a sweep"))
        };
        let frame = |st: &mut StripeState, s: &CaptureSettings, i, damage, side: Option<i32>| {
            let rects: Vec<Rectangle<i32, Physical>> = side
                .map(|side| Rectangle::new((0, 0).into(), (side, side).into()))
                .into_iter()
                .collect();
            let mut d = decide_hw_fullframe(st, s, i, damage, false, false, session);
            st.hash_changed = damage.is_dirty();
            plan_refinement(st, s, &mut d, damage, Some(&rects), None, None, true);
            d
        };
        let s = hw_settings();
        let paint = s.video_paintover_crf as u32;
        let small = Damage::Area(0.001);

        let (mut st, i) = sweeping(&s);
        st.change_cost = 100.0 * frame_budget(s.video_bitrate_kbps, s.target_fps);
        let d = frame(&mut st, &s, i + 1, small, Some(32));
        let (q, blocks) = d.hold_change.expect("the change beside a band");
        assert!(d.hold_band.is_some());
        assert_eq!(blocks.iter().filter(|&&changed| changed).count(), 4);
        let video = frame(&mut st, &s, i + 2, Damage::Area(0.06), Some(256));
        assert!(video.hold_change.expect("a change").0 > q && q >= paint);

        let (mut st, i) = sweeping(&s);
        let from = st.sweep.unwrap().0;
        let frames = s.paint_over_trigger() as u16 + 1;
        for n in 1..=frames {
            let d = frame(&mut st, &s, i + n, small, None);
            assert!(
                d.send && d.hold_qp.is_none() && d.hold_band.is_none(),
                "{n}"
            );
            assert_eq!(st.sweep.map(|(next, _)| next), Some(from), "the band waits");
        }
        let d = frame(&mut st, &s, i + frames + 1, small, None);
        assert!(d.hold_qp.is_some() && d.hold_band.is_none() && st.sweep.is_none());

        let turbo = CaptureSettings {
            video_streaming_mode: true,
            ..s
        };
        let (mut st, i) = sweeping(&turbo);
        let d = frame(&mut st, &turbo, i + 1, Damage::None, Some(32));
        assert!(d.hold_band.is_some() && d.hold_change.is_some());
        let d = frame(&mut st, &turbo, i + 2, small, None);
        assert!(d.hold_band.is_some() && d.hold_change.is_none());
    }

    /// Where the path carries more than the session's rate, the first of two passes runs at that,
    /// in few frames, and no coarser than they ask: a picture whose refresh they hold is covered
    /// once, one they do not is covered finer than on a path at the session's rate.
    #[test]
    fn a_first_pass_uses_the_room_the_path_has() {
        const COARSE: u32 = 12;
        // What the picture comes to at the refresh's quantizer, in budgets of the session's rate
        let sweep = |link: i32, budgets: f64| {
            let s = CaptureSettings {
                video_link_kbps: link * hw_settings().video_bitrate_kbps,
                ..hw_settings()
            };
            let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
            let paint = s.video_paintover_crf as u32;
            let session = |held: usize| EncoderQuality {
                last: None,
                keys: false,
                band: Some(held),
                coarse_pass: COARSE,
                ..HOLDS
            };
            let mut st = StripeState::default();
            decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, session(0));
            let (mut bands, mut held) = (Vec::new(), 0);
            for i in 1..=1200u16 {
                let d =
                    decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, session(held));
                if let (Some(q), Some((from, to))) = (d.hold_qp, d.hold_band) {
                    let steps = q - paint;
                    let cost = budgets * budget * 0.5f64.powf(f64::from(steps) / 6.0);
                    held = ((to - from) * cost) as usize;
                    assert!(
                        held as f64 <= 2.5 * f64::from(link.max(1)) * budget,
                        "{held}"
                    );
                    bands.push((i, steps, from, to));
                }
            }
            assert!(st.sweep.is_none(), "the sweep ends");
            assert_eq!(bands.last().unwrap().3, 1.0);
            bands
        };
        // The frames a sweep takes to cover the picture first, and the steps of its bands
        let first = |bands: &[(u16, u32, f64, f64)]| {
            let end = bands.iter().position(|b| b.3 == 1.0).unwrap();
            let steps = bands[..=end].iter().map(|b| b.1);
            (
                bands[end].0 - bands[0].0,
                steps.clone().min().unwrap(),
                steps.max().unwrap(),
                end + 1 == bands.len(),
            )
        };
        let (slow, finest, coarsest, _) = first(&sweep(1, 200.0));
        assert_eq!((finest, coarsest), (COARSE, COARSE));
        assert!(slow > 40, "{slow} frames");
        let bands = sweep(10, 200.0);
        let (fast, finest, _, once) = first(&bands);
        assert!((1..COARSE).contains(&finest) && !once, "{bands:?}");
        assert!(
            fast < slow / 2,
            "{fast} frames, {slow} at the session's rate"
        );
        let bands = sweep(10, 60.0);
        let (fast, finest, _, once) = first(&bands[1..]);
        assert!(finest == 0 && once && fast < 20, "{bands:?}");
    }

    /// A sweep whose bands, each a budget, would take longer than `REFINE_S` to cover the picture
    /// is coded a step coarser a band until its pace fits, and holds that pace: here a picture of
    /// four times as many budgets at the refresh's quantizer, half that six steps coarser.
    #[test]
    fn a_sweep_that_would_run_past_refine_s_is_coded_coarser() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let idle = |held: usize| EncoderQuality {
            last: Some(38),
            bytes: Some(budget as usize / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let refresh = held_refresh_quality(&s, idle(0));
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, idle(0));
        let window = (REFINE_S * s.target_fps).round() as usize;
        let mut bands: Vec<(f64, f64, u32)> = Vec::new();
        for i in 1..=(2 * window) as u16 {
            let held = bands.last().map_or(0, |(a, b, q)| {
                let cost = 4.0 * window as f64 * 2f64.powf(-f64::from(q - refresh) / 6.0);
                ((b - a) * cost * budget) as usize
            });
            let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle(held));
            if let (Some((a, b)), Some(q)) = (d.hold_band, d.hold_qp) {
                bands.push((a, b, q));
            }
        }
        assert_eq!(bands.last().unwrap().1, 1.0, "the sweep covers the picture");
        assert!(
            bands.len() <= window + window / 10,
            "within REFINE_S: {} bands",
            bands.len()
        );
        let mut counts = std::collections::BTreeMap::new();
        for b in &bands {
            *counts.entry(b.2).or_insert(0usize) += 1;
        }
        let (&pace, &held) = counts.iter().max_by_key(|(_, n)| **n).unwrap();
        assert!(
            (12..=15).contains(&(pace - refresh)) && held > bands.len() * 3 / 4,
            "most bands about the 12 steps that quarter the picture's cost: {counts:?}"
        );
        assert!(
            bands.iter().all(|b| b.2 <= pace + 1),
            "none past the pace: {counts:?}"
        );
    }

    /// A sweep whose frames stay past the budget at the least band, the rest of each frame costing
    /// what the band does not, refreshes the rest of the picture in one held frame and ends.
    #[test]
    fn a_sweep_past_its_budget_at_the_least_band_is_refreshed_whole() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps);
        let idle = |held: usize| EncoderQuality {
            last: Some(38),
            bytes: Some(budget as usize / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(held),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let floor = (3.0 * budget) as usize;
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, idle(0));
        let mut bands = Vec::new();
        let mut whole = None;
        for i in 1..=600u16 {
            let held = if bands.is_empty() { 0 } else { floor };
            let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle(held));
            match (d.hold_band, d.hold_qp) {
                (Some((a, b)), Some(_)) => bands.push(b - a),
                (None, Some(q)) if !bands.is_empty() => {
                    whole = Some((i, q));
                    break;
                }
                _ => {}
            }
        }
        let (at, q) = whole.expect("a whole held refresh");
        assert!(
            bands.len() <= 8 && bands.last().is_some_and(|&b| b <= 2.0 * LEAST_BAND),
            "bands halved down to the least: {bands:?}"
        );
        assert!(
            st.sweep.is_none() && q < 38,
            "the sweep ends in a refresh at {q}"
        );
        let after = (at + 1..=at + 600)
            .filter(|&i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle(floor)).send
            })
            .count();
        assert_eq!(after, 0, "and nothing goes out after it");
    }

    /// A session that holds no quantizer and measures nothing, whose frames of a still screen keep
    /// the size of the one before (libvpx's VP9 at 0.1 Mbit/s, over the budget and so never
    /// small), ends its cleanup after `EMPTY_S` of them rather than `REFINE_S`.
    #[test]
    fn a_cleanup_whose_frames_keep_one_size_ends() {
        let s = CaptureSettings {
            video_bitrate_kbps: 100,
            ..hw_settings()
        };
        let level = EncoderQuality {
            last: Some(51),
            bytes: Some(266),
            holds: false,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, level);
        let sent = (1..=2400u16)
            .filter(|&i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, level).send
            })
            .count();
        let run = (EMPTY_S * s.target_fps) as usize;
        assert!(
            (run..=run + 4).contains(&sent),
            "{sent} frames, not the {} of REFINE_S",
            (REFINE_S * s.target_fps) as usize
        );
    }

    /// AMD's VCN says no quantizer and has settled at the cleanup's rate. At a low frame rate it
    /// refines a still screen in frames of nearly one size, which end nothing, for as long as a page
    /// of text takes at the rate (`FINE_FRAMES`), nor do the empty ones it first makes up in for what
    /// it took over its target (`FineRate::repaying`). The frames it pads once it is done end the
    /// cleanup after `EMPTY_S`, as VCE's do that are further apart (`SAME_FRAME_SHARE`).
    #[test]
    fn a_cleanup_lasts_as_long_as_vcn_refines_at_any_frame_rate() {
        /// Each frame's share of the budget, and whether the rate control makes up for others. The
        /// second number is of the frames of one size that end a cleanup.
        type Coded = fn(u16, u16) -> (f64, bool);
        let nearly: Coded = |i, _| (1.0 - 0.07 * f64::from(i % 2), false);
        let padded: Coded = |i, _| (1.0 - 0.03 * f64::from(i % 2), false);
        // The last empty one has made up for it, and is what the next frame is decided on.
        let paused: Coded = |i, run| match i {
            40.. if i <= 40 + run => (0.01, i < 40 + run),
            _ => (1.0 - 0.07 * f64::from(i % 2), false),
        };
        for fps in [5.0, 8.0, 15.0, 30.0, 60.0] {
            // The seconds a page of 720p takes, whose finest rate is 276 kbps for a frame a second.
            for (rate, whole) in [
                (4000, CONVERGE_S),
                (1000, 12.42),
                (500, 24.84),
                (300, REFINE_S),
            ] {
                let s = CaptureSettings {
                    video_bitrate_kbps: rate,
                    target_fps: fps,
                    ..hw_settings()
                };
                let vcn = Some(FineRate {
                    kbps: (276.0 * fps) as i32,
                    settled_kbps: Some(rate),
                    repaying: false,
                });
                for (what, fine, coded, seconds) in [
                    ("nearly of one size", vcn, nearly, whole),
                    ("with empty ones between", vcn, paused, whole),
                    ("padded", vcn, padded, EMPTY_S),
                    ("VCE's", None, nearly, EMPTY_S),
                ] {
                    let mut st = StripeState::default();
                    let mut encoder = EncoderQuality {
                        last: None,
                        bytes: None,
                        holds: false,
                        reopens: false,
                        keys: true,
                        band: None,
                        coarse_pass: 0,
                        measures: false,
                        psnr: None,
                        refit: None,
                        follows_cap: true,
                        finer: 0,
                        ends_on_key: false,
                        fine,
                    };
                    decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, encoder);
                    let sent = (1..=2400u16)
                        .filter(|&i| {
                            let (share, repaying) = coded(i, (EMPTY_S * fps) as u16);
                            encoder.bytes = Some((share * frame_budget(rate, fps)) as usize);
                            encoder.fine = fine.map(|fine| FineRate { repaying, ..fine });
                            decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, encoder)
                                .send
                        })
                        .count() as f64;
                    let frames = (seconds * fps).floor();
                    assert!(
                        (frames..=frames + 4.0).contains(&sent),
                        "{sent} frames of {frames} at {fps} fps and {rate} kbps, {what}"
                    );
                }
            }
        }
    }

    #[test]
    fn motion_ends_a_band_sweep() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let idle = EncoderQuality {
            last: Some(38),
            bytes: Some(budget / 10),
            holds: true,
            reopens: false,
            keys: true,
            band: Some(budget),
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, idle);
        let first = (1..=200u16)
            .find(|&i| {
                decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, idle)
                    .hold_band
                    .is_some()
            })
            .expect("a sweep");
        let moving = decide_hw_fullframe(
            &mut st,
            &s,
            first + 1,
            Damage::Area(0.5),
            false,
            false,
            idle,
        );
        assert!(moving.send && moving.hold_qp.is_none() && moving.hold_band.is_none());
        assert!(st.sweep.is_none());
        let caret = decide_hw_fullframe(
            &mut st,
            &s,
            first + 2,
            Damage::Area(0.001),
            false,
            false,
            idle,
        );
        assert!(caret.hold_band.is_none());
    }

    #[test]
    fn a_recovery_key_frame_is_refined_until_the_rate_control_converges() {
        let s = hw_settings();
        let budget = frame_budget(s.video_bitrate_kbps, s.target_fps) as usize;
        let coarse = |i: u16| EncoderQuality {
            last: Some(40 - u32::from(i - 201)),
            bytes: Some(budget),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let clean = EncoderQuality {
            last: Some(8),
            bytes: Some(budget / 8),
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        assert!(
            (0..200).all(|i| !decide_hw_fullframe(
                &mut st,
                &s,
                i,
                Damage::None,
                false,
                false,
                clean
            )
            .send)
        );
        let join = decide_hw_fullframe(&mut st, &s, 200, Damage::None, false, true, clean);
        assert!(join.send && join.force_idr && join.hold_qp.is_none());
        let past_burst = 201 + s.video_paintover_burst_frames as u16 + 3;
        assert!(
            (201..past_burst).all(|i| {
                let d = decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, coarse(i));
                d.send && !d.force_idr && d.hold_qp.is_none()
            }),
            "the rate control keeps refining the key frame past the configured burst"
        );
        assert!(
            !decide_hw_fullframe(&mut st, &s, past_burst, Damage::None, false, false, clean).send,
            "until it converges"
        );
    }

    #[test]
    fn a_large_change_after_a_clean_still_screen_is_not_keyed_as_it_lands() {
        let s = CaptureSettings {
            video_paintover_burst_frames: 0,
            ..hw_settings()
        };
        let fine = EncoderQuality {
            last: Some(5),
            bytes: None,
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let coarse = EncoderQuality {
            last: Some(40),
            bytes: None,
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        let mut frame = 0u16;
        let mut step = |st: &mut StripeState, damage: Damage, q: EncoderQuality| {
            frame = frame.wrapping_add(1);
            decide_hw_fullframe(st, &s, frame, damage, false, false, q)
        };
        step(&mut st, Damage::Area(1.0), coarse);
        assert!(
            (0..100).all(|_| step(&mut st, Damage::None, fine).hold_qp.is_none()),
            "a finer rate control is left alone"
        );
        let landing = [
            step(&mut st, Damage::Area(1.0), fine),
            step(&mut st, Damage::Area(1.0), coarse),
        ];
        assert!(
            landing
                .iter()
                .all(|d| d.send && !d.force_idr && d.hold_qp.is_none()),
            "the change goes out at the session quality"
        );
        assert!(
            (0..12).any(|_| step(&mut st, Damage::None, coarse).force_idr),
            "and is keyed once the screen holds still"
        );
    }

    /// A screen that never holds still for the trigger (a caret blinking every other frame)
    /// still gets its cleanup, once the low-motion window passes, and the rest of the screen
    /// with it.
    #[test]
    fn low_motion_does_not_hold_off_the_cleanup_forever() {
        let s = CaptureSettings {
            paint_over_trigger_frames: 4,
            ..hw_settings()
        };
        let mut st = StripeState::default();
        run(&mut st, &s, Damage::Area(1.0), 3);
        let mut fired = None;
        for i in 0..40u16 {
            let damage = if i % 2 == 0 {
                Damage::Area(0.0005)
            } else {
                Damage::None
            };
            let d = decide_hw_fullframe(&mut st, &s, 100 + i, damage, false, false, HOLDS);
            if d.hold_qp.is_some() {
                fired = Some((i, d.force_idr));
                break;
            }
        }
        let (at, key) = fired.expect("a cleanup under low motion");
        assert_eq!(
            u32::from(at) + 4,
            s.paint_over_trigger_frames * LOW_MOTION_TRIGGERS,
            "at the end of the window since the scroll began"
        );
        assert!(key, "the scroll before it makes it a key frame");

        // After a long scroll the caret gets the cleanup once the scroll has aged out of the
        // window, not only after a quarter of every frame since it began.
        let mut st = StripeState::default();
        run(&mut st, &s, Damage::Area(1.0), 200);
        let window = s.paint_over_trigger_frames * LOW_MOTION_TRIGGERS;
        let fired = (0..200u16).find(|&i| {
            let damage = if i % 2 == 0 {
                Damage::Area(0.0005)
            } else {
                Damage::None
            };
            decide_hw_fullframe(&mut st, &s, 300 + i, damage, false, false, HOLDS).force_idr
        });
        let at = u32::from(fired.expect("a key frame under low motion after a long scroll"));
        assert!(
            at >= window && at <= window * 2,
            "{at} frames after the scroll stopped, window {window}"
        );
    }

    /// Sustained motion is not low motion: a screen changing every frame gets no cleanup until
    /// it stops.
    #[test]
    fn sustained_motion_gets_no_cleanup_until_it_stops() {
        let s = hw_settings();
        let mut st = StripeState::default();
        assert!(
            run(&mut st, &s, Damage::Area(0.5), 60)
                .iter()
                .all(|d| d.hold_qp.is_none())
        );
        assert!(
            run(&mut st, &s, Damage::Unknown, 60)
                .iter()
                .all(|d| d.hold_qp.is_none())
        );
    }

    /// A change of unknown extent counts toward a key frame only in runs: isolated ones (a
    /// caret on a capture that cannot say where it changed) are refreshed, never keyed.
    #[test]
    fn unknown_changes_count_toward_a_key_frame_only_in_runs() {
        let s = hw_settings();
        let mut st = StripeState::default();
        for _ in 0..20 {
            run(&mut st, &s, Damage::Unknown, 1);
            let still = run(&mut st, &s, Damage::None, 10);
            assert!(
                still[1].hold_qp.is_some() && !still[1].force_idr,
                "isolated changes are refreshed"
            );
            assert!(still.iter().all(|d| !d.force_idr), "and never keyed");
        }
        run(&mut st, &s, Damage::Unknown, 12);
        assert!(
            run(&mut st, &s, Damage::None, 10)
                .iter()
                .any(|d| d.force_idr),
            "a run of ten counts for more than half a screen"
        );
    }

    /// Motion outranks the burst: it sends at normal quality, drops a burst in flight, and forces
    /// no keyframe of its own.
    #[test]
    fn motion_sends_at_normal_quality_and_cancels_the_burst() {
        let s = hw_settings();
        let mut st = StripeState {
            h264_burst_frames_remaining: 3,
            paint_over_sent: true,
            no_motion_frame_count: 9,
            ..Default::default()
        };
        let d = decide_hw_fullframe(&mut st, &s, 1, Damage::Area(0.2), false, false, HOLDS);
        assert!(d.send && !d.force_idr && d.hold_qp.is_none());
        assert_eq!(d.target_qp, s.video_crf as u32);
        assert_eq!(st.h264_burst_frames_remaining, 0, "the burst is dropped");
        assert_eq!(st.no_motion_frame_count, 0);
        assert!(!st.paint_over_sent);
    }

    /// A requested key frame is coded at the rate control's own quality whatever the screen does:
    /// it answers a join or a loss, often on a link that fell behind, where a larger key frame
    /// would only fall behind again. On a still screen of a constant-quality session the burst
    /// behind it refines at the paint-over quality, a clean screen's included; under a constant
    /// rate it is not held.
    #[test]
    fn a_requested_key_frame_is_the_rate_controls_own() {
        let s = CaptureSettings {
            paint_over_trigger_frames: 30,
            ..crf_settings()
        };
        let (normal, paint) = (s.video_crf as u32, s.video_paintover_crf as u32);
        let mut st = StripeState::default();
        run(&mut st, &s, Damage::Area(1.0), 1);
        let join = decide_hw_fullframe(&mut st, &s, 2, Damage::None, false, true, HOLDS);
        assert!(join.send && join.force_idr && join.hold_qp.is_none() && join.target_qp == normal);
        assert_eq!(
            st.h264_burst_frames_remaining,
            s.video_paintover_burst_frames
        );
        let burst = decide_hw_fullframe(&mut st, &s, 3, Damage::None, false, false, HOLDS);
        assert!(
            burst.send && burst.hold_qp.is_none() && burst.target_qp == paint,
            "the burst refines at the paint-over quality"
        );

        let s = crf_settings();
        let mut st = StripeState::default();
        run(&mut st, &s, Damage::Area(1.0), 1);
        run(&mut st, &s, Damage::None, 12);
        assert!(st.clean_quality, "cleaned up");
        let join = decide_hw_fullframe(&mut st, &s, 30, Damage::None, false, true, HOLDS);
        assert!(
            join.force_idr && join.target_qp == normal,
            "a key frame on a clean screen at the session's quality"
        );
        let burst = decide_hw_fullframe(&mut st, &s, 31, Damage::None, false, false, HOLDS);
        assert_eq!(burst.target_qp, paint);

        let cbr = CaptureSettings {
            video_cbr_mode: true,
            paint_over_trigger_frames: 30,
            ..hw_settings()
        };
        let coarse = EncoderQuality {
            last: Some(40),
            bytes: None,
            holds: true,
            reopens: false,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &cbr, 1, Damage::Area(1.0), false, false, coarse);
        let join = decide_hw_fullframe(&mut st, &cbr, 2, Damage::None, false, true, coarse);
        assert!(join.force_idr && join.hold_qp.is_none());
        let burst = decide_hw_fullframe(&mut st, &cbr, 3, Damage::None, false, false, coarse);
        assert!(
            burst.send && burst.hold_qp.is_none(),
            "a constant rate refines the burst itself"
        );

        let mut moving = StripeState::default();
        let dirty = decide_hw_fullframe(&mut moving, &s, 1, Damage::Area(1.0), false, true, HOLDS);
        assert!(dirty.send && dirty.force_idr && dirty.hold_qp.is_none());
        assert_eq!(
            moving.h264_burst_frames_remaining, 0,
            "motion carries the refinement, so no burst is opened"
        );
    }

    /// At a constant quality the cleanup applies where the paint-over quality is finer than the
    /// session's, through the session's quality, whatever the encoder holds. At a constant rate
    /// it applies where the paint-over quality is finer than what the rate control last coded
    /// at, or the encoder does not say: held where the encoder holds a quantizer, and otherwise a
    /// refresh and its burst at the rate control's own quality, never a key frame. With the
    /// paint-over off a constant rate cleans up alike, to the paint-over quality, and a constant
    /// quality does not.
    #[test]
    fn the_cleanup_follows_the_rate_control_and_the_switch() {
        #[derive(Debug, PartialEq)]
        enum Seen {
            Held,
            Session,
            Unheld,
            Nothing,
        }
        for (cbr, paint, on, last, holds, seen) in [
            (true, 25, true, None, true, Seen::Held),
            (true, 18, true, Some(30), true, Seen::Held),
            (true, 18, true, Some(9), true, Seen::Nothing),
            (true, 18, true, Some(18), true, Seen::Nothing),
            (true, 18, true, Some(30), false, Seen::Unheld),
            (true, 18, true, None, false, Seen::Unheld),
            (true, 18, true, Some(9), false, Seen::Nothing),
            (false, 25, true, None, true, Seen::Nothing),
            (false, 18, true, None, true, Seen::Session),
            (false, 18, true, None, false, Seen::Session),
            (false, 18, false, None, true, Seen::Nothing),
            (true, 18, false, None, true, Seen::Held),
            (true, 18, false, Some(30), true, Seen::Held),
            (true, 18, false, Some(20), true, Seen::Held),
            (true, 18, false, Some(18), true, Seen::Nothing),
            (true, 18, false, Some(30), false, Seen::Unheld),
        ] {
            let s = CaptureSettings {
                video_cbr_mode: cbr,
                video_paintover_crf: paint,
                use_paint_over_quality: on,
                ..hw_settings()
            };
            let mut st = StripeState::default();
            let mut got = Seen::Nothing;
            for i in 0..40u16 {
                let damage = if i == 0 {
                    Damage::Area(1.0)
                } else {
                    Damage::None
                };
                let d = decide_hw_fullframe(
                    &mut st,
                    &s,
                    i,
                    damage,
                    false,
                    false,
                    EncoderQuality {
                        last,
                        bytes: None,
                        holds,
                        reopens: false,
                        keys: true,
                        band: None,
                        coarse_pass: 0,
                        measures: false,
                        psnr: None,
                        refit: None,
                        follows_cap: false,
                        finer: 0,
                        ends_on_key: false,
                        fine: None,
                    },
                );
                if i > 0 && d.send {
                    assert!(
                        !cbr || holds || !d.force_idr,
                        "a key frame where no quantizer is held: last={last:?}"
                    );
                    if let Some(q) = d.hold_qp {
                        assert!(
                            q >= s.video_paintover_crf as u32,
                            "held finer than the cleanup's {q}"
                        );
                        got = Seen::Held;
                    } else if d.target_qp != s.video_crf as u32 {
                        assert!(!cbr, "a constant rate keeps its session quality");
                        got = Seen::Session;
                    } else if got == Seen::Nothing {
                        got = Seen::Unheld;
                    }
                }
            }
            assert_eq!(
                got, seen,
                "cbr={cbr} paint={paint} on={on} last={last:?} holds={holds}"
            );
        }
    }

    /// At a constant quality the cleanup moves the session's quality to the paint-over one,
    /// holding no frame and coding no key frame: the refresh at the trigger and its burst, and
    /// under Turbo every frame from the refresh on, since a region stays at the paint-over quality
    /// until it moves again.
    #[test]
    fn a_constant_quality_cleanup_moves_the_session_quality() {
        for turbo in [false, true] {
            let s = CaptureSettings {
                video_streaming_mode: turbo,
                ..crf_settings()
            };
            let (normal, paint) = (s.video_crf as u32, s.video_paintover_crf as u32);
            let mut st = StripeState::default();
            let moving = run(&mut st, &s, Damage::Area(1.0), 3);
            assert!(
                moving.iter().all(|d| d.send
                    && !d.force_idr
                    && d.hold_qp.is_none()
                    && d.target_qp == normal)
            );
            let still = run(&mut st, &s, Damage::None, 16);
            assert!(
                still.iter().all(|d| d.hold_qp.is_none()),
                "no frame is held"
            );
            let sent: Vec<(usize, bool, u32)> = still
                .iter()
                .enumerate()
                .filter(|(_, d)| d.send)
                .map(|(i, d)| (i + 1, d.force_idr, d.target_qp))
                .collect();
            if !turbo {
                let cleanups = vec![
                    (2, false, paint),
                    (3, false, paint),
                    (4, false, paint),
                    (5, false, paint),
                ];
                assert_eq!(sent, cleanups, "a refresh at the trigger and its burst");
            } else {
                assert_eq!(sent.len(), 16, "Turbo sends every frame");
                assert_eq!(
                    sent[0],
                    (1, false, normal),
                    "the session's quality until the cleanup"
                );
                assert!(
                    sent[1..].iter().all(|r| r.2 == paint),
                    "the paint-over quality from the refresh on: {sent:?}"
                );
                assert!(sent.iter().all(|r| !r.1), "no key frame: {sent:?}");
            }
        }
    }

    /// An encoder whose quality change re-opens it codes the refresh that moves it as a key
    /// frame, which then counts as the key-frame cleanup: one key frame for one change, as main's
    /// paint-over sent, where the four-trigger key frame would have been a second.
    #[test]
    fn a_reopening_encoder_counts_its_refresh_as_the_key_frame() {
        let s = crf_settings();
        let reopens = EncoderQuality {
            last: None,
            bytes: None,
            holds: true,
            reopens: true,
            keys: true,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        let mut st = StripeState::default();
        for i in 0..3u16 {
            decide_hw_fullframe(&mut st, &s, i, Damage::Area(1.0), false, false, reopens);
        }
        let keys: Vec<usize> = (0..16u16)
            .map(|i| decide_hw_fullframe(&mut st, &s, 10 + i, Damage::None, false, false, reopens))
            .enumerate()
            .filter(|(_, d)| d.force_idr)
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(
            keys,
            vec![2],
            "the refresh at the trigger is the key frame, and the only one"
        );
    }

    /// A clean region keeps the paint-over quality through a small change (a caret), so an
    /// encoder whose quality change re-opens it does not go back and forth; motion, or a change
    /// of unknown extent, takes it back to the session's quality until its next cleanup.
    #[test]
    fn a_clean_region_keeps_its_quality_until_it_moves() {
        let s = CaptureSettings {
            video_streaming_mode: true,
            ..crf_settings()
        };
        let (normal, paint) = (s.video_crf as u32, s.video_paintover_crf as u32);
        let mut st = StripeState::default();
        run(&mut st, &s, Damage::Area(1.0), 3);
        run(&mut st, &s, Damage::None, 12);
        let caret = decide_hw_fullframe(&mut st, &s, 100, Damage::Area(0.001), false, false, HOLDS);
        assert_eq!(caret.target_qp, paint, "a caret keeps it");
        assert_eq!(
            decide_hw_fullframe(&mut st, &s, 101, Damage::None, false, false, HOLDS).target_qp,
            paint
        );
        let scroll = decide_hw_fullframe(&mut st, &s, 102, Damage::Area(0.5), false, false, HOLDS);
        assert_eq!(scroll.target_qp, normal, "motion takes it back");
        assert_eq!(
            decide_hw_fullframe(&mut st, &s, 103, Damage::None, false, false, HOLDS).target_qp,
            normal,
            "until the next cleanup"
        );
        run(&mut st, &s, Damage::None, 12);
        assert_eq!(
            decide_hw_fullframe(&mut st, &s, 120, Damage::Unknown, false, false, HOLDS).target_qp,
            normal
        );

        let off = CaptureSettings {
            use_paint_over_quality: false,
            ..s
        };
        let mut st = StripeState::default();
        run(&mut st, &off, Damage::Area(1.0), 3);
        assert!(
            run(&mut st, &off, Damage::None, 20)
                .iter()
                .all(|d| d.target_qp == normal),
            "paint-over off"
        );
    }

    /// Streaming and animated modes send every frame, and a scheduled interval forces the
    /// keyframe `periodic_idr_due` picks even with nothing else happening.
    #[test]
    fn hw_fullframe_streaming_and_scheduled_keyframes_send_unconditionally() {
        let mut s = hw_settings();
        s.video_streaming_mode = true;
        let mut st = StripeState::default();
        assert!(
            decide_hw_fullframe(&mut st, &s, 1, Damage::None, false, false, HOLDS).send,
            "streaming mode sends a static frame"
        );

        s.video_streaming_mode = false;
        let mut animated = StripeState::default();
        assert!(
            decide_hw_fullframe(&mut animated, &s, 1, Damage::None, true, false, HOLDS).send,
            "an animated overlay sends a static frame"
        );

        // 1 s at 60 fps: frame 60 is due, 61 is not.
        s.keyframe_interval_s = 1.0;
        let mut scheduled = StripeState::default();
        assert!(
            decide_hw_fullframe(
                &mut scheduled,
                &s,
                60,
                Damage::Area(1.0),
                false,
                false,
                HOLDS
            )
            .force_idr
        );
        let mut off_beat = StripeState::default();
        assert!(
            !decide_hw_fullframe(
                &mut off_beat,
                &s,
                61,
                Damage::Area(1.0),
                false,
                false,
                HOLDS
            )
            .force_idr
        );
    }

    /// A scheduled key frame is coded at the rate control's own quality, so on a still screen
    /// the cleanup refined it would throw that picture away each interval (x264 at 18 Mbit/s,
    /// 2560x1600 text: 52.5 dB down to 35-38 at every 2 s key frame). It waits for motion
    /// instead, which coarsens the picture anyway, and a caret is no motion; a key frame a
    /// consumer asks for is coded at once.
    #[test]
    fn a_scheduled_key_frame_waits_for_motion() {
        for base in [hw_settings(), crf_settings()] {
            let s = CaptureSettings {
                keyframe_interval_s: 1.0,
                ..base
            };
            let mut st = StripeState::default();
            let mut decide = |fc: u16, damage: Damage, asked: bool| {
                decide_hw_fullframe(&mut st, &s, fc, damage, false, asked, HOLDS)
            };
            decide(1, Damage::Area(1.0), false);
            for fc in 2..60 {
                decide(fc, Damage::None, false);
            }
            assert!(
                (60..200).all(|fc| !decide(fc, Damage::None, false).force_idr),
                "a still screen codes no scheduled key frame (cbr {})",
                s.video_cbr_mode
            );
            assert!(
                !decide(200, Damage::Area(0.001), false).force_idr,
                "nor does a caret"
            );
            assert!(
                decide(201, Damage::Area(1.0), false).force_idr,
                "the motion after it does"
            );
            assert!(!decide(202, Damage::Area(1.0), false).force_idr, "once");
            assert!(
                decide(203, Damage::None, true).force_idr,
                "a key frame asked for is coded on a still screen"
            );
        }
    }

    /// Software JPEG path emits on change and stays silent while static: the first frame
    /// sends every stripe (all dirty vs init), an identical static frame sends nothing, and a
    /// frame with changed top rows re-sends the dirty stripes. `use_cpu` forces the software path
    /// and paint-over is disabled to keep the static-frame assertions clean.
    #[test]
    fn x11_software_emits_on_change_and_stays_quiet_when_static() {
        let s = CaptureSettings {
            width: 128,
            height: 128,
            codec: Codec::Jpeg,
            use_cpu: true,
            jpeg_quality: 60,
            use_paint_over_quality: false,
            ..Default::default()
        };
        let mut p = X11Pipeline::new(s);
        let stride = 128 * 4;
        let frame_a = vec![10u8; stride * 128];
        let mut frame_b = frame_a.clone();
        for px in frame_b.iter_mut().take(stride * 40) {
            *px = 200;
        }
        let n1 = p.process(&frame_a, stride).len();
        let n2 = p.process(&frame_a, stride).len();
        let n3 = p.process(&frame_b, stride).len();
        assert!(
            n1 > 0,
            "first frame should emit (all stripes dirty vs init)"
        );
        assert_eq!(n2, 0, "identical static frame should emit nothing");
        assert!(n3 > 0, "changed frame should emit dirty stripes");
    }

    /// Software H.264 (the build's encoder), paint-over off, non-streaming: a requested IDR on
    /// a static screen is followed by a short recovery burst so rate control can refine the
    /// keyframe, instead of the stream going silent and stranding an unrefined keyframe. The
    /// stream goes quiet again once the burst ends.
    #[test]
    fn x11_software_h264_streams_recovery_burst_after_requested_idr() {
        let s = CaptureSettings {
            width: 128,
            height: 128,
            codec: Codec::H264,
            use_cpu: true,
            video_crf: 25,
            video_paintover_burst_frames: 5,
            use_paint_over_quality: false,
            video_streaming_mode: false,
            target_fps: 60.0,
            ..Default::default()
        };
        let mut p = X11Pipeline::new(s);
        let stride = 128 * 4;
        let frame = vec![10u8; stride * 128];
        assert!(!p.process(&frame, stride).is_empty(), "first frame emits");
        for _ in 0..4 {
            let _ = p.process(&frame, stride);
        }
        assert!(
            p.process(&frame, stride).is_empty(),
            "static screen is quiet before the request"
        );
        p.request_idr();
        assert!(
            !p.process(&frame, stride).is_empty(),
            "requested IDR emits on a static screen"
        );
        for i in 0..5 {
            assert!(
                !p.process(&frame, stride).is_empty(),
                "recovery burst frame {i} streams while static"
            );
        }
        assert!(
            p.process(&frame, stride).is_empty(),
            "stream goes quiet again after the recovery burst"
        );
    }

    /// A noise screen of 640x384 at `seed`: a rate control codes it still coarser than a cleanup's
    /// quantizer.
    fn noise(seed: u8) -> Vec<u8> {
        (0..640 * 4 * 384)
            .map(|i| {
                (i as u32)
                    .wrapping_mul(2654435761)
                    .wrapping_add(u32::from(seed) * 97) as u8
            })
            .collect()
    }

    /// A 640x384 screen of hashed bytes at `seed`, which no motion search predicts from another.
    ///
    /// `noise` repeats every 64 pixels, so a change of its seed is a shift x264's 64-pixel search
    /// finds, and what that costs depends on the motion predictors the session's history left.
    fn scattered(seed: u8) -> Vec<u8> {
        (0..640 * 4 * 384u32)
            .map(|i| {
                let mut x = i ^ u32::from(seed).wrapping_mul(0x9e37_79b9);
                x ^= x >> 16;
                x = x.wrapping_mul(0x7feb_352d);
                x ^= x >> 15;
                x = x.wrapping_mul(0x846c_a68b);
                (x ^ (x >> 16)) as u8
            })
            .collect()
    }

    /// A Turbo frame is decided on the hash of the frame before, which says nothing of where
    /// this one changed: a block that held still through the frame before and moves in this one
    /// is coded, not skipped as constant. The quantizer is pinned so x264's skip of a constant
    /// macroblock, which takes a reference no coarser than the frame, would hold.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_turbo_change_after_a_still_frame_is_coded_not_skipped() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;
        const W: usize = 256;
        const H: usize = 128;
        let mut p = X11Pipeline::new(CaptureSettings {
            width: W as i32,
            height: H as i32,
            codec: Codec::H264,
            use_cpu: true,
            video_streaming_mode: true,
            video_cbr_mode: true,
            video_bitrate_kbps: 20000,
            video_min_qp: 30,
            video_max_qp: 30,
            video_crf: 25,
            video_paintover_crf: 18,
            paint_over_trigger_frames: 15,
            use_paint_over_quality: true,
            keyframe_interval_s: 0.0,
            target_fps: 60.0,
            ..Default::default()
        });
        assert!(p.hw.is_none(), "the CPU path codes the frames");
        let stride = W * 4;
        let still = vec![60u8; stride * H];
        let mut moved = still.clone();
        for row in moved.chunks_mut(stride).take(80).skip(48) {
            row[96 * 4..128 * 4].fill(240);
        }
        let mut dec = Decoder::new().expect("decoder");
        let mut luma = 0u8;
        for frame in [&still, &still, &still, &moved] {
            for stripe in p.process(frame, stride) {
                let au = &stripe.data[crate::encoders::codec::VIDEO_HEADER_LEN..];
                if let Some(img) = dec.decode(au).expect("decode") {
                    let y_stride = img.strides().0;
                    luma = img.y()[64 * y_stride + 112];
                }
            }
        }
        assert!(
            luma > 180,
            "the block that moved after a still frame decodes as it moved: luma {luma}"
        );
    }

    /// A still screen x264 refines nothing more of at a constant rate, its frames slice headers
    /// alone, ends its cleanup after `EMPTY_S` of them rather than `CONVERGE_S`. The quantizer
    /// floor holds x264 at its coarsest, as at 0.1 Mbit/s, on every run and thread count.
    #[cfg(feature = "gpl")]
    #[test]
    fn an_x264_cleanup_whose_frames_refine_nothing_ends() {
        let mut p = X11Pipeline::new(CaptureSettings {
            width: 640,
            height: 384,
            codec: Codec::H264,
            use_cpu: true,
            video_cbr_mode: true,
            video_bitrate_kbps: 100,
            video_min_qp: 51,
            video_paintover_crf: 18,
            paint_over_trigger_frames: 15,
            use_paint_over_quality: true,
            target_fps: 60.0,
            ..Default::default()
        });
        for i in 0..12u8 {
            p.process(&noise(i), 640 * 4);
        }
        let window = converge_frames(&p.settings) as usize;
        let frames: Vec<Vec<usize>> = (0..window + 60)
            .map(|_| {
                p.process(&noise(42), 640 * 4)
                    .iter()
                    .map(|e| e.data.len())
                    .collect()
            })
            .collect();
        let last = frames
            .iter()
            .rposition(|f| !f.is_empty())
            .expect("a cleanup");
        let empty = crate::encoders::codec::VIDEO_HEADER_LEN + 4 * EMPTY_SLICE_BYTES;
        let run = (EMPTY_S * 60.0) as usize;
        assert!(last < window, "the cleanup ends at {last} of {window}");
        assert!(
            frames[last + 1 - run..=last]
                .iter()
                .flatten()
                .all(|&b| b <= empty),
            "on frames that carry nothing: {:?}",
            &frames[last + 1 - run..=last]
        );
    }

    /// x264's rate control reaches the paint-over quantizer within frames of motion ending, on frames
    /// that code what the rate has room for and skip the rest. A region held dirty that long after
    /// it moved is still owed its cleanup: 1080p text at 40 Mbit/s stood at 40 dB without it.
    #[cfg(feature = "gpl")]
    #[test]
    fn a_fine_last_frame_does_not_settle_a_picture_coded_coarser() {
        let paint = 18;
        let mut p = X11Pipeline::new(CaptureSettings {
            width: 640,
            height: 384,
            codec: Codec::H264,
            use_cpu: true,
            video_cbr_mode: true,
            video_bitrate_kbps: 8000,
            video_paintover_crf: paint,
            paint_over_trigger_frames: 15,
            use_paint_over_quality: true,
            damage_block_threshold: 10,
            damage_block_duration: 20,
            target_fps: 60.0,
            ..Default::default()
        });
        // `scattered`, since a page of `noise` is skipped whole after its first frame, and x264 as
        // patched then rests its quantizer coarser than the paint-over one.
        for i in 0..12u8 {
            p.process(&scattered(i), 640 * 4);
        }
        let mut still = scattered(42);
        for (i, p) in still.chunks_mut(4).enumerate() {
            if !(i / 640 / 8).is_multiple_of(3) {
                p.fill(200);
            }
        }
        let mut held = None;
        let mut after = 0;
        for _ in 0..400 {
            let coded = !p.process(&still, 640 * 4).is_empty();
            let st = &p.stripes[0];
            if st.in_damage_block {
                held = st.h264_encoder.as_ref().unwrap().last_qp();
            } else {
                after += u32::from(coded);
            }
        }
        assert!(
            held.is_some_and(|q| q <= paint as u32),
            "{held:?} as the hold ends"
        );
        assert!(after > 15, "{after} frames of cleanup");
        assert!(!p.stripes[0].left_coarse, "and it converged");
    }

    /// The probes (`X11Pipeline::hold`) of a Turbo session's first still frame coded at a
    /// cleanup's quality, as a key frame where `key`, and of the same frame in a second session
    /// where the screen moves on it.
    fn cleanup_frame_that_moved(s: &CaptureSettings, key: bool) -> [[(Option<u32>, bool); 2]; 2] {
        let still = noise(42);
        let lead = |p: &mut X11Pipeline| {
            for i in 0..3u8 {
                p.process(&noise(i), 640 * 4);
            }
        };
        let mut p = X11Pipeline::new(s.clone());
        lead(&mut p);
        let at = (0..300)
            .find(|_| {
                p.process(&still, 640 * 4);
                p.hold[0].0.is_some() && p.hold[0].1 == key
            })
            .expect("a still screen is cleaned up");
        let mut q = X11Pipeline::new(s.clone());
        lead(&mut q);
        for _ in 0..at {
            q.process(&still, 640 * 4);
        }
        assert!(
            !q.process(&noise(9), 640 * 4).is_empty(),
            "the moved frame is sent"
        );
        [p.hold, q.hold]
    }

    /// A Turbo frame is decided on the hash of the frame before it, so a change can land on a
    /// frame decided to be held whole at the cleanup's quantizer (VP8's refresh at a rate that
    /// leaves a band no room; the refresh and the key frame of an SVT-AV1 that holds no band, from
    /// the release that takes a new target with a picture). That frame is hashed before it is
    /// encoded and goes to the rate control, a refresh or a key frame alike.
    #[test]
    fn a_turbo_frame_decided_held_that_moved_goes_to_the_rate_control() {
        for (codec, kbps, keys) in [
            (Codec::Vp8, 50, &[false][..]),
            (Codec::Av1, 100, &[false, true]),
        ] {
            let s = CaptureSettings {
                width: 640,
                height: 384,
                codec,
                use_cpu: true,
                video_cbr_mode: true,
                video_bitrate_kbps: kbps,
                video_crf: 25,
                video_paintover_crf: 18,
                paint_over_trigger_frames: 15,
                use_paint_over_quality: true,
                video_streaming_mode: true,
                target_fps: 60.0,
                ..Default::default()
            };
            let p = X11Pipeline::new(s.clone());
            let quality = EncoderQuality::of(p.hw.as_ref().expect("a full-frame session"));
            if codec == Codec::Av1 && (!quality.holds || quality.band.is_some()) {
                continue;
            }
            assert!(quality.holds && quality.band.is_none(), "{codec:?}");
            for &key in keys {
                let [still, moved] = cleanup_frame_that_moved(&s, key);
                assert_eq!(
                    still[1], still[0],
                    "a frame that stood still keeps its hold"
                );
                assert!(moved[0].0.is_some() && moved[0].1 == key, "{moved:?}");
                assert_eq!(
                    moved[1],
                    (None, false),
                    "a held frame that moved is coded under the rate control"
                );
            }
        }
    }

    /// The same at a constant quality, whose cleanup moves the session's quality to the
    /// paint-over one while the screen stays clean (`decide_constant_quality`): a frame that
    /// moved is coded at the session's own.
    #[test]
    fn a_turbo_frame_at_the_paint_over_quality_that_moved_is_coded_at_the_session_quality() {
        let s = CaptureSettings {
            width: 640,
            height: 384,
            codec: Codec::Vp9,
            use_cpu: true,
            video_cbr_mode: false,
            video_crf: 25,
            video_paintover_crf: 18,
            paint_over_trigger_frames: 15,
            use_paint_over_quality: true,
            video_streaming_mode: true,
            target_fps: 60.0,
            ..Default::default()
        };
        assert!(
            X11Pipeline::new(s.clone()).hw.is_some(),
            "VP9 runs as a full-frame session"
        );
        let [still, moved] = cleanup_frame_that_moved(&s, false);
        assert_eq!(
            still,
            [(Some(18), false); 2],
            "a frame that stood still keeps it"
        );
        assert_eq!(
            moved,
            [(Some(18), false), (None, false)],
            "a frame that moved does not"
        );
    }

    /// The CPU path decides its cleanup inside its encode (`encode_cpu`), so a Turbo frame that
    /// codes a constant-quality software H.264 session at the paint-over quality
    /// while it holds still (`software::stripes_held_still`) is hashed before it is encoded: a
    /// change landing on its refresh or on a frame after it is coded at the session's quality,
    /// as without Turbo, and no key frame cleans the still screen up after the refresh. The
    /// change is `scattered`, so its size reads the quantizer it was coded at rather than what
    /// the motion search found.
    #[test]
    fn a_turbo_software_h264_frame_at_the_paint_over_quality_codes_a_change_at_the_session_quality()
    {
        use crate::encoders::codec::{FRAME_KEY, parse_video_type};
        let session = |turbo: bool| {
            let mut p = X11Pipeline::new(CaptureSettings {
                width: 640,
                height: 384,
                codec: Codec::H264,
                use_cpu: true,
                video_cbr_mode: false,
                video_crf: 25,
                video_paintover_crf: 18,
                paint_over_trigger_frames: 15,
                use_paint_over_quality: true,
                video_streaming_mode: turbo,
                target_fps: 60.0,
                ..Default::default()
            });
            assert!(p.hw.is_none(), "software H.264 runs on the CPU path");
            for i in 0..12u8 {
                p.process(&noise(i), 640 * 4);
            }
            p
        };
        let mut p = session(true);
        let (mut held, mut keys) = (None, Vec::new());
        for i in 0..300 {
            if held.is_none() && stripes_held_still(&p.stripes, &p.settings) {
                held = Some(i);
            }
            let out = p.process(&noise(42), 640 * 4);
            if out
                .iter()
                .any(|e| parse_video_type(e.data[1]).is_some_and(|(_, k)| k == FRAME_KEY))
            {
                keys.push(i);
            }
        }
        let held = held.expect("a still stripe is cleaned up");
        // OpenH264 moves its quantizer only by a rebuild, which opens on a key frame, so its
        // refresh at the paint-over quality is the one key frame the still screen costs.
        if cfg!(feature = "gpl") {
            assert!(
                keys.is_empty(),
                "no key frame cleans up the still screen: {keys:?}"
            );
        } else {
            assert!(
                keys.len() == 1 && keys[0] >= held,
                "only the rebuild at the refresh keys the still screen (held at {held}): {keys:?}"
            );
        }
        for at in [held, held + 15] {
            let jump = |turbo: bool| -> usize {
                let mut p = session(turbo);
                for _ in 0..at {
                    p.process(&noise(42), 640 * 4);
                }
                p.process(&scattered(9), 640 * 4)
                    .iter()
                    .map(|e| e.data.len())
                    .sum()
            };
            let (turbo, plain) = (jump(true), jump(false));
            assert!(
                turbo as f64 <= plain as f64 * 1.2,
                "a change {at} frames still is coded at the session's quality: {turbo} bytes \
                 against {plain}"
            );
        }
    }

    /// A constant-rate x264 session given more rate than its moving picture needs codes it no
    /// finer than the paint-over quantizer, unless the caller floors it elsewhere, and once
    /// the screen holds still its cleanup codes finer than that floor.
    #[cfg(all(feature = "gpl", x264_qp_offsets))]
    #[test]
    fn a_constant_rate_software_h264_session_floors_motion_at_the_paint_over_quantizer() {
        let session = |min_qp: i32| {
            X11Pipeline::new(CaptureSettings {
                width: 640,
                height: 384,
                codec: Codec::H264,
                use_cpu: true,
                video_cbr_mode: true,
                video_bitrate_kbps: 200_000,
                video_paintover_crf: 18,
                video_min_qp: min_qp,
                paint_over_trigger_frames: 15,
                use_paint_over_quality: true,
                target_fps: 60.0,
                ..Default::default()
            })
        };
        let qp = |p: &X11Pipeline| {
            p.stripes[0]
                .h264_encoder
                .as_ref()
                .and_then(|e| e.last_qp())
                .expect("the rate control says its quantizer")
        };
        let mut floored = session(0);
        let mut own = session(1);
        for i in 0..40u8 {
            floored.process(&noise(i), 640 * 4);
            own.process(&noise(i), 640 * 4);
        }
        assert!(
            qp(&floored) >= 17,
            "a moving frame is floored at the paint-over quantizer: {}",
            qp(&floored)
        );
        assert!(
            qp(&own) < 17,
            "a floor the caller names is kept instead: {}",
            qp(&own)
        );
        let mut finest = qp(&floored);
        for _ in 0..240 {
            floored.process(&noise(39), 640 * 4);
            finest = finest.min(qp(&floored));
        }
        assert!(
            finest < 17,
            "the cleanup codes the still screen finer than the floor: {finest}"
        );
    }

    /// The software path carries a 4:4:4 request exactly when the build's encoder does —
    /// libx264 at full range, so its log line says so; OpenH264 never, reporting the 4:2:0 it
    /// encodes — and without the request it reports 4:2:0. This is the same string the Wayland log
    /// builds from the same shared helper, so an identical session reads identically on both
    /// backends.
    #[test]
    fn x11_colorspace_desc_reports_what_the_software_encoder_carries() {
        let carries_444 = crate::encoders::software_fullcolor(Codec::H264);
        assert_eq!(
            carries_444,
            crate::encoders::software_library(Codec::H264) == "x264"
        );
        let i444 = if carries_444 {
            "I444 (Full Range)"
        } else {
            "I420 (Limited Range)"
        };
        for (fullcolor, expected) in [(true, i444), (false, "I420 (Limited Range)")] {
            let settings = CaptureSettings {
                width: 64,
                height: 64,
                codec: Codec::H264,
                use_cpu: true,
                video_fullcolor: fullcolor,
                ..Default::default()
            };
            let p = X11Pipeline::new(settings.clone());
            assert_eq!(
                p.encoder_name(),
                format!("CPU ({})", crate::encoders::software_library(Codec::H264))
            );
            assert_eq!(p.colorspace_desc(), expected);
            // The chroma and the range are each read from the session rather than assumed
            // equal: a 4:2:0 session converted at full range exists, so the two are no longer
            // the same answer.
            assert_eq!(
                p.colorspace_desc(),
                crate::encoders::colorspace_desc(
                    crate::encoders::session_fullcolor(None, &settings),
                    crate::encoders::session_full_range(None, &settings),
                ),
                "X11 and Wayland must describe the same session identically"
            );
        }
    }

    /// A frame whose source reports every change is decided on its rectangles alone, on the
    /// CPU path and a full-frame session alike: the first a pipeline codes is sent whole
    /// whatever it reports, a change the rectangles name is sent, and one they do not name is
    /// not, since no hash is taken.
    #[test]
    fn a_reported_frame_is_decided_on_its_rectangles() {
        for codec in [Codec::H264, Codec::Vp8] {
            let mut p = X11Pipeline::new(CaptureSettings {
                width: 64,
                height: 64,
                codec,
                use_cpu: true,
                use_paint_over_quality: false,
                ..Default::default()
            });
            let mut pixels = vec![0x80u8; 64 * 64 * 4];
            let rect = [Rectangle::new((0, 0).into(), (16, 16).into())];
            assert!(
                !p.process_reported(&pixels, 256, &[]).is_empty(),
                "{codec:?} first"
            );
            assert!(
                p.process_reported(&pixels, 256, &[]).is_empty(),
                "{codec:?} still"
            );
            pixels[0] = 0;
            assert!(
                p.process_reported(&pixels, 256, &[]).is_empty(),
                "{codec:?} unnamed"
            );
            pixels[4] = 0;
            assert!(
                !p.process_reported(&pixels, 256, &rect).is_empty(),
                "{codec:?} named"
            );
        }
    }

    /// A pipeline built with a report bound describes itself in it, and a frame it encodes is
    /// tallied with its bytes and its encode time.
    #[test]
    fn x11_pipeline_reports_the_session_it_settled_on() {
        let report = crate::report::StreamReport::new("x11");
        let _scope = crate::report::enter(&report);
        let mut p = X11Pipeline::new(CaptureSettings {
            width: 64,
            height: 64,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        });
        let info = report.info();
        assert_eq!(info.encoder, crate::encoders::software_library(Codec::H264));
        assert!(!info.hardware);
        assert_eq!(info.encoder_reason, "software encoding selected");
        assert_eq!(info.codec, "h264");
        assert_eq!(info.stripes, 1);
        assert!(info.gpu.is_empty());

        let pixels = vec![0x80u8; 64 * 64 * 4];
        let mut stripes = p.process(&pixels, 64 * 4);
        assert!(!stripes.is_empty(), "the first frame of a pipeline is sent");
        let start = crate::clock::now_ns();
        crate::encoders::software::FrameTiming::stamp(
            &mut stripes,
            start - 2_000_000,
            start - 1_000_000,
        );
        report.tally(&stripes);
        let totals = report.totals();
        assert_eq!(totals.frames, 1);
        assert_eq!(
            totals.bytes,
            stripes.iter().map(|s| s.data.len() as u64).sum::<u64>()
        );
        assert!(totals.encode_ns >= 1_000_000 && totals.pipeline_ns >= 2_000_000);
    }

    /// A software H.264 session where no engine may take the stream reshapes in place on a resize:
    /// software forced, encoding off the node, and a demotion, which a reshape at the same size
    /// keeps.
    #[test]
    fn x11_software_h264_reshapes_in_place_where_no_engine_may_take_it() {
        let s = CaptureSettings {
            width: 640,
            height: 384,
            codec: Codec::H264,
            use_cpu: true,
            ..Default::default()
        };
        let resized = CaptureSettings {
            width: 1280,
            height: 720,
            ..s.clone()
        };
        let mut p = X11Pipeline::new(s.clone());
        assert!(p.hw.is_none());
        assert!(p.reshape(&resized, true), "software was asked for");

        let off_node = CaptureSettings {
            use_cpu: false,
            encode_node_index: -1,
            ..s.clone()
        };
        let mut p = X11Pipeline::new(off_node.clone());
        assert!(p.reshape(
            &CaptureSettings {
                width: 1280,
                height: 720,
                ..off_node
            },
            true
        ));

        // The demotion `recover_hw` leaves.
        let mut p = X11Pipeline::new(s.clone());
        let live = CaptureSettings {
            use_cpu: false,
            ..s
        };
        assert!(p.reshape(&live, false));
        assert!(p.settings.use_cpu, "a reshape keeps the demotion");
        assert!(p.reshape(
            &CaptureSettings {
                width: 1280,
                height: 720,
                ..live
            },
            true
        ));
    }

    /// A capture larger than the engine's maximum H.264 picture comes up in software, and a
    /// resize into the engine's range rebuilds it there. Ignored by default; run with the GPU set.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn gpu_x11_h264_past_the_engine_maximum_takes_the_engine_once_resized() {
        let big = CaptureSettings {
            width: 8192,
            height: 4096,
            ..crate::x11::gpu_test_support::settings(Codec::H264)
        };
        let mut p = X11Pipeline::new(big.clone());
        assert!(
            p.hw.is_none(),
            "8192x4096 is past every engine's H.264 maximum"
        );
        let resized = CaptureSettings {
            width: 1362,
            height: 1036,
            ..big
        };
        assert!(
            !p.reshape(&resized, true),
            "the engine may take the new size"
        );
        let rebuilt = X11Pipeline::new(resized);
        assert!(rebuilt.hw.as_ref().is_some_and(FrameEncoder::is_hardware));
    }

    /// A JPEG stream's log line names the library that encodes it, as its report does.
    #[test]
    fn x11_jpeg_pipeline_names_its_encoder() {
        let report = crate::report::StreamReport::new("x11");
        let _scope = crate::report::enter(&report);
        let p = X11Pipeline::new(CaptureSettings {
            width: 64,
            height: 64,
            codec: Codec::Jpeg,
            use_cpu: true,
            ..Default::default()
        });
        assert_eq!(p.encoder_name(), format!("CPU ({})", report.info().encoder));
    }

    /// On a host with a hardware encoder the report names it, the GPU it runs on, and the node.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn gpu_x11_pipeline_reports_the_hardware_session() {
        let report = crate::report::StreamReport::new("x11");
        let _scope = crate::report::enter(&report);
        let p = X11Pipeline::new(CaptureSettings {
            width: 1280,
            height: 720,
            codec: Codec::H264,
            target_fps: 60.0,
            video_crf: 25,
            ..Default::default()
        });
        assert!(p.is_hardware(), "needs a hardware encoder on render node 0");
        let info = report.info();
        println!("{info:?}");
        assert!(info.hardware);
        assert_eq!(info.encoder, p.encoder_name());
        assert!(info.encoder_reason.is_empty());
        assert_eq!(info.encode_node, 0);
        assert!(!info.driver.is_empty());
    }

    /// On NVENC, which hashes a Turbo frame on the device: a still screen reads as still through
    /// its cleanup, whose capped frames are hashed on the CPU before they are coded, and cleans
    /// up. Mixed into the device's band state, the CPU hashes read every band as changed two
    /// frames in three, and the cleanup never came due. Ignored by default.
    #[test]
    #[cfg(target_os = "linux")]
    #[ignore]
    fn gpu_a_turbo_still_screen_reads_still_through_its_cleanup() {
        let (w, h) = (1280usize, 720usize);
        let mut p = X11Pipeline::new(CaptureSettings {
            width: w as i32,
            height: h as i32,
            codec: Codec::H264,
            target_fps: 60.0,
            video_cbr_mode: true,
            video_bitrate_kbps: 500,
            video_streaming_mode: true,
            use_paint_over_quality: true,
            ..crate::x11::gpu_test_support::settings(Codec::H264)
        });
        assert!(p.is_hardware(), "needs NVENC");
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let picture: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let (mut changed, mut held) = (0, 0);
        for n in 0..360 {
            let _ = p.process(&picture, w * 4);
            if n >= 60 && band_damage(&p.turbo_dirty).is_dirty() {
                changed += 1;
            }
            held += p.hw_state.h264_burst_frames_remaining.min(1);
        }
        assert_eq!(changed, 0, "a still picture read as changed");
        assert!(held > 0, "no cleanup ran");
    }

    /// With no motion, no request, and nothing for a cleanup to improve (the rate control codes
    /// at the paint-over quality), nothing is emitted at any frame-counter position: the GOP is
    /// infinite, so there is no scheduled IDR to break the silence.
    #[test]
    fn static_frames_stay_silent_without_request() {
        let s = CaptureSettings {
            use_paint_over_quality: false,
            ..hw_settings()
        };
        let clean = EncoderQuality {
            last: Some(s.video_paintover_crf as u32),
            ..HOLDS
        };
        let mut st = StripeState::default();
        for fc in [0u16, 1, 120, 240] {
            let d = decide_hw_fullframe(&mut st, &s, fc, Damage::None, false, false, clean);
            assert!(!d.send && !d.force_idr, "frame {fc} should stay idle");
        }
    }

    /// With paint-over off, a forced keyframe on a still screen still opens the recovery burst,
    /// so a constant-rate session can refine it.
    #[test]
    fn requested_idr_recovers_even_without_paint_over() {
        let s = CaptureSettings {
            use_paint_over_quality: false,
            video_paintover_burst_frames: 5,
            ..hw_settings()
        };
        let mut st = StripeState::default();
        let d = decide_hw_fullframe(&mut st, &s, 5, Damage::None, false, true, HOLDS);
        assert!(d.send && d.force_idr && d.hold_qp.is_none());
        assert_eq!(
            st.h264_burst_frames_remaining, 5,
            "recovery burst armed without paint-over"
        );
        let d = decide_hw_fullframe(&mut st, &s, 6, Damage::None, false, false, HOLDS);
        assert!(d.send && !d.force_idr);
        assert_eq!(d.target_qp, 25);
    }

    /// A key frame asked for on a still screen already cleaned up codes it again at the rate
    /// control's quality, so the screen is due its cleanup again a trigger period on, as after a
    /// loss; otherwise it stays as the key frame left it (VP8 and SVT-AV1 at 0.5 Mbit/s: 23-33 dB
    /// for good where the cleanup had reached 37-48).
    #[test]
    fn a_key_frame_asked_for_on_a_clean_screen_is_cleaned_up_again() {
        let s = hw_settings();
        let held = EncoderQuality {
            last: Some(30),
            ..HOLDS
        };
        let mut st = StripeState::default();
        decide_hw_fullframe(&mut st, &s, 0, Damage::Area(1.0), false, false, held);
        let cleaned = |st: &mut StripeState, from: u16| {
            (from..from + 40)
                .filter(|&i| {
                    decide_hw_fullframe(st, &s, i, Damage::None, false, false, held)
                        .hold_qp
                        .is_some()
                })
                .count()
        };
        assert!(cleaned(&mut st, 1) > 0, "the still screen is cleaned up");
        assert!(
            (41..80).all(|i| {
                !decide_hw_fullframe(&mut st, &s, i, Damage::None, false, false, held).send
            }),
            "and goes quiet"
        );
        let key = decide_hw_fullframe(&mut st, &s, 80, Damage::None, false, true, held);
        assert!(
            key.send && key.force_idr && key.hold_qp.is_none(),
            "the key frame asked for at the rate control's quality"
        );
        assert!(cleaned(&mut st, 81) > 0, "then the cleanup again");
    }

    #[test]
    fn configured_interval_restores_scheduled_keyframes() {
        let mut s = hw_settings();
        s.keyframe_interval_s = 2.0;
        assert!(periodic_idr_due(&s, 0));
        assert!(!periodic_idr_due(&s, 1));
        assert!(periodic_idr_due(&s, 120));
        s.keyframe_interval_s = 0.0;
        assert!(!periodic_idr_due(&s, 0) && !periodic_idr_due(&s, 120));
    }

    /// A held refresh of a constant-rate session is coarsened from the rate control's last
    /// quantizer to what a second of the target buys; a constant quality, or a rate control
    /// that coded near the paint-over quantizer, gets the paint-over one.
    #[test]
    fn a_held_refresh_fits_the_budget_a_constant_rate_leaves() {
        let cbr = CaptureSettings {
            video_cbr_mode: true,
            video_paintover_crf: 18,
            target_fps: 30.0,
            ..hw_settings()
        };
        let q = |s: &CaptureSettings, last| {
            held_refresh_quality(
                s,
                EncoderQuality {
                    last,
                    bytes: None,
                    holds: true,
                    reopens: false,
                    keys: true,
                    band: None,
                    coarse_pass: 0,
                    measures: false,
                    psnr: None,
                    refit: None,
                    follows_cap: false,
                    finer: 0,
                    ends_on_key: false,
                    fine: None,
                },
            )
        };
        assert_eq!(
            q(&cbr, Some(51)),
            22,
            "thirty frames of budget are 29 steps finer than the rate control"
        );
        assert_eq!(q(&cbr, Some(45)), 18);
        assert_eq!(q(&cbr, Some(30)), 18);
        assert_eq!(q(&cbr, None), 18);
        let crf = CaptureSettings {
            video_cbr_mode: false,
            ..cbr
        };
        assert_eq!(
            q(&crf, Some(45)),
            18,
            "a constant quality has no budget to fit"
        );
    }

    /// Damage rectangles report the share of the frame they cover, clipped to it.
    #[test]
    fn damage_rectangles_report_their_share_of_the_frame() {
        assert_eq!(Damage::of_rects(&[], 100, 100), Damage::None);
        let quarter = [Rectangle::new((0, 0).into(), (50, 50).into())];
        assert_eq!(Damage::of_rects(&quarter, 100, 100), Damage::Area(0.25));
        let past = [Rectangle::new((80, 80).into(), (50, 50).into())];
        assert_eq!(
            Damage::of_rects(&past, 100, 100),
            Damage::Area(0.04),
            "clipped to the frame"
        );
        let whole = [Rectangle::new((0, 0).into(), (200, 200).into())];
        assert_eq!(Damage::of_rects(&whole, 100, 100), Damage::Area(1.0));
    }

    /// The banded content hash reports the share of bands that changed, and nothing when the
    /// frame is the same.
    #[test]
    fn hash_damage_reports_the_bands_that_changed() {
        let (w, h) = (32usize, 256usize);
        let mut bands = Vec::new();
        let frame = vec![7u8; w * 4 * h];
        assert_eq!(
            hash_damage(&mut bands, &frame, w * 4, h, 10, 20),
            Damage::Area(1.0),
            "the first frame is all new"
        );
        assert_eq!(
            hash_damage(&mut bands, &frame, w * 4, h, 10, 20),
            Damage::None
        );
        let mut caret = frame.clone();
        caret[w * 4 * (DAMAGE_BAND_ROWS + 1)] = 0;
        let n = h.div_ceil(DAMAGE_BAND_ROWS);
        assert_eq!(
            hash_damage(&mut bands, &caret, w * 4, h, 10, 20),
            Damage::Area(1.0 / n as f32),
            "one band of {n}"
        );
    }

    /// A caret reads as the small change it is at every height of a 720-row screen, whichever
    /// bands it stands across.
    #[test]
    fn a_caret_is_a_small_change_wherever_it_stands() {
        let (w, h, caret) = (4usize, 720usize, 18usize);
        let frame = vec![7u8; w * 4 * h];
        for top in 0..=h - caret {
            let mut bands = Vec::new();
            hash_damage(&mut bands, &frame, w * 4, h, 10, 20);
            let mut blinked = frame.clone();
            for row in top..top + caret {
                blinked[row * w * 4] = 0;
            }
            let damage = hash_damage(&mut bands, &blinked, w * 4, h, 10, 20);
            assert!(
                damage.is_dirty() && !damage.is_motion(),
                "{damage:?} with the caret from row {top}"
            );
        }
    }

    /// The rows a band hash found changed map onto full-width rectangles, one per run of bands,
    /// the last clipped to the frame; before any hash the whole frame is dirty.
    #[test]
    fn band_rects_cover_the_runs_of_changed_bands() {
        let r = |y: i32, h: i32| Rectangle::new((0, y).into(), (64, h).into());
        let band = DAMAGE_BAND_ROWS as i32;
        let height = 3 * band + 4;
        assert_eq!(band_rects(&[], 64, height), vec![r(0, height)]);
        assert_eq!(
            band_rects(&[false, false, false, false], 64, height),
            vec![]
        );
        assert_eq!(
            band_rects(&[true, true, false, true], 64, height),
            vec![r(0, 2 * band), r(3 * band, 4)]
        );
        assert_eq!(band_damage(&[true, true, false, true]), Damage::Area(0.75));
        assert_eq!(band_damage(&[]), Damage::Area(1.0));
    }

    /// Band hashes taken elsewhere read as the share of the bands that changed: a caret's band of
    /// a 1080p screen is a small change and a window's 96 rows are motion; a first frame, or one
    /// of another height, is all new.
    #[test]
    fn hashed_damage_reports_the_bands_that_changed() {
        let n = 1080usize.div_ceil(DAMAGE_BAND_ROWS);
        let frame: Vec<u64> = (0..n as u64).collect();
        let mut last = Vec::new();
        assert_eq!(hashed_damage(&mut last, frame.clone()), Damage::Area(1.0));
        assert_eq!(hashed_damage(&mut last, frame.clone()), Damage::None);
        let mut caret = frame.clone();
        caret[6] ^= 1;
        let d = hashed_damage(&mut last, caret.clone());
        assert_eq!(d, Damage::Area(1.0 / n as f32));
        assert!(!d.is_motion());
        let mut window = caret.clone();
        for band in &mut window[320 / DAMAGE_BAND_ROWS..416 / DAMAGE_BAND_ROWS] {
            *band ^= 1;
        }
        assert!(hashed_damage(&mut last, window).is_motion());
        assert_eq!(
            hashed_damage(&mut last, frame[..n - 1].to_vec()),
            Damage::Area(1.0)
        );
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use crate::encoders::codec::{FRAME_KEY, VIDEO_HEADER_LEN, parse_video_type};
    use crate::webcam::decode::{Decoder as _, VideoDecoder};

    const W: usize = 320;
    const H: usize = 240;
    const SCROLL: usize = 30;

    /// Code a page through the X11 pipeline, in software or on the GPU (`cpu`): scrolled for
    /// `SCROLL` frames under a peak of `peak` kbps (0 uncapped), then held still under `then`,
    /// for `frames` in all, a caret blinking in its corner every other still frame but the last
    /// where `caret`, reported as a change of the whole frame, as a capture that cannot place one
    /// reports it (NvFBC's); the PSNR of the last picture shown against the page, the frames sent
    /// while still, the key frames after the first, and whether coarse blocks are left.
    fn scroll_then_still(
        codec: Codec,
        cpu: bool,
        peak: i32,
        then: i32,
        frames: usize,
        caret: bool,
    ) -> (f64, usize, usize, bool) {
        let (psnr, still, keys, coarse, _) =
            scroll_then_still_painted(codec, cpu, peak, then, frames, caret, false, 0);
        (psnr, still, keys, coarse)
    }

    /// `scroll_then_still` with the paint-over armed or not (`paint`, at quality 18), the page
    /// held still under `peak` for `hold` frames before `then` takes over, also returning the
    /// bytes the still frames came to.
    #[allow(clippy::too_many_arguments)]
    fn scroll_then_still_painted(
        codec: Codec,
        cpu: bool,
        peak: i32,
        then: i32,
        frames: usize,
        caret: bool,
        paint: bool,
        hold: usize,
    ) -> (f64, usize, usize, bool, usize) {
        let vbv = if peak > 0 {
            crate::encoders::CAPPED_VBV_FRAMES
        } else {
            0.0
        };
        let mut p = X11Pipeline::new(CaptureSettings {
            width: W as i32,
            height: H as i32,
            codec,
            use_cpu: cpu,
            target_fps: 60.0,
            video_crf: 25,
            video_paintover_crf: 18,
            use_paint_over_quality: paint,
            video_bitrate_kbps: if peak > 0 { peak } else { 8000 },
            video_vbv_multiplier: vbv,
            ..Default::default()
        });
        let whole = [Rectangle::new((0, 0).into(), (W as i32, H as i32).into())];
        let mut dec = VideoDecoder::new(codec).unwrap();
        let (mut still, mut keys, mut bytes) = (0, 0, 0);
        for t in 0..frames {
            if t == SCROLL + 1 + hold && peak > 0 {
                p.update_rate(then, vbv, 60.0);
            }
            let mut frame = crate::encoders::scrolled_text(W, H, t.min(SCROLL));
            let blinks = caret && t > SCROLL;
            if blinks && (t - SCROLL) % 2 == 1 && t + 1 < frames {
                for y in H - 16..H {
                    frame[(y * W + W - 16) * 4..(y * W + W) * 4].fill(255);
                }
            }
            let changed: &[_] = if t <= SCROLL || blinks { &whole } else { &[] };
            for f in p.process_reported(&frame, W * 4, changed) {
                still += usize::from(t > SCROLL);
                if t > SCROLL {
                    bytes += f.data.len() - VIDEO_HEADER_LEN;
                }
                keys += usize::from(
                    t > 0 && parse_video_type(f.data[1]).map(|(_, k)| k) == Some(FRAME_KEY),
                );
                assert!(dec.decode(&f.data[VIDEO_HEADER_LEN..]).expect("decode"));
            }
        }
        let shown = dec.frame().unwrap();
        let page = crate::encoders::scrolled_text(W, H, SCROLL);
        let mut mse = 0.0;
        for y in 0..H {
            for x in 0..W {
                let want = 16.0 + f64::from(page[(y * W + x) * 4]) * 219.0 / 255.0;
                let d = f64::from(shown.y[y * shown.y_stride + x]) - want;
                mse += d * d;
            }
        }
        let psnr = 10.0 * (255.0f64 * 255.0 / (mse / (W * H) as f64)).log10();
        (psnr, still, keys, p.hw_state.ledger.coarse(), bytes)
    }

    /// A capped constant quality bound to its peak counts no block clean that a refinement past
    /// its own quality planned: its rate control floors the blocks there, and they are refined
    /// again once the peak lets go; under a constant rate, or released, they are.
    #[test]
    fn a_bound_capped_quality_counts_no_block_clean_past_its_own_quality() {
        let settings = CaptureSettings {
            width: 64,
            height: 16,
            video_crf: 25,
            video_bitrate_kbps: 4000,
            target_fps: 60.0,
            ..Default::default()
        };
        let quality = EncoderQuality {
            last: Some(51),
            bytes: None,
            holds: false,
            reopens: false,
            keys: false,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        for (bound, cbr, clean) in [
            (true, false, false),
            (true, true, true),
            (false, false, true),
        ] {
            let mut st = StripeState {
                ledger: crate::ledger::BlockLedger::new(64, 16),
                ..Default::default()
            };
            st.ledger.frame([]);
            let plan = st
                .ledger
                .plan(0, usize::MAX, usize::MAX)
                .expect("every block");
            let d = HwFrameDecision {
                send: true,
                force_idr: false,
                target_qp: 25,
                hold_qp: None,
                hold_band: None,
                hold_change: None,
                measure: false,
                cap: None,
                refine: Some(crate::ledger::Refinement {
                    plan,
                    target: 15,
                    from: if bound { 51 } else { 25 },
                    reach: u32::MAX,
                }),
                constant: None,
                refresh: None,
                defer: None,
            };
            let settings = CaptureSettings {
                video_cbr_mode: cbr,
                ..settings.clone()
            };
            refinement_coded(
                &mut st,
                &settings,
                &d,
                quality,
                (1, Reference::Frame(0)),
                100,
                bound,
                bound && !cbr,
            );
            assert_eq!(
                st.ledger.settled(),
                clean,
                "bound {bound}, constant rate {cbr}"
            );
        }
    }

    /// A refreshing frame the encoder refused (no bytes) refreshes nothing: its blocks stay
    /// coarse for the next refresh frame, and the pace does not read it as one under budget.
    #[test]
    fn a_refresh_frame_that_came_out_as_nothing_refreshes_nothing() {
        let settings = CaptureSettings {
            width: 64,
            height: 16,
            video_crf: 25,
            video_bitrate_kbps: 4000,
            target_fps: 60.0,
            ..Default::default()
        };
        let mut st = StripeState {
            ledger: crate::ledger::BlockLedger::new(64, 16),
            ..Default::default()
        };
        st.ledger
            .frame([&Rectangle::new((0, 0).into(), (64, 16).into())]);
        st.ledger.coded(true, false);
        st.ledger.frame([]);
        let most = st.refresh.most(st.ledger.blocks());
        let (now, _) = st.ledger.refresh(usize::MAX).expect("coarse blocks");
        let d = HwFrameDecision {
            send: true,
            force_idr: false,
            target_qp: 25,
            hold_qp: None,
            hold_band: None,
            hold_change: None,
            measure: false,
            cap: None,
            refine: None,
            constant: None,
            refresh: Some(now),
            defer: None,
        };
        let quality = EncoderQuality {
            last: None,
            bytes: None,
            holds: false,
            reopens: false,
            keys: false,
            band: None,
            coarse_pass: 0,
            measures: false,
            psnr: None,
            refit: None,
            follows_cap: false,
            finer: 0,
            ends_on_key: false,
            fine: None,
        };
        refinement_coded(
            &mut st,
            &settings,
            &d,
            quality,
            (1, Reference::Frame(0)),
            0,
            false,
            false,
        );
        assert!(
            st.ledger.coarse(),
            "a frame of no bytes refreshed its blocks"
        );
        assert_eq!(st.refresh.most(st.ledger.blocks()), most, "the pace moved");
        refinement_coded(
            &mut st,
            &settings,
            &d,
            quality,
            (1, Reference::Frame(0)),
            100,
            false,
            false,
        );
        assert!(!st.ledger.coarse());
    }

    /// A capped libvpx quality its peak bound while the page scrolled codes the still page it
    /// leaves again once the peak lets go, without a key frame, to the uncapped session's
    /// quality, and leaves no coarse block.
    #[test]
    fn a_capped_libvpx_quality_refreshes_what_it_coded_bound() {
        for codec in [Codec::Vp8, Codec::Vp9] {
            let (plain, plain_still, _, _, plain_bytes) =
                scroll_then_still_painted(codec, true, 0, 0, 150, false, false, 0);
            let (capped, still, keys, coarse, bytes) =
                scroll_then_still_painted(codec, true, 100, 100_000, 150, false, false, 0);
            println!(
                "{codec:?}: uncapped {plain:.2} dB ({plain_still} frames, {plain_bytes} bytes while \
                 still), capped and refreshed {capped:.2} dB ({still} frames, {bytes} bytes)"
            );
            assert_eq!(keys, 0, "{codec:?}: a key frame");
            assert!(!coarse, "{codec:?}: coarse blocks left");
            assert!(still > 0, "{codec:?}: nothing refreshed the still page");
            assert!(
                capped >= plain,
                "{codec:?}: refreshed to {capped:.2} dB against {plain:.2}"
            );
        }
    }

    /// A capped SVT-AV1 quantizer its peak bound while the page scrolled codes the still page it
    /// leaves again once the peak lets go, without a key frame, to the uncapped session's
    /// quality, and leaves no coarse block.
    #[test]
    #[cfg(svtav1_sequence_qp)]
    fn a_capped_svtav1_quantizer_refreshes_what_it_coded_bound() {
        let (plain, plain_still, _, _, plain_bytes) =
            scroll_then_still_painted(Codec::Av1, true, 0, 0, 150, false, false, 0);
        let (capped, still, keys, coarse, bytes) =
            scroll_then_still_painted(Codec::Av1, true, 100, 100_000, 150, false, false, 0);
        println!(
            "Av1: uncapped {plain:.2} dB ({plain_still} frames, {plain_bytes} bytes while still), \
             capped and refreshed {capped:.2} dB ({still} frames, {bytes} bytes)"
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(still > 0, "nothing refreshed the still page");
        assert!(
            capped >= plain,
            "refreshed to {capped:.2} dB against {plain:.2}"
        );
    }

    /// `comes_to_the_paint_over` on SVT-AV1.
    #[test]
    #[cfg(svtav1_sequence_qp)]
    fn a_capped_svtav1_quantizer_comes_to_the_paint_over_once_its_peak_lets_go() {
        comes_to_the_paint_over(Codec::Av1, true);
    }

    /// NVENC's capped constant quantizer, bound while the page scrolled, codes the still page
    /// again once the peak lets go, without a key frame, to the uncapped session's quality.
    /// Ignored by default.
    #[test]
    #[ignore]
    fn gpu_a_capped_nvenc_quantizer_refreshes_what_it_coded_bound() {
        let session = X11Pipeline::new(CaptureSettings {
            width: W as i32,
            height: H as i32,
            codec: Codec::H264,
            video_bitrate_kbps: 100,
            video_vbv_multiplier: crate::encoders::CAPPED_VBV_FRAMES,
            ..Default::default()
        });
        if !session.hw.as_ref().is_some_and(|hw| hw.capped()) {
            println!("this GPU's encoder takes no peak under a constant quality; nothing is bound");
            return;
        }
        drop(session);
        let (plain, _, _, _) = scroll_then_still(Codec::H264, false, 0, 0, 150, false);
        let (capped, still, keys, coarse) =
            scroll_then_still(Codec::H264, false, 100, 100_000, 150, false);
        println!(
            "NVENC: uncapped {plain:.2} dB, capped and refreshed {capped:.2} dB, {still} frames sent while still"
        );
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(still > 0, "nothing refreshed the still page");
        assert!(
            capped >= plain - 1.0,
            "refreshed to {capped:.2} dB against {plain:.2}"
        );
    }

    /// NVENC's capped constant quantizer, bound while the page scrolled, codes the page again
    /// under a change the capture cannot place once the peak lets go: the ledger reads it as a
    /// change of the whole frame, which the encoder codes at the session's quantizer from the
    /// coarse picture before it, to the uncapped session's quality, without a key frame.
    /// Ignored by default.
    #[test]
    #[ignore]
    fn gpu_a_capped_nvenc_quantizer_codes_again_under_a_change_it_cannot_place() {
        let (plain, _, _, _) = scroll_then_still(Codec::H264, false, 0, 0, 150, true);
        let (capped, _, keys, coarse) =
            scroll_then_still(Codec::H264, false, 100, 100_000, 150, true);
        println!("NVENC under a caret: uncapped {plain:.2} dB, capped {capped:.2} dB");
        assert_eq!(keys, 0, "a key frame");
        assert!(!coarse, "coarse blocks left");
        assert!(
            capped >= plain - 1.0,
            "coded again to {capped:.2} dB against {plain:.2}"
        );
    }
    /// A capped quality its peak bound while the page scrolled, with the paint-over armed,
    /// ends where the uncapped session's paint-over leaves the page once a fast link's peak lets
    /// go, with no key frame: where the paint-over falls due after the peak let go, and where it
    /// falls due under the binding peak (held still 60 frames under it), spent short of its
    /// target, the still blocks owed it. `codec` through the X11 pipeline in software or on the
    /// GPU (`cpu`).
    fn comes_to_the_paint_over(codec: Codec, cpu: bool) {
        let (plain, plain_still, _, _, plain_bytes) =
            scroll_then_still_painted(codec, cpu, 0, 0, 300, false, true, 0);
        for hold in [0, 60] {
            let (capped, still, keys, coarse, bytes) =
                scroll_then_still_painted(codec, cpu, 100, 100_000, 300, false, true, hold);
            println!(
                "{codec:?} paint-over: uncapped {plain:.2} dB ({plain_still} frames, \
                 {plain_bytes} bytes while still), capped, held {hold} frames, {capped:.2} dB \
                 ({still} frames, {bytes} bytes)"
            );
            assert_eq!(keys, 0, "{codec:?}: a key frame");
            assert!(!coarse, "{codec:?}: coarse blocks left");
            assert!(
                capped >= plain - 0.5,
                "{codec:?}, held {hold}: {capped:.2} dB against the uncapped paint-over's {plain:.2}"
            );
        }
    }

    #[test]
    fn a_capped_libvpx_quality_comes_to_the_paint_over_once_its_peak_lets_go() {
        for codec in [Codec::Vp8, Codec::Vp9] {
            comes_to_the_paint_over(codec, true);
        }
    }

    /// `comes_to_the_paint_over` on NVENC. Ignored by default.
    #[test]
    #[ignore]
    fn gpu_a_capped_nvenc_quantizer_comes_to_the_paint_over_once_its_peak_lets_go() {
        comes_to_the_paint_over(Codec::H264, false);
    }
}

#[cfg(test)]
mod vbv_tests {
    /// VBV sizing policy: an infinite GOP uses 1.5 frames of headroom, scheduled keyframes
    /// relax to 3 frames, and an explicit multiplier overrides both and rescales with bitrate.
    #[test]
    fn vbv_policy() {
        use crate::encoders::vbv_bits;
        let frame = 4_000_000f64 / 60.0;
        assert_eq!(
            vbv_bits(4_000_000, 60.0, 0.0, 0.0),
            (frame * 1.5).round() as u32
        );
        assert_eq!(
            vbv_bits(4_000_000, 60.0, 2.0, 0.0),
            (frame * 3.0).round() as u32
        );
        assert_eq!(vbv_bits(4_000_000, 60.0, 2.0, 1.0), frame.round() as u32);
        assert_eq!(
            vbv_bits(8_000_000, 60.0, 0.0, 1.0),
            (2.0 * frame).round() as u32
        );
    }

    #[test]
    fn disabling_cbr_cleanup_skips_desktop_refinement_and_keeps_periodic_idrs() {
        use crate::CaptureSettings;
        use crate::encoders::Codec;
        use crate::encoders::software::StripeState;
        use crate::pipeline::{Damage, EncoderQuality, decide_hw_fullframe};

        let settings = CaptureSettings {
            codec: Codec::H264,
            target_fps: 60.0,
            video_cbr_mode: true,
            video_cbr_cleanup: false,
            use_paint_over_quality: false,
            video_paintover_burst_frames: 2,
            keyframe_interval_s: 1.0,
            ..Default::default()
        };
        assert!(!settings.cleans_up());
        let encoder = EncoderQuality {
            last: Some(30),
            bytes: Some(12_000),
            holds: false,
            reopens: false,
            keys: false,
            band: None,
            coarse_pass: 0,
            measures: true,
            psnr: Some(35.0),
            refit: None,
            follows_cap: true,
            finer: 0,
            ends_on_key: true,
            fine: None,
        };
        let mut st = StripeState::default();

        // Moving frame at counter 1: normal delta frame, no IDR.
        let d = decide_hw_fullframe(
            &mut st,
            &settings,
            1,
            Damage::Area(1.0),
            false,
            false,
            encoder,
        );
        assert!(d.send && !d.force_idr && d.cap.is_none() && !d.measure);

        // Immediately following repeated frame (e.g. 30 fps game in a 60 Hz host): must not
        // trigger a desktop CBR cleanup burst, cap, or reconstruction PSNR readback.
        let d = decide_hw_fullframe(&mut st, &settings, 2, Damage::None, false, false, encoder);
        assert!(!d.send && !d.force_idr && d.cap.is_none() && !d.measure);

        // Requested IDR on a still frame uses only the short settle burst, never a long
        // convergence loop or PSNR readbacks.
        let d = decide_hw_fullframe(&mut st, &settings, 3, Damage::None, false, true, encoder);
        assert!(d.send && d.force_idr && d.cap.is_none() && !d.measure);
        assert_eq!(st.h264_burst_frames_remaining, 2);
        for fc in 4..=5 {
            let d =
                decide_hw_fullframe(&mut st, &settings, fc, Damage::None, false, false, encoder);
            assert!(d.send && !d.force_idr && d.cap.is_none() && !d.measure);
        }
        let d = decide_hw_fullframe(&mut st, &settings, 6, Damage::None, false, false, encoder);
        assert!(!d.send);

        // Scheduled periodic IDR still fires on motion at the configured interval (60 frames).
        let d = decide_hw_fullframe(
            &mut st,
            &settings,
            60,
            Damage::Area(1.0),
            false,
            false,
            encoder,
        );
        assert!(d.send && d.force_idr && d.cap.is_none() && !d.measure);

        // A quantizer-holding CBR encoder also skips desktop cleanup when video_cbr_cleanup is off.
        let held_encoder = EncoderQuality {
            holds: true,
            measures: false,
            ..encoder
        };
        let mut held_st = StripeState::default();
        let d = decide_hw_fullframe(
            &mut held_st,
            &settings,
            1,
            Damage::Area(1.0),
            false,
            false,
            held_encoder,
        );
        assert!(d.send && !d.force_idr && d.hold_qp.is_none());
        let d = decide_hw_fullframe(
            &mut held_st,
            &settings,
            2,
            Damage::None,
            false,
            false,
            held_encoder,
        );
        assert!(!d.send && d.hold_qp.is_none());
    }
}
