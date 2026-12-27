/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The thread that draws a window, so that neither waits for the other: a key goes out while the
//! graphics card is busy, and the stream's pictures come to the screen while the window's thread is.
//!
//! The window's thread lays out what is around the picture and hands it over whole ([`Scene`]),
//! and the newest one counts. The decoder's thread leaves its newest picture where the scene says and
//! wakes this one ([`Painter::show`](crate::painter::Painter::show)). Everything is drawn here, and
//! everything that is made of a decoder's surfaces is this thread's.
//!
//! # Whose a picture is
//!
//! One picture is drawn, one waits, and the decoder makes one: the one drawn is let go of as the next
//! is taken, the one waiting as a newer one comes. Each holds what it is made of, its decoder's
//! memory with it. A decoder that fails or is made anew for another size leaves its last picture to
//! this thread, which shows it until the next decoder's first one; the memory goes with the picture.
//!
//! # When it stands
//!
//! A driver may not return from a call, and nobody else can draw to the window then. What the user
//! has to see, that the camera is on, is no longer said by a layout that was handed over but by one
//! that was drawn: [`Canvas::stands`] tells when one waits for too long, and the camera goes off.
//!
//! # When nothing is drawn
//!
//! A card that is reset, or taken away, draws nothing any more. A frame that fails is tried again
//! after a while, as such a failure may pass, and once they have failed for too long
//! ([`Canvas::fails`]) the window's thread is woken to make a new window.
//!
//! # When the program is put away
//!
//! A phone's program that is put away may give the graphics chip nothing more. The window's thread
//! waits until the last frame is done ([`Canvas::rest`]), and nothing is drawn until the program is
//! back.
//!
//! # Whose the surface is
//!
//! What draws is made on the window's thread, moves here, and goes back there to be dropped, as some
//! systems take the window's handle back only from the thread that got it. The window's thread
//! waits for that, though not forever. Past the limit this thread touches nothing any more once the
//! driver returns, and what draws is leaked with its hold on the window.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SendError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};
use selkies_client_core::chop::ChopMask;
use selkies_client_core::decode::{DecodedFrame, StillOverlayCompositor};
use selkies_ui::batch::{UiFrame, UiTextureFormat, UiTextureUpload};
use selkies_ui::draw::CpuSurface;

use crate::bar_strut::{BarEdge, BarStripSink, build_masked_bar_strip, split_crop_y};
use crate::chrome::RgbaImageRef;
use crate::front::CursorImage;
use crate::gpu::{PresentFrame, Sheet, StillSource, VideoSource, VideoZoomState, waits_for_screen};
use crate::painter::LatestPicture;

/// How long the window's thread waits for this one to let go of the window. Android takes the window
/// away as soon as the program returns, and ends one that draws on: there is no limit there.
const PATIENCE: Option<Duration> = if cfg!(target_os = "android") {
    None
} else {
    Some(Duration::from_secs(2))
};

/// How long a layout may wait to be drawn before the thread counts as standing.
const LATE: Duration = Duration::from_secs(1);

/// How long after a frame that failed it is tried again.
const AGAIN: Duration = Duration::from_millis(100);

/// The texture of the pointer this program draws, far from the interface's own.
const POINTER_TEXTURE: u32 = u32::MAX;

/// What draws to a window.
///
/// # Safety
/// Once it left a thread ([`Self::leave_thread`]) another may use it.
pub unsafe trait Draws {
    /// The window's size now, in pixels, where this program knows it without asking the system or
    /// the window's thread.
    fn size(&self) -> Option<(u32, u32)>;
    /// Brings the interface's textures up to date.
    ///
    /// # Errors
    /// What the graphics card's driver says.
    fn take_textures(&mut self, interface: &UiFrame) -> Result<(), String>;
    /// Draws and shows a frame.
    ///
    /// # Errors
    /// What the graphics card's driver says.
    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String>;
    /// Reads back a horizontal RGBA8 strip `[y_start, y_start + strip_height)` from the last
    /// uploaded video texture for Wayland `Layer::Top` bar-strut surfaces.
    fn read_video_strip_rgba(
        &mut self,
        _y_start: u32,
        _strip_height: u32,
        _out_rgba: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        None
    }
    /// Waits until the graphics card is done with what it was given.
    fn finish(&mut self);
    /// Keeps the window's pictures whole from now on, where nothing else does.
    fn keep_whole(&mut self) {}
    /// Waits until the frame that is `due` should be begun, to come with one of the screen's turns.
    fn await_turn(&mut self, _due: Due) {}
    /// Has the window's new click region count, which on Wayland comes with a frame, as none does.
    fn commit_region(&mut self) {}
    /// Leaves the calling thread, so that another may use it.
    fn leave_thread(&self);
}

