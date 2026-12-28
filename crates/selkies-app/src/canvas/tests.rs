/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::ThreadId;
use std::time::Instant;

use selkies_client_core::decode::{DecoderBackend, Picture};
use selkies_ui::batch::{UiCmd, UiTextureId};

use super::*;

/// More than any of this takes.
const LONG: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Seen {
    /// The number of the picture in each frame.
    frames: Mutex<Vec<Option<u16>>>,
    /// The textures that were let go of, which stand for all that is done to them.
    textures: Mutex<Vec<UiTextureId>>,
    uploads: AtomicUsize,
    /// Whether the still picture was new in each frame that had one.
    stills: Mutex<Vec<bool>>,
    commands: AtomicUsize,
    /// Whether it is held before a frame, waiting for the screen, and whether it is there.
    turn_held: AtomicBool,
    awaiting: AtomicBool,
    /// Whether each frame was to come at once.
    at_once: Mutex<Vec<bool>>,
    /// How wide the interface was that the processor drew, and where the pointer over it.
    sheets: Mutex<Vec<(u32, Option<f32>)>>,
    /// How many of its calls are under way, and whether it is held in the middle of a frame.
    drawing: AtomicBool,
    held: AtomicBool,
    /// Whether the driver refuses to draw.
    refuses: AtomicBool,
    /// How often it was waited for.
    finished: AtomicUsize,
    dropped: Mutex<Option<ThreadId>>,
}

impl Seen {
    fn until(&self, there: impl Fn(&Self) -> bool) {
        let begun = Instant::now();
        while !there(self) {
            assert!(begun.elapsed() < LONG, "it did not come");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn drew(&self, picture: Option<u16>) -> bool {
        self.frames.lock().last() == Some(&picture)
    }
}

struct Fake(Arc<Seen>);

// SAFETY: it has nothing of a thread.
unsafe impl Draws for Fake {
    fn size(&self) -> Option<(u32, u32)> {
        Some((640, 480))
    }

    fn take_textures(&mut self, interface: &UiFrame) -> Result<(), String> {
        self.0.textures.lock().extend(&interface.releases);
        let uploads = interface.uploads.len();
        self.0.uploads.fetch_add(uploads, Ordering::SeqCst);
        Ok(())
    }

    fn present(&mut self, frame: PresentFrame<'_>) -> Result<(), String> {
        self.0.drawing.store(true, Ordering::SeqCst);
        while self.0.held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.0.refuses.load(Ordering::SeqCst) {
            self.0.drawing.store(false, Ordering::SeqCst);
            return Err("the device is lost".to_owned());
        }
        if let Some(still) = frame.still_overlay {
            let new = matches!(still, StillSource::New(_));
            self.0.stills.lock().push(new);
        }
        if let Some(sheet) = frame.sheet {
            let pointer = sheet.pointer.map(|(_, place)| place[0]);
            self.0.sheets.lock().push((sheet.interface.width, pointer));
        }
        let commands = frame.ui_frame.map_or(0, |ui| ui.commands.len());
        self.0.commands.store(commands, Ordering::SeqCst);
        self.0.frames.lock().push(match frame.video {
            Some(VideoSource::Frame(picture)) => Some(picture.frame_id),
            _ => None,
        });
        self.0.drawing.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn finish(&mut self) {
        self.0.finished.fetch_add(1, Ordering::SeqCst);
    }

    fn await_turn(&mut self, Due { at_once, .. }: Due) {
        self.0.at_once.lock().push(at_once);
        self.0.awaiting.store(true, Ordering::SeqCst);
        while self.0.turn_held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.0.awaiting.store(false, Ordering::SeqCst);
    }

    fn leave_thread(&self) {}
}

impl Drop for Fake {
    fn drop(&mut self) {
        assert!(!self.0.drawing.load(Ordering::SeqCst));
        *self.0.dropped.lock() = Some(std::thread::current().id());
    }
}

fn begin(patience: Duration) -> (Canvas<Fake>, Arc<Seen>) {
    let seen = Arc::<Seen>::default();
    let canvas = Canvas::with_patience(Fake(Arc::clone(&seen)), Some(patience));
    (canvas.expect("a thread"), seen)
}

fn picture(id: u16) -> Arc<DecodedFrame> {
    let pixels = Picture::Rgba(vec![0; 16]);
    let backend = DecoderBackend::SoftwareOpenH264;
    Arc::new(DecodedFrame::new((2, 2), id, backend, pixels).expect("a picture"))
}

fn showing(slot: &LatestPicture) -> Scene {
    Scene {
        pictures: Some(Arc::clone(slot)),
        ..Scene::default()
    }
}

/// An interface of so many commands, which lets go of a texture.
fn interface(commands: usize, texture: UiTextureId) -> UiFrame {
    UiFrame {
        commands: vec![UiCmd::Unclip; commands],
        releases: vec![texture],
        ..UiFrame::default()
    }
}

#[test]
fn a_picture_is_shown_without_the_window() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    canvas.hand(showing(&slot), None);
    seen.until(|seen| seen.drew(None));
    for id in [1, 2] {
        *slot.lock() = Some(picture(id));
        show();
        seen.until(|seen| seen.drew(Some(id)));
    }
}

#[test]
fn a_picture_nobody_is_to_see_is_not_drawn() {
    let (mut canvas, seen) = begin(LONG);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.drew(None));
    canvas.shower()();
    canvas.hand(Scene::default(), Some(interface(1, 1)));
    seen.until(|seen| seen.commands.load(Ordering::SeqCst) == 1);
    assert_eq!(seen.frames.lock().len(), 2);
}

#[test]
fn the_pictures_of_a_covered_window_wait_until_it_is_seen() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    canvas.hand(showing(&slot), None);
    seen.until(|seen| seen.drew(None));
    canvas.cover(true);
    for id in 1..=3 {
        *slot.lock() = Some(picture(id));
        show();
    }
    std::thread::sleep(Duration::from_millis(30));
    canvas.cover(false);
    seen.until(|seen| seen.drew(Some(3)));
    assert_eq!(*seen.frames.lock(), [None, Some(3)]);
}