/// What a frame is to be drawn for.
#[derive(Clone, Copy, Debug)]
pub struct Due {
    /// Whether it is to come at once, whole or not.
    pub at_once: bool,
    /// Whether it is for a picture of the stream alone.
    pub is_picture: bool,
    /// Whether more than one picture came for the last frame.
    pub was_crowded: bool,
}

/// A small picture of the window's thread.
#[derive(Clone, Default)]
pub struct Small {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Small {
    fn lent(&self) -> RgbaImageRef<'_> {
        RgbaImageRef {
            pixels: &self.pixels,
            width: self.width,
            height: self.height,
        }
    }
}

/// Target for pushing a masked top/bottom bar strip directly from the draw thread to a Wayland
/// `Layer::Top` host workarea surface.
pub struct BarStripTarget {
    pub edge: BarEdge,
    pub thickness_px: u32,
    pub scale_factor: f64,
    pub sink: BarStripSink,
}

/// What a window shows beside the interface.
#[derive(Default)]
pub struct Scene {
    /// The window's size, in pixels.
    pub size: (u32, u32),
    /// The size the interface is laid out for, in points.
    pub logical: (u32, u32),
    /// Where the stream's newest picture is, if it is to be seen.
    pub pictures: Option<LatestPicture>,
    /// What stands in for the stream's picture until there is one.
    pub preview: Option<Small>,
    /// The still picture over the stream's, which is let go of once it is on the graphics card.
    pub still: Option<Arc<StillOverlayCompositor>>,
    /// The interface as the processor drew it, where that draws the window.
    pub sheet: Option<Arc<CpuSurface>>,
    /// The bar at the top edge.
    pub bar: Option<Small>,
    /// The session's pointer where this program draws it, and its place in points.
    pub pointer: Option<(Arc<CursorImage>, [f32; 4])>,
    pub zoom: Option<VideoZoomState>,
    /// Whether transparent click-through seamless chop compositing is active on this window.
    pub chop: bool,
    /// Optional host workarea split `(edge, thickness_px)` cropping the bar strip out of the main
    /// seamless overlay window while the layer-shell bar surface renders it directly.
    pub bar_crop: Option<(BarEdge, u32)>,
    /// Optional Wayland `Layer::Top` bar strip target updated right after video present.
    pub bar_strip: Option<BarStripTarget>,
    /// Whether every picture is to be seen as soon as it can be, whole or not, as in a game.
    pub at_once: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stay {
    #[default]
    Draws,
    Leaves,
    /// Nobody waits for it any more.
    Abandoned,
}

#[derive(Default)]
struct Waiting {
    scene: Option<Scene>,
    /// The interface as it changed, of which the last is shown and all bring textures.
    interface: Vec<UiFrame>,
    /// How many pictures came.
    pictures: u32,
    /// Whether nobody can see the window, whose pictures then wait.
    covered: bool,
    /// Whether nothing may be drawn, and whether that is so by now.
    rests: bool,
    rested: bool,
    /// Whether what the window shows is to be drawn once more.
    again: bool,
    /// Whether there was a scene, without which there is nothing to draw.
    begun: bool,
    /// Since when something waits to be drawn, or is being drawn.
    since: Option<Instant>,
    /// Since when every frame has failed, and when the last is tried again.
    failing: Option<Instant>,
    retry: Option<Instant>,
    stay: Stay,
}

impl Waiting {
    /// Whether frames have failed for too long, in a window that is to be seen.
    fn fails(&self, now: Instant) -> bool {
        let since = self.failing.filter(|_| !self.covered && !self.rests);
        since.is_some_and(|since| now.saturating_duration_since(since) >= LATE)
    }

    /// Has what the window shows drawn once more, if there is anything.
    fn show_again(&mut self) {
        // What failed while nobody saw it says nothing.
        self.failing = None;
        self.again = self.begun;
        self.since = self.begun.then(Instant::now);
    }
}

/// Where the other threads leave what is to be drawn.
#[derive(Default)]
struct Desk {
    waiting: Mutex<Waiting>,
    bell: Condvar,
    /// Rung as the thread rests.
    rested: Condvar,
    /// Told as a frame fails, as they have for too long, and as one is drawn again.
    alarm: Mutex<Option<Alarm>>,
}

type Alarm = Box<dyn Fn() + Send>;

impl Desk {
    fn change(&self, change: impl FnOnce(&mut Waiting)) {
        change(&mut self.waiting.lock());
        self.bell.notify_one();
    }

    fn put(&self, scene: Scene, interface: Option<UiFrame>) {
        let mut old = None;
        self.change(|waiting| {
            old = waiting.scene.replace(scene);
            waiting.begun = true;
            waiting.since.get_or_insert_with(Instant::now);
            if let Some(interface) = interface {
                if let Some(last) = waiting.interface.last_mut() {
                    last.commands.clear();
                }
                waiting.interface.retain(UiFrame::has_texture_ops);
                waiting.interface.push(interface);
            }
        });
        drop(old);
    }

    /// Waits until there is something to draw, or returns that the thread is to leave.
    /// `shows` is whether the stream's picture is to be seen as things are, and `finish` waits for
    /// what was drawn, as the thread comes to rest.
    fn next(&self, shows: bool, mut finish: impl FnMut()) -> bool {
        let mut waiting = self.waiting.lock();
        loop {
            if waiting.stay != Stay::Draws {
                return false;
            }
            if waiting.rests && !waiting.rested {
                MutexGuard::unlocked(&mut waiting, &mut finish);
                waiting.rested = waiting.rests;
                self.rested.notify_all();
                continue;
            }
            // A picture nobody is to see is no reason to draw.
            let picture = waiting.pictures > 0 && shows && !waiting.covered;
            if !waiting.rests && (waiting.scene.is_some() || waiting.again || picture) {
                waiting.since.get_or_insert_with(Instant::now);
                return true;
            }
            match waiting.retry.filter(|_| !waiting.covered && !waiting.rests) {
                Some(retry) => {
                    if self.bell.wait_until(&mut waiting, retry).timed_out() {
                        waiting.retry = None;
                        waiting.again = true;
                    }
                }
                None => self.bell.wait(&mut waiting),
            }
        }
    }

    /// Whether it is a new picture alone that is to be drawn.
    fn is_for_picture(&self) -> bool {
        let waiting = self.waiting.lock();
        waiting.pictures > 0 && waiting.scene.is_none() && !waiting.again
    }

    /// Takes what is to be drawn by now, or nothing if the thread is to do something else since.
    fn take(&self) -> Option<Waiting> {
        let mut waiting = self.waiting.lock();
        if waiting.stay != Stay::Draws || waiting.rests {
            return None;
        }
        let taken = std::mem::take(&mut *waiting);
        (waiting.covered, waiting.begun) = (taken.covered, taken.begun);
        (waiting.since, waiting.failing) = (taken.since, taken.failing);
        Some(taken)
    }

    /// What was taken last is on the screen.
    fn drawn(&self) {
        let mut waiting = self.waiting.lock();
        waiting.since = waiting.scene.is_some().then(Instant::now);
        let failed = waiting.failing.take().is_some();
        drop(waiting);
        if failed {
            self.tell();
        }
    }

    fn tell(&self) {
        if let Some(alarm) = &*self.alarm.lock() {
            alarm();
        }
    }

    /// What was taken last could not be drawn. Returns whether the one before could.
    fn failed(&self) -> bool {
        let now = Instant::now();
        let mut waiting = self.waiting.lock();
        let is_first = waiting.failing.is_none();
        waiting.failing.get_or_insert(now);
        waiting.retry = Some(now + AGAIN);
        let fails = waiting.fails(now);
        drop(waiting);
        if is_first || fails {
            self.tell();
        }
        is_first
    }
}

// SAFETY: as of what is in the box.
unsafe impl Draws for Box<dyn Draws> {
    fn size(&self) -> Option<(u32, u32)> {
        (**self).size()
    }