#[test]
fn the_newest_scene_is_drawn_and_no_texture_is_lost() {
    let (mut canvas, seen) = begin(LONG);
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), Some(interface(1, 1)));
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    for of in 2..=9 {
        canvas.hand(Scene::default(), Some(interface(of as usize, of)));
    }
    // One without a change of the interface keeps it.
    canvas.hand(Scene::default(), None);
    seen.held.store(false, Ordering::SeqCst);
    seen.until(|seen| seen.frames.lock().len() == 2);
    assert_eq!(seen.commands.load(Ordering::SeqCst), 9);
    assert_eq!(*seen.textures.lock(), (1..=9).collect::<Vec<_>>());
}

#[test]
fn a_pointer_goes_where_it_is_told_to_and_leaves_the_interface_as_it_was() {
    let (mut canvas, seen) = begin(LONG);
    let image = Arc::new(CursorImage {
        width: 1,
        height: 1,
        hot: (0, 0),
        pixels: vec![255; 4],
    });
    let at = |x: f32| Scene {
        pointer: Some((Arc::clone(&image), [x, 0.0, 1.0, 1.0])),
        ..Scene::default()
    };
    canvas.hand(at(0.0), Some(interface(3, 1)));
    seen.until(|seen| seen.frames.lock().len() == 1);
    assert_eq!(seen.commands.load(Ordering::SeqCst), 4);
    canvas.hand(at(9.0), None);
    seen.until(|seen| seen.frames.lock().len() == 2);
    assert_eq!(seen.commands.load(Ordering::SeqCst), 4);
    assert_eq!(seen.uploads.load(Ordering::SeqCst), 1);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.frames.lock().len() == 3);
    assert_eq!(seen.commands.load(Ordering::SeqCst), 3);
}

#[test]
fn the_interface_the_processor_drew_stays_as_pictures_come() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    let image = CursorImage {
        width: 1,
        height: 1,
        hot: (0, 0),
        pixels: vec![255; 4],
    };
    let scene = Scene {
        sheet: Some(Arc::new(CpuSurface::new(8, 4))),
        pointer: Some((Arc::new(image), [3.0, 0.0, 1.0, 1.0])),
        ..showing(&slot)
    };
    canvas.hand(scene, None);
    seen.until(|seen| seen.drew(None));
    *slot.lock() = Some(picture(1));
    show();
    seen.until(|seen| seen.drew(Some(1)));
    assert_eq!(*seen.sheets.lock(), [(8, Some(3.0)); 2]);
}