    fn take_textures(&mut self, interface: &UiFrame) -> Result<(), String> {
        (**self).take_textures(interface)
    }

    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        (**self).present(frame)
    }

    fn read_video_strip_rgba(
        &mut self,
        y_start: u32,
        strip_height: u32,
        out_rgba: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        (**self).read_video_strip_rgba(y_start, strip_height, out_rgba)
    }

    fn finish(&mut self) {
        (**self).finish();
    }

    fn keep_whole(&mut self) {
        (**self).keep_whole();
    }

    fn await_turn(&mut self, due: Due) {
        (**self).await_turn(due);
    }

    fn commit_region(&mut self) {
        (**self).commit_region();
    }

    fn leave_thread(&self) {
        (**self).leave_thread();
    }
}

/// What draws, on its way from one thread to the other.
struct Carried<D>(D);

// SAFETY: it left its thread before it is sent (`Draws::leave_thread`), and `Draws` promises the rest.
unsafe impl<D: Draws> Send for Carried<D> {}

/// The window's side of the thread that draws it. Dropping it takes the window back.
pub struct Canvas<D: Draws + 'static> {
    desk: Arc<Desk>,
    back: Receiver<Carried<D>>,
    thread: JoinHandle<()>,
    patience: Option<Duration>,
    /// Whether the interface was handed over once.
    has_interface: bool,
}

impl<D: Draws + 'static> Canvas<D> {
    /// Has a thread of its own draw with `draws`.
    ///
    /// # Errors
    /// That the system gives no thread.
    pub fn begin(draws: D) -> std::io::Result<Self> {
        Self::with_patience(draws, PATIENCE)
    }

    fn with_patience(draws: D, patience: Option<Duration>) -> std::io::Result<Self> {
        let desk = Arc::new(Desk::default());
        let (give, back) = channel();
        draws.leave_thread();
        let (carried, own) = (Carried(draws), Arc::clone(&desk));
        let thread = std::thread::Builder::new()
            .name("draw".to_owned())
            .spawn(move || work(&own, carried, &give))?;
        Ok(Self {
            desk,
            back,
            thread,
            patience,
            has_interface: false,
        })
    }

    /// Hands over what the window shows from now on, and the interface where it changed.
    pub fn hand(&mut self, scene: Scene, interface: Option<UiFrame>) {
        self.has_interface |= interface.is_some();
        self.desk.put(scene, interface);
    }

    /// Whether the thread has the interface, which it keeps.
    pub const fn has_interface(&self) -> bool {
        self.has_interface
    }

    /// Whether what the window shows is not what was handed over last, and has not been for long: the
    /// driver does not return or does not draw, or the thread is gone.
    pub fn stands(&self, now: Instant) -> bool {
        let waiting = self.desk.waiting.lock();
        // A window nobody sees may be given nothing to draw to.
        let since = waiting.since.filter(|_| !waiting.covered && !waiting.rests);
        self.thread.is_finished()
            || since.is_some_and(|since| now.saturating_duration_since(since) >= LATE)
    }

    /// Whether the last frame was not drawn, or none has been for long: what is to be seen is not what
    /// the window shows.
    pub fn is_blind(&self, now: Instant) -> bool {
        self.desk.waiting.lock().failing.is_some() || self.stands(now)
    }

    /// Whether frames have been failing for too long, in a window that is to be seen.
    pub fn fails(&self, now: Instant) -> bool {
        self.desk.waiting.lock().fails(now)
    }

    /// What is told, on the thread that draws, as a frame fails, as they have for too long, and as one
    /// is drawn again.
    pub fn alarm(&self, alarm: impl Fn() + Send + 'static) {
        *self.desk.alarm.lock() = Some(Box::new(alarm));
    }

    /// Says whether other windows cover this one, or it is minimized.
    pub fn cover(&self, covered: bool) {
        self.desk.change(|waiting| {
            if std::mem::replace(&mut waiting.covered, covered) && !covered {
                waiting.show_again();
            }
        });
    }

    /// Says whether nothing may be drawn. Where that is so, returns once the last frame is done.
    pub fn rest(&self, rests: bool) {
        self.desk.change(|waiting| {
            if std::mem::replace(&mut waiting.rests, rests) && !rests {
                waiting.show_again();
            }
            waiting.rested &= rests;
        });
        let until = self.patience.map(|patience| Instant::now() + patience);
        let mut waiting = self.desk.waiting.lock();
        while rests && !waiting.rested && !self.thread.is_finished() {
            let slice = Instant::now() + Duration::from_millis(100);
            self.desk.rested.wait_until(&mut waiting, slice);
            if until.is_some_and(|until| Instant::now() >= until) {
                log::warn!(target: "desktop", "the graphics card does not come to rest");
                return;
            }
        }
    }

    /// What tells the thread that a picture came.
    pub fn shower(&self) -> impl Fn() + Send + Sync + use<D> {
        let desk = Arc::clone(&self.desk);
        move || desk.change(|waiting| waiting.pictures = waiting.pictures.saturating_add(1))
    }
}