#[test]
fn a_frame_that_waited_for_the_screen_has_the_newest_picture() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    seen.turn_held.store(true, Ordering::SeqCst);
    canvas.hand(showing(&slot), None);
    seen.until(|seen| seen.awaiting.load(Ordering::SeqCst));
    for id in 1..=3 {
        *slot.lock() = Some(picture(id));
        show();
    }
    canvas.hand(showing(&slot), Some(interface(2, 1)));
    seen.turn_held.store(false, Ordering::SeqCst);
    seen.until(|seen| seen.drew(Some(3)));
    assert_eq!(seen.commands.load(Ordering::SeqCst), 2);
    assert_eq!(*seen.frames.lock(), [Some(3)]);
}

#[test]
fn a_program_that_is_put_away_as_a_frame_waits_draws_it_no_more() {
    let (mut canvas, seen) = begin(LONG);
    seen.turn_held.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.awaiting.load(Ordering::SeqCst));
    let own = Arc::clone(&seen);
    let screen = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        own.turn_held.store(false, Ordering::SeqCst);
    });
    canvas.rest(true);
    screen.join().expect("the screen");
    assert!(seen.frames.lock().is_empty());
    canvas.rest(false);
    seen.until(|seen| seen.drew(None));
}

#[test]
fn a_games_pictures_come_at_once() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    let scene = Scene {
        at_once: true,
        ..showing(&slot)
    };
    canvas.hand(scene, None);
    seen.until(|seen| seen.drew(None));
    *slot.lock() = Some(picture(1));
    show();
    seen.until(|seen| seen.drew(Some(1)));
    assert_eq!(seen.at_once.lock().last(), Some(&true));
}

#[test]
fn one_picture_is_drawn_and_one_waits() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    let pictures: Vec<_> = (0..5).map(picture).collect();
    let held = || pictures.iter().filter(|p| Arc::strong_count(p) > 1).count();
    *slot.lock() = Some(Arc::clone(&pictures[0]));
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(showing(&slot), None);
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    for picture in &pictures[1..] {
        *slot.lock() = Some(Arc::clone(picture));
        show();
        assert_eq!(held(), 2);
    }
    seen.held.store(false, Ordering::SeqCst);
    seen.until(|seen| seen.drew(Some(4)));
    assert_eq!(*seen.frames.lock(), [Some(0), Some(4)]);
    assert_eq!(held(), 1);
}

#[test]
fn a_still_picture_is_let_go_of_once_it_is_on_the_card() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, still) = (LatestPicture::default(), Arc::default());
    canvas.hand(
        Scene {
            still: Some(Arc::clone(&still)),
            ..showing(&slot)
        },
        None,
    );
    seen.until(|seen| seen.drew(None));
    seen.until(|_| Arc::strong_count(&still) == 1);
    *slot.lock() = Some(picture(1));
    canvas.shower()();
    seen.until(|seen| seen.drew(Some(1)));
    assert_eq!(*seen.stills.lock(), [true, false]);
}

#[test]
fn a_driver_that_does_not_draw_a_layout_is_found_out() {
    let (mut canvas, seen) = begin(LONG);
    let late = || Instant::now() + LATE;
    assert!(!canvas.stands(late()), "nothing waits");
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    canvas.hand(Scene::default(), None);
    assert!(!canvas.stands(Instant::now()), "it has a while");
    assert!(canvas.stands(late()));
    seen.held.store(false, Ordering::SeqCst);
    seen.until(|seen| seen.frames.lock().len() == 2);
    seen.until(|_| !canvas.stands(late()));

    seen.refuses.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    std::thread::sleep(Duration::from_millis(30));
    assert!(canvas.stands(late()), "it was not drawn");
    seen.refuses.store(false, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|_| !canvas.stands(late()));
}

#[test]
fn a_frame_that_fails_is_tried_again_and_one_that_goes_on_failing_is_told() {
    let (mut canvas, seen) = begin(LONG);
    let told = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&told);
    canvas.alarm(move || {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let late = || Instant::now() + LATE;
    seen.refuses.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|_| canvas.fails(late()));
    assert!(!canvas.fails(Instant::now()), "it may pass");
    seen.refuses.store(false, Ordering::SeqCst);
    seen.until(|seen| seen.frames.lock().len() == 1);
    seen.until(|_| !canvas.fails(late()));
    seen.until(|_| told.load(Ordering::SeqCst) == 2);
    assert!(
        !canvas.is_blind(Instant::now()),
        "told as it began and ended"
    );

    seen.refuses.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|_| told.load(Ordering::SeqCst) == 3);
    assert!(canvas.is_blind(Instant::now()), "from the first on");
    seen.until(|_| told.load(Ordering::SeqCst) > 3);
    assert!(canvas.fails(Instant::now()));
    canvas.cover(true);
    assert!(!canvas.fails(late()), "nobody sees it");
}

#[test]
fn a_program_that_is_put_away_waits_for_the_last_frame_and_draws_no_other() {
    let (mut canvas, seen) = begin(LONG);
    let (slot, show) = (LatestPicture::default(), canvas.shower());
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(showing(&slot), None);
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    let own = Arc::clone(&seen);
    let driver = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(own.finished.load(Ordering::SeqCst), 0);
        own.held.store(false, Ordering::SeqCst);
    });
    canvas.rest(true);
    assert_eq!(seen.finished.load(Ordering::SeqCst), 1);
    driver.join().expect("the driver");
    let drawn = seen.frames.lock().len();

    *slot.lock() = Some(picture(1));
    show();
    canvas.hand(showing(&slot), Some(interface(1, 1)));
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(seen.frames.lock().len(), drawn);
    assert!(!canvas.stands(Instant::now() + LATE), "it is to rest");

    canvas.rest(false);
    seen.until(|seen| seen.drew(Some(1)));
    assert_eq!(*seen.textures.lock(), [1]);
}

#[test]
fn a_covered_window_that_is_given_nothing_to_draw_to_is_drawn_once_it_is_seen() {
    let (mut canvas, seen) = begin(LONG);
    canvas.cover(true);
    canvas.cover(false);
    std::thread::sleep(Duration::from_millis(10));
    assert!(seen.frames.lock().is_empty(), "there is no scene yet");
    assert!(!canvas.stands(Instant::now() + LATE));
    canvas.cover(true);
    seen.refuses.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    std::thread::sleep(Duration::from_millis(30));
    assert!(!canvas.stands(Instant::now() + LATE), "nobody sees it");
    seen.refuses.store(false, Ordering::SeqCst);
    canvas.cover(false);
    seen.until(|seen| seen.drew(None));
    seen.until(|_| !canvas.stands(Instant::now() + LATE));
}

#[test]
fn a_window_that_closes_in_the_middle_of_a_frame_waits_for_it() {
    let (mut canvas, seen) = begin(LONG);
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    let own = Arc::clone(&seen);
    let driver = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        assert!(own.dropped.lock().is_none());
        own.held.store(false, Ordering::SeqCst);
    });
    drop(canvas);
    assert_eq!(*seen.dropped.lock(), Some(std::thread::current().id()));
    driver.join().expect("the driver");
}

#[test]
fn nothing_touches_the_window_once_nobody_waits_any_more() {
    let (mut canvas, seen) = begin(Duration::from_millis(20));
    seen.held.store(true, Ordering::SeqCst);
    canvas.hand(Scene::default(), None);
    seen.until(|seen| seen.drawing.load(Ordering::SeqCst));
    canvas.hand(Scene::default(), Some(interface(1, 1)));
    let desk = Arc::downgrade(&canvas.desk);
    drop(canvas);
    seen.held.store(false, Ordering::SeqCst);
    seen.until(|_| desk.strong_count() == 0);
    assert_eq!(seen.frames.lock().len(), 1);
    assert!(seen.textures.lock().is_empty());
    assert!(seen.dropped.lock().is_none());
}