impl<D: Draws + 'static> Drop for Canvas<D> {
    fn drop(&mut self) {
        self.desk.change(|waiting| waiting.stay = Stay::Leaves);
        let Some(patience) = self.patience else {
            let _ = self.back.recv();
            return;
        };
        if self.back.recv_timeout(patience).err() == Some(RecvTimeoutError::Timeout) {
            self.desk.change(|waiting| waiting.stay = Stay::Abandoned);
            log::warn!(target: "desktop", "the graphics card does not let go of the window");
        }
    }
}

fn work<D: Draws>(desk: &Desk, mut carried: Carried<D>, give: &Sender<Carried<D>>) {
    let mut shown = Shown::default();
    let whole = waits_for_screen() != Some(false);
    if whole {
        carried.0.keep_whole();
    }
    let mut frames = 0_u64;
    let mut was_crowded = false;
    loop {
        let shows = shown.scene.pictures.is_some();
        if !desk.next(shows, || carried.0.finish()) {
            break;
        }
        // What comes until then is in the frame.
        carried.0.await_turn(Due {
            at_once: !whole || shown.scene.at_once,
            // A pointer that is drawn here is followed as closely as can be.
            is_picture: shown.scene.pointer.is_none() && desk.is_for_picture(),
            was_crowded,
        });
        let Some(waiting) = desk.take() else {
            continue;
        };
        was_crowded = waiting.pictures > 1;
        match shown.draw(&mut carried.0, waiting) {
            Ok(()) => {
                desk.drawn();
                frames += 1;
                log::debug!(target: "desktop", "frame {frames} is drawn");
            }
            Err(why) => {
                carried.0.commit_region();
                if desk.failed() {
                    log::warn!(target: "desktop", "the graphics card does not draw: {why}");
                }
            }
        }
    }
    drop(shown);
    if desk.waiting.lock().stay == Stay::Abandoned {
        std::mem::forget(carried);
        return;
    }
    carried.0.leave_thread();
    if let Err(SendError(kept)) = give.send(carried) {
        std::mem::forget(kept);
    }
}

/// What the window shows.
#[derive(Default)]
struct Shown {
    scene: Scene,
    interface: Option<UiFrame>,
    picture: Option<Arc<DecodedFrame>>,
    /// The pointer that is on the graphics card.
    pointer: Option<Arc<CursorImage>>,
    /// Whether the still picture is on the graphics card and to be seen.
    still: bool,
    bar_strip_rgba: Vec<u8>,
    bar_presented: Option<(u64, Option<Arc<ChopMask>>)>,
    bar_presented_split: Option<(BarEdge, u32)>,
}

impl Shown {
    fn draw<D: Draws>(&mut self, draws: &mut D, waiting: Waiting) -> Result<(), String> {
        for mut interface in waiting.interface {
            if interface.has_texture_ops() {
                draws.take_textures(&interface)?;
                interface.uploads.clear();
                interface.releases.clear();
            }
            self.interface = Some(interface);
        }
        if let Some(scene) = waiting.scene {
            self.still = scene.still.is_some();
            self.scene = scene;
        }
        let pointer = self.interface.as_mut().zip(self.scene.pointer.as_ref());
        let pointed = pointer.is_some();
        if let Some((interface, (image, place))) = pointer {
            lay_pointer(interface, image, *place, &mut self.pointer);
            if interface.has_texture_ops() {
                draws.take_textures(interface)?;
                interface.uploads.clear();
            }
        }
        let slot = self.scene.pictures.as_ref();
        self.picture = slot.and_then(|slot| slot.lock().clone());

        // The window may have another size by now than the scene was made for, which is stretched.
        let (width, height) = draws.size().unwrap_or(self.scene.size);
        let live = self.picture.as_deref().map(VideoSource::Frame);
        let preview = self.scene.preview.as_ref().map(Small::lent);
        let still = self.scene.still.take();
        let chop_mask = self
            .scene
            .chop
            .then(|| self.picture.as_deref().and_then(|f| f.chop.as_deref()))
            .flatten();
        let chop_crop_y = self
            .picture
            .as_deref()
            .and_then(|f| split_crop_y(self.scene.bar_crop, f.height));
        let drawn = draws.present(PresentFrame {
            fb_width: width,
            fb_height: height,
            logical_width: self.scene.logical.0,
            logical_height: self.scene.logical.1,
            video: live.or(preview.map(VideoSource::Preview)),
            still_overlay: still
                .as_ref()
                .map(StillSource::New)
                .or(self.still.then_some(StillSource::Kept)),
            sheet: self.scene.sheet.as_deref().map(|interface| Sheet {
                interface,
                pointer: self
                    .scene
                    .pointer
                    .as_ref()
                    .map(|(image, place)| (&**image, *place)),
            }),
            ui_frame: self.interface.as_ref(),
            chrome_rgba: self.scene.bar.as_ref().map(Small::lent),
            video_zoom: self.scene.zoom,
            chop_mask,
            chop_crop_y,
        });
        if drawn.is_ok()
            && let (Some(target), Some(frame), Some(mask)) =
                (&self.scene.bar_strip, self.picture.as_deref(), chop_mask)
        {
            let split = (target.edge, target.thickness_px);
            let presented = (frame.serial(), frame.chop.clone());
            if self.bar_presented.as_ref() != Some(&presented)
                || self.bar_presented_split != Some(split)
            {
                let strip_y = match target.edge {
                    BarEdge::Top => 0,
                    BarEdge::Bottom => frame.height.saturating_sub(target.thickness_px),
                };
                if let Some((sw, sh)) = draws.read_video_strip_rgba(
                    strip_y,
                    target.thickness_px,
                    &mut self.bar_strip_rgba,
                ) {
                    let scale_f = target.scale_factor.max(0.5);
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "display scale factor fits cleanly in i32"
                    )]
                    let scale_i = scale_f.round().max(1.0) as i32;
                    let (bgra, input_rects) = build_masked_bar_strip(
                        &self.bar_strip_rgba,
                        sw,
                        sh,
                        strip_y,
                        mask,
                        scale_f,
                    );
                    target.sink.present(sw, sh, scale_i, bgra, input_rects);
                    self.bar_presented = Some(presented);
                    self.bar_presented_split = Some(split);
                }
            }
        } else if self.scene.bar_strip.is_none() {
            self.bar_presented = None;
            self.bar_presented_split = None;
        }
        if let Some(interface) = self.interface.as_mut().filter(|_| pointed) {
            interface.commands.remove(0);
        }
        // A window without a size takes nothing in.
        if width == 0 || height == 0 || drawn.is_err() {
            self.scene.still = still;
        }
        drawn
    }
}

/// Puts the pointer's `image` at `place` under all of the interface in `frame`, as its first command;
/// `known` is the picture the graphics card has.
fn lay_pointer(
    frame: &mut UiFrame,
    image: &Arc<CursorImage>,
    place: [f32; 4],
    known: &mut Option<Arc<CursorImage>>,
) {
    if !known
        .as_ref()
        .is_some_and(|known| Arc::ptr_eq(known, image))
    {
        frame.uploads.push(UiTextureUpload::Full {
            id: POINTER_TEXTURE,
            width: image.width,
            height: image.height,
            format: UiTextureFormat::Rgba8,
            pixels: image.pixels.clone(),
        });
        *known = Some(Arc::clone(image));
    }
    let mut laid = UiFrame::new();
    laid.push_image(
        place,
        [0.0, 0.0, 1.0, 1.0],
        0.0,
        [255; 4],
        POINTER_TEXTURE,
        false,
        [0.0; 4],
    );
    frame.commands.splice(0..0, laid.commands);
}

#[cfg(test)]
mod tests;
