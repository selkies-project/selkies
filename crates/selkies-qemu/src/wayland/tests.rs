// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session against a stand-in compositor on its own thread, which answers when and as a
//! test tells it to.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::mpsc as channel;
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use wayland_protocols::ext::data_control::v1::server::{
    ext_data_control_device_v1 as device, ext_data_control_manager_v1 as manager,
    ext_data_control_offer_v1 as offer, ext_data_control_source_v1 as source,
};
use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as dmabuf,
};
use wayland_protocols::wp::viewporter::server::{
    wp_viewport as viewport, wp_viewporter as viewporter,
};
use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::backend::{ClientData, GlobalId, ObjectId};
use wayland_server::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
};

use super::{GuestClipboard, run_session};
use crate::agent::protocol::{Copied, Kind};
use crate::event::{
    CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, DisplayEvent, DisplaySender, InputEvent, Screen,
    display_channel,
};

const XRGB8888: u32 = 0x3432_5258;
const WAIT: Duration = Duration::from_secs(5);

struct Connected;
impl ClientData for Connected {}

/// What the client asked for.
#[derive(Default)]
struct Stand {
    /// Each toplevel made fullscreen, with the output it asked for.
    fullscreen: Vec<Option<wl_output::WlOutput>>,
    /// Commits that attached a buffer.
    frames: usize,
    /// Keep a pool's file for each buffer made from it, even after the pool goes away.
    files: HashMap<ObjectId, Arc<File>>,
    shown: Option<(wl_buffer::WlBuffer, Arc<File>)>,
    /// The toplevel index of each commit with a buffer, in order.
    paints: Vec<usize>,
    pool_size: i32,
    outputs: Vec<wl_output::WlOutput>,
    /// The last viewport source: `(x, y, width, height)`.
    source: Option<(f64, f64, f64, f64)>,
    /// The last damage of a surface, in its buffer's pixels.
    damage: Option<(i32, i32, i32, i32)>,
    /// Byte offset and width of each shared buffer, including the letterbox backdrop.
    shm_buffers: Vec<(i32, i32)>,
    buffer_width: i32,
    buffer_scale: i32,
    /// Buffers of `create` requests not answered yet, with the time each arrived.
    imports: Vec<(params::ZwpLinuxBufferParamsV1, Instant)>,
    /// How long an import takes.
    import_time: Duration,
    /// The surface of each toplevel.
    windows: Vec<wl_surface::WlSurface>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Whether the last `set_cursor` showed one.
    cursor_shown: Option<bool>,
    device: Option<device::ExtDataControlDeviceV1>,
    selection: Option<source::ExtDataControlSourceV1>,
    /// What the host's selection holds, offered as text.
    host_text: &'static [u8],
    /// The next reader of it gets no answer yet: its pipe waits in `slow_reader`.
    slow: bool,
    slow_reader: Option<OwnedFd>,
}

impl Stand {
    /// Puts `text` in the host's clipboard as Smithay does: the old source is cancelled first.
    fn copy_on_host(&mut self, dh: &DisplayHandle, text: &'static (impl AsRef<[u8]> + ?Sized)) {
        self.offer_on_host(dh, text.as_ref(), &["text/plain;charset=utf-8"]);
    }

    /// The same with `data` that is offered as each of `mimes`.
    fn offer_on_host(&mut self, dh: &DisplayHandle, data: &'static [u8], mimes: &[&str]) {
        if let Some(old) = self.selection.take() {
            old.cancelled();
        }
        self.host_text = data;
        let device = self.device.as_ref().expect("a data control device");
        let client = device.client().expect("the client");
        let offer = client
            .create_resource::<offer::ExtDataControlOfferV1, _, Self>(dh, 1, ())
            .unwrap();
        device.data_offer(&offer);
        for mime in mimes {
            offer.offer((*mime).to_owned());
        }
        device.selection(Some(&offer));
    }

    fn clear_on_host(&mut self) {
        if let Some(old) = self.selection.take() {
            old.cancelled();
        }
        let device = self.device.as_ref().expect("a data control device");
        device.selection(None);
    }

    fn press(&self, evdev_code: u32) {
        let keyboard = self.keyboard.as_ref().expect("a keyboard");
        keyboard.key(1, 0, evdev_code, wl_keyboard::KeyState::Pressed);
    }

    /// The program that owns the host's selection answers at last.
    fn answer_slow_reader(&mut self, text: &[u8]) {
        use std::io::Write;
        let _ = std::fs::File::from(self.slow_reader.take().unwrap()).write_all(text);
    }

    fn answer_imports(&mut self, dh: &DisplayHandle) {
        let due = self
            .imports
            .iter()
            .take_while(|(_, since)| since.elapsed() >= self.import_time)
            .count();
        for (params, _) in self.imports.drain(..due) {
            if let Some(client) = params.client() {
                let buffer = client
                    .create_resource::<wl_buffer::WlBuffer, _, Self>(dh, 1, ())
                    .unwrap();
                params.created(&buffer);
            }
        }
    }
}

type Order = Box<dyn FnOnce(&mut Stand, &DisplayHandle) + Send>;

/// The compositor's thread and the session under test.
struct Rig {
    orders: channel::Sender<Order>,
    display: DisplaySender,
    from_guest: mpsc::Sender<ClipboardEvent>,
    densities: watch::Sender<[u32; 2]>,
    _session: JoinHandle<Result<(), String>>,
    _stop: watch::Sender<bool>,
    input: mpsc::Receiver<InputEvent>,
}

impl Rig {
    fn start(consoles: u32) -> Self {
        Self::with_pictures(consoles, false)
    }

    /// A session whose guest takes pictures too, where `pictures`.
    fn with_pictures(consoles: u32, pictures: bool) -> Self {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (orders, inbox) = channel::channel::<Order>();
        thread::spawn(move || {
            let mut display = Display::<Stand>::new().unwrap();
            let mut dh = display.handle();
            dh.create_global::<Stand, wl_compositor::WlCompositor, _>(6, ());
            dh.create_global::<Stand, wl_shm::WlShm, _>(1, ());
            dh.create_global::<Stand, xdg_wm_base::XdgWmBase, _>(6, ());
            dh.create_global::<Stand, wl_seat::WlSeat, _>(9, ());
            dh.create_global::<Stand, dmabuf::ZwpLinuxDmabufV1, _>(3, ());
            dh.create_global::<Stand, viewporter::WpViewporter, _>(1, ());
            dh.create_global::<Stand, manager::ExtDataControlManagerV1, _>(1, ());
            dh.create_global::<Stand, wl_output::WlOutput, _>(4, ());
            dh.insert_client(theirs, Arc::new(Connected)).unwrap();
            let mut stand = Stand::default();
            loop {
                match inbox.recv_timeout(Duration::from_millis(1)) {
                    Ok(order) => order(&mut stand, &dh),
                    Err(channel::RecvTimeoutError::Timeout) => {}
                    Err(channel::RecvTimeoutError::Disconnected) => return,
                }
                let _ = display.dispatch_clients(&mut stand);
                stand.answer_imports(&dh);
                let _ = display.flush_clients();
            }
        });
        let (display, mut receiver) = display_channel();
        let (to_qemu, input) = mpsc::channel(256);
        let (from_guest, from_qemu) = mpsc::channel(16);
        let (densities, told) = watch::channel([0; 2]);
        let (_stop, stopped) = watch::channel(false);
        let _session = tokio::spawn(async move {
            let connection = wayland_client::Connection::from_socket(ours).unwrap();
            run_session(
                connection,
                consoles,
                &mut receiver,
                &to_qemu,
                Some(GuestClipboard {
                    events: from_qemu,
                    pictures,
                }),
                told,
                stopped,
            )
            .await
        });
        Self {
            orders,
            display,
            from_guest,
            densities,
            _session,
            _stop,
            input,
        }
    }

    /// Runs `order` on the compositor's thread and returns what it returns.
    async fn on_host<T: Send + 'static>(
        &self,
        order: impl FnOnce(&mut Stand, &DisplayHandle) -> T + Send + 'static,
    ) -> T {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.orders
            .send(Box::new(move |stand, dh| {
                let _ = reply.send(order(stand, dh));
            }))
            .unwrap();
        answer.await.unwrap()
    }

    async fn until(&self, what: &str, holds: impl Fn(&Stand) -> bool + Copy + Send + 'static) {
        let deadline = Instant::now() + WAIT;
        while !self.on_host(move |stand, _| holds(stand)).await {
            assert!(Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The next key press or copy on its way to QEMU, or nothing within `wait`.
    async fn next_input(&mut self, wait: Duration) -> Option<InputEvent> {
        let next = async {
            loop {
                match self.input.recv().await {
                    Some(event @ (InputEvent::Key { .. } | InputEvent::Clipboard(_))) => {
                        return Some(event);
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        };
        tokio::time::timeout(wait, next).await.ok().flatten()
    }
}

/// What the guest is told next of its screen, or nothing for longer than a density settles.
async fn next_screen(rig: &mut Rig) -> Option<Screen> {
    let next = async {
        loop {
            if let InputEvent::Resize { screen, .. } = rig.input.recv().await? {
                return Some(screen);
            }
        }
    };
    let wait = Duration::from_millis(1500);
    tokio::time::timeout(wait, next).await.ok().flatten()
}

/// The compositor says what the first output is, for a surface of 64 by 64.
async fn describe(rig: &Rig, (maker, width_mm): (&str, i32), scale: i32, refresh: i32) {
    let maker = maker.to_owned();
    rig.on_host(move |stand, _| {
        let (unknown, normal) = (wl_output::Subpixel::Unknown, wl_output::Transform::Normal);
        let (output, side) = (&stand.outputs[0], 64 * scale);
        let model = String::new();
        output.geometry(0, 0, width_mm, width_mm, unknown, maker, model, normal);
        output.mode(wl_output::Mode::Current, side, side, refresh);
        output.scale(scale);
        output.done();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_follows_the_density_and_rate_of_its_screen() {
    let mut rig = Rig::start(1);
    let mut screen = next_screen(&mut rig).await.expect("the first size");
    assert_eq!((screen.width, screen.height, screen.dpi), (64, 64, 0));

    describe(&rig, ("", 0), 1, 144_000).await;
    screen.refresh = 144_000;
    assert_eq!(next_screen(&mut rig).await, Some(screen));

    // 64 pixels on 64 millimetres are 25 to the inch: no screen, but a compositor without one.
    describe(&rig, ("", 64), 1, 144_000).await;
    assert_eq!(next_screen(&mut rig).await, None);

    describe(&rig, ("Pixelflux", 8), 1, 144_000).await;
    assert_eq!(next_screen(&mut rig).await, None);

    describe(&rig, ("", 8), 1, 144_000).await;
    screen.dpi = 203;
    assert_eq!(next_screen(&mut rig).await, Some(screen));

    describe(&rig, ("", 0), 2, 144_000).await;
    (screen.width, screen.height, screen.dpi) = (128, 128, 192);
    assert_eq!(next_screen(&mut rig).await, Some(screen));

    // What the server knows of the page goes before all of it, once it has settled: a page asks
    // for the default on its way to its own.
    rig.densities.send([96, 0]).unwrap();
    rig.densities.send([120, 0]).unwrap();
    screen.dpi = 120;
    assert_eq!(next_screen(&mut rig).await, Some(screen));
    rig.densities.send([120, 96]).unwrap();
    assert_eq!(next_screen(&mut rig).await, None);
}

fn page(console: u32) -> DisplayEvent {
    let fd: OwnedFd = tempfile::tempfile().unwrap().into();
    DisplayEvent::ScanoutDmabuf {
        console,
        fds: vec![fd],
        offsets: vec![0],
        strides: vec![256],
        x: 0,
        y: 0,
        width: 64,
        height: 64,
        backing_width: 64,
        backing_height: 64,
        fourcc: XRGB8888,
        modifier: 0,
        y0_top: false,
    }
}

fn press(evdev_code: u32) -> Option<InputEvent> {
    Some(InputEvent::Key {
        console: 0,
        evdev_code,
        pressed: true,
    })
}

fn cleared() -> Option<InputEvent> {
    Some(InputEvent::Clipboard(ClipboardEvent::Clear {
        selection: CLIPBOARD_SELECTION_CLIPBOARD,
    }))
}

fn from_host(text: &str) -> Option<InputEvent> {
    Some(InputEvent::Clipboard(copied(text)))
}

fn copied(text: &str) -> ClipboardEvent {
    ClipboardEvent::SetText {
        selection: CLIPBOARD_SELECTION_CLIPBOARD,
        text: text.to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_flipping_faster_than_imports_finish_is_still_shown() {
    let rig = Rig::start(1);
    rig.on_host(|stand, _| stand.import_time = Duration::from_millis(40))
        .await;
    for _ in 0..50 {
        rig.display.push(page(0));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let shown = rig.on_host(|stand, _| stand.frames).await;
    assert!(shown >= 10, "{shown} of 50 flips were shown");
}

/// All four files stay with the compositor while the guest draws on both screens.
/// Return the newer buffer on the second screen first, then the older one on the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_screen_resumes_only_on_its_own_release() {
    use crate::dbus::display::inline_scanout;
    use crate::event::PIXMAN_X8R8G8B8;

    let rig = Rig::start(2);
    rig.until("the primary", |s| s.fullscreen.len() == 1).await;
    rig.on_host(|_, dh| {
        dh.create_global::<Stand, wl_output::WlOutput, _>(4, ());
    })
    .await;
    rig.until("both screens", |s| s.fullscreen.len() == 2).await;
    let draw = |screen, byte| {
        let data = vec![byte; 64 * 64 * 4];
        let event = inline_scanout(screen, 64, 64, 256, PIXMAN_X8R8G8B8, data).unwrap();
        assert!(rig.display.push(event));
    };
    let mut held = Vec::new();
    for byte in 1..=4 {
        draw(u32::from(byte % 2 == 0), byte);
        rig.until("a new buffer", move |s| s.paints.len() == usize::from(byte))
            .await;
        held.push(rig.on_host(|s, _| s.shown.clone().unwrap()).await);
    }
    for byte in 5..=204 {
        draw(0, byte);
        draw(1, 255 - byte);
    }
    let barrier = |width| {
        assert!(rig.display.push(DisplayEvent::CursorDefine {
            console: 0,
            width,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            data: vec![0xff; width as usize * 4],
        }));
    };
    barrier(1);
    rig.until("the cursor after both bursts", |s| s.buffer_width == 1)
        .await;
    let check = |bytes: [u8; 4]| {
        let mut pixels = [0; 64 * 64 * 4];
        for ((_, file), byte) in held.iter().zip(bytes) {
            file.read_exact_at(&mut pixels, 0).unwrap();
            assert!(pixels.iter().all(|&b| b == byte), "expected {byte}");
        }
    };
    check([1, 2, 3, 4]);
    let release = |index: usize| {
        let buffer = held[index].0.clone();
        rig.on_host(move |_, _| buffer.release())
    };
    release(3).await;
    rig.until("the second screen", |s| s.paints.len() == 5)
        .await;
    check([1, 2, 3, 51]);
    release(0).await;
    rig.until("the first screen", |s| s.paints.len() == 6).await;
    check([204, 2, 3, 51]);
    release(1).await;
    release(2).await;
    barrier(2);
    rig.until("the cursor after the releases", |s| s.buffer_width == 2)
        .await;
    assert_eq!(
        rig.on_host(|s, _| s.paints.clone()).await,
        [0, 1, 0, 1, 1, 0]
    );
}

/// Read from the compositor's file again, including after the client has drawn more.
fn first_row(file: &File) -> [u8; 12] {
    let mut row = [0; 12];
    file.read_exact_at(&mut row, 0).unwrap();
    row
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_pictures_stay_put_until_released() {
    use crate::dbus::display::{inline_scanout, inline_update};
    use crate::event::PIXMAN_X8R8G8B8;

    let rig = Rig::start(1);
    rig.until("the primary", |s| s.fullscreen.len() == 1).await;
    let picture = |width: u32, byte| {
        let pixels = vec![byte; width as usize * 4 * 64];
        inline_scanout(0, width, 64, width * 4, PIXMAN_X8R8G8B8, pixels).unwrap()
    };
    let shown = |s: &mut Stand, _: &DisplayHandle| s.shown.clone().unwrap();
    assert!(rig.display.push(picture(64, 1)));
    rig.until("the first picture", |s| s.frames == 1).await;
    let (first, one) = rig.on_host(shown).await;
    assert!(rig.display.push(picture(64, 2)));
    rig.until("the second picture", |s| s.frames == 2).await;
    let (second, two) = rig.on_host(shown).await;
    assert_ne!(first, second);

    // Both buffers are still being read. The cursor proves the session took the changes.
    assert!(rig.display.push(picture(64, 3)));
    for (x, byte) in [(0, 4), (2, 5)] {
        let update = inline_update(0, (x, 0, 1, 1), 4, PIXMAN_X8R8G8B8, vec![byte; 4]);
        assert!(rig.display.push(update.unwrap()));
    }
    let cursor = |width: i32| DisplayEvent::CursorDefine {
        console: 0,
        width,
        height: 1,
        hot_x: 0,
        hot_y: 0,
        data: vec![0xff; width as usize * 4],
    };
    assert!(rig.display.push(cursor(1)));
    rig.until("the cursor", |s| s.buffer_width == 1).await;
    assert_eq!(first_row(&one), [1; 12]);
    assert_eq!(first_row(&two), [2; 12]);

    // Nothing more arrives from the guest. The first release must show all the changes.
    rig.on_host(move |_, _| first.release()).await;
    let expected = [4, 4, 4, 4, 3, 3, 3, 3, 5, 5, 5, 5];
    rig.until("the updated picture", move |s| {
        s.shown
            .as_ref()
            .is_some_and(|(_, f)| first_row(f) == expected)
    })
    .await;
    assert_eq!(first_row(&two), [2; 12]);
    assert_eq!(rig.on_host(|s, _| s.damage).await, Some((0, 0, 64, 64)));

    // A resize supersedes a pending update without waiting for either old buffer.
    let update = inline_update(0, (1, 0, 1, 1), 4, PIXMAN_X8R8G8B8, vec![6; 4]);
    assert!(rig.display.push(update.unwrap()));
    assert!(rig.display.push(cursor(2)));
    rig.until("the new cursor", |s| s.buffer_width == 2).await;
    assert!(rig.display.push(picture(96, 7)));
    rig.until("the new size", |s| {
        s.shown.as_ref().is_some_and(|(_, f)| {
            f.metadata().unwrap().len() == 96 * 64 * 4 && first_row(f) == [7; 12]
        })
    })
    .await;
    assert_eq!(first_row(&one), expected);
    assert_eq!(first_row(&two), [2; 12]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packed_frame_starts_at_its_byte_offset_even_between_row_boundaries() {
    let rig = Rig::start(1);
    rig.until("the primary is shown", |s| s.fullscreen.len() == 1)
        .await;
    let framebuffer = tempfile::tempfile().unwrap();
    framebuffer.set_len(4096 + 1920 * 4 * 1080).unwrap();
    let frame = crate::dbus::display::shared_scanout(
        0,
        framebuffer.into(),
        4096,
        1920,
        1080,
        1920 * 4,
        crate::event::PIXMAN_X8R8G8B8,
    );
    rig.display.push(frame.unwrap());
    rig.until("the packed frame", |s| {
        s.frames > 0 && s.shm_buffers.contains(&(4096, 1920))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compositor_that_reads_nothing_for_a_while_is_waited_for() {
    let rig = Rig::start(1);
    rig.until("the primary is shown", |s| s.fullscreen.len() == 1)
        .await;
    let framebuffer = tempfile::tempfile().unwrap();
    framebuffer.set_len(64 * 4 * 64).unwrap();
    let whole = crate::dbus::display::shared_scanout(
        0,
        framebuffer.into(),
        0,
        64,
        64,
        64 * 4,
        crate::event::PIXMAN_X8R8G8B8,
    );
    rig.display.push(whole.unwrap());
    rig.until("the first picture", |s| s.frames == 1).await;

    let (go_on, stalled) = channel::channel::<()>();
    let stall: Order = Box::new(move |_, _| {
        let _ = stalled.recv();
    });
    rig.orders.send(stall).unwrap();
    // Each a message of its own to the socket, which holds some hundreds.
    let update = |x| DisplayEvent::UpdateMap {
        console: 0,
        damage: (x, 0, 1, 1),
    };
    for _ in 0..600 {
        rig.display.push(update(0));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!rig._session.is_finished(), "the session ended");
    rig.display.push(update(63));
    go_on.send(()).unwrap();
    rig.until("the last change", |s| {
        s.damage.is_some_and(|(x, _, width, _)| x + width == 64)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_right_half_of_a_shared_framebuffer_is_shown_from_whole_rows() {
    let rig = Rig::start(1);
    rig.until("the primary is shown", |s| s.fullscreen.len() == 1)
        .await;
    let framebuffer = tempfile::tempfile().unwrap();
    framebuffer.set_len(128 * 4 * 64).unwrap();
    let right = crate::dbus::display::shared_scanout(
        0,
        framebuffer.into(),
        64 * 4,
        64,
        64,
        128 * 4,
        crate::event::PIXMAN_X8R8G8B8,
    );
    rig.display.push(right.unwrap());
    rig.until("the right half", |s| {
        s.frames > 0 && s.source == Some((64.0, 0.0, 64.0, 64.0))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cursor_of_the_other_screen_does_not_hide_this_one() {
    let rig = Rig::start(2);
    rig.on_host(|_, dh| {
        dh.create_global::<Stand, wl_output::WlOutput, _>(4, ());
    })
    .await;
    rig.until("both consoles and a pointer", |s| {
        s.windows.len() == 2 && s.pointer.is_some()
    })
    .await;
    rig.on_host(|stand, _| {
        let pointer = stand.pointer.as_ref().unwrap();
        pointer.enter(7, &stand.windows[1], 1.0, 1.0);
        pointer.frame();
    })
    .await;
    rig.until("the pointer's first cursor", |s| s.cursor_shown.is_some())
        .await;
    // The guest's pointer crossed over: shown on the second screen, then hidden on the first,
    // whose last shape QEMU sends again with that.
    for (console, visible) in [(1, true), (0, false)] {
        rig.display.push(DisplayEvent::CursorDefine {
            console,
            width: 1,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            data: vec![0xff; 4],
        });
        rig.display
            .push(DisplayEvent::CursorVisible { console, visible });
    }
    rig.until("a cursor", |s| s.cursor_shown == Some(true))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.on_host(|stand, _| stand.cursor_shown).await, Some(true));
}

/// `page`, of which the console shows the right half.
fn right_half() -> DisplayEvent {
    let mut half = page(0);
    if let DisplayEvent::ScanoutDmabuf {
        x, backing_width, ..
    } = &mut half
    {
        (*x, *backing_width) = (64, 128);
    }
    half
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_of_a_shared_buffer_redraws_the_screen_on_its_right() {
    let rig = Rig::start(1);
    rig.display.push(right_half());
    rig.until("the first picture", |s| s.frames == 1).await;
    // The guest drew on this screen alone, and names the place in the buffer.
    rig.display.push(DisplayEvent::UpdateDmabuf {
        console: 0,
        damage: (96, 8, 16, 16),
    });
    rig.until("the change", |s| s.frames == 2).await;
    let damage = rig.on_host(|s, _| s.damage).await;
    assert_eq!(damage, Some((64, 0, 64, 64)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_buffer_stored_bottom_up_is_redrawn_whole() {
    let rig = Rig::start(1);
    let mut inverted = page(0);
    if let DisplayEvent::ScanoutDmabuf { y0_top, .. } = &mut inverted {
        *y0_top = true;
    }
    rig.display.push(inverted);
    rig.until("the first picture", |s| s.frames == 1).await;
    rig.display.push(DisplayEvent::UpdateDmabuf {
        console: 0,
        damage: (0, 0, 64, 8),
    });
    rig.until("the change", |s| s.frames == 2).await;
    let damage = rig.on_host(|s, _| s.damage).await;
    assert_eq!(damage, Some((0, 0, 64, 64)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_part_of_a_buffer_stored_bottom_up_is_redrawn_where_it_lies() {
    let rig = Rig::start(1);
    let mut top = page(0);
    if let DisplayEvent::ScanoutDmabuf {
        y0_top,
        backing_height,
        ..
    } = &mut top
    {
        (*y0_top, *backing_height) = (true, 128);
    }
    rig.display.push(top);
    rig.until("the first picture", |s| s.frames == 1).await;
    rig.display.push(DisplayEvent::UpdateDmabuf {
        console: 0,
        damage: (0, 0, 64, 8),
    });
    rig.until("the change", |s| s.frames == 2).await;
    // The first row of the picture is the last one in memory.
    let damage = rig.on_host(|s, _| s.damage).await;
    assert_eq!(damage, Some((0, 64, 64, 64)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cropped_framebuffer_stays_inside_its_buffer_on_a_scaled_output() {
    let rig = Rig::start(1);
    rig.until("the primary is shown", |s| s.fullscreen.len() == 1)
        .await;
    rig.on_host(|stand, _| {
        stand.outputs[0].scale(2);
        stand.outputs[0].done();
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let framebuffer = tempfile::tempfile().unwrap();
    framebuffer.set_len(256 * 4 * 128).unwrap();
    let right = crate::dbus::display::shared_scanout(
        0,
        framebuffer.into(),
        128 * 4,
        128,
        128,
        256 * 4,
        crate::event::PIXMAN_X8R8G8B8,
    );
    rig.display.push(right.unwrap());
    rig.until("the right half", |s| s.frames > 0 && s.source.is_some())
        .await;
    let (right_edge, buffer) = rig
        .on_host(|stand, _| {
            let (x, _, width, _) = stand.source.unwrap();
            let scale = f64::from(stand.buffer_scale.max(1));
            (x + width, f64::from(stand.buffer_width) / scale)
        })
        .await;
    // Past it, `wp_viewport.out_of_buffer` ends the client.
    assert!(right_edge <= buffer, "{right_edge} of {buffer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_display_that_left_comes_back() {
    let rig = Rig::start(2);
    let plug = |_: &mut Stand, dh: &DisplayHandle| -> GlobalId {
        dh.create_global::<Stand, wl_output::WlOutput, _>(4, ())
    };
    rig.until("the primary is shown", |s| s.fullscreen.len() == 1)
        .await;
    let second = rig.on_host(plug).await;
    rig.until("the second console is shown", |s| s.fullscreen.len() == 2)
        .await;
    let framebuffer = tempfile::tempfile().unwrap();
    framebuffer.set_len(64 * 4 * 64).unwrap();
    rig.display.push(DisplayEvent::ScanoutMap {
        console: 1,
        fd: framebuffer.into(),
        backing_id: (0, 1),
        offset: 0,
        width: 64,
        height: 64,
        stride: 64 * 4,
        format: crate::event::PIXMAN_X8R8G8B8,
        damage: None,
    });
    rig.until("its picture", |s| s.frames == 1).await;
    rig.on_host(move |_, dh| dh.remove_global::<Stand>(second))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    rig.on_host(plug).await;
    rig.until("the second console is shown again", |s| {
        s.fullscreen.len() == 3
    })
    .await;
    // The guest saw nothing of it and announces nothing.
    rig.until("its picture again", |s| s.frames == 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_can_copy_again_what_the_guest_copied_before() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;
    rig.from_guest.send(copied("A")).await.unwrap();
    rig.until("the guest's selection", |s| s.selection.is_some())
        .await;
    for text in ["B", "A"] {
        rig.on_host(move |stand, dh| stand.copy_on_host(dh, text))
            .await;
        assert_eq!(rig.next_input(WAIT).await, from_host(text));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_answer_does_not_replace_what_was_copied_after_it() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;
    rig.on_host(|stand, dh| {
        stand.slow = true;
        stand.copy_on_host(dh, "old");
    })
    .await;
    rig.until("the reader", |s| s.slow_reader.is_some()).await;
    rig.on_host(|stand, dh| stand.copy_on_host(dh, "new")).await;
    assert_eq!(rig.next_input(WAIT).await, from_host("new"));
    rig.on_host(|stand, _| stand.answer_slow_reader(b"old"))
        .await;
    assert_eq!(rig.next_input(Duration::from_millis(200)).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_pressed_after_a_copy_follows_its_text() {
    let mut rig = Rig::start(1);
    rig.until("a clipboard and a keyboard", |s| {
        s.device.is_some() && s.keyboard.is_some()
    })
    .await;
    rig.on_host(|stand, dh| {
        stand.press(29);
        stand.slow = true;
        stand.copy_on_host(dh, "new");
        stand.press(47);
    })
    .await;
    assert_eq!(rig.next_input(WAIT).await, press(29));
    rig.until("the reader", |s| s.slow_reader.is_some()).await;
    rig.on_host(|stand, _| stand.answer_slow_reader(b"new"))
        .await;
    assert_eq!(rig.next_input(WAIT).await, from_host("new"));
    assert_eq!(rig.next_input(WAIT).await, press(47));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_is_never_answered_does_not_keep_the_keys() {
    let mut rig = Rig::start(1);
    rig.until("a clipboard and a keyboard", |s| {
        s.device.is_some() && s.keyboard.is_some()
    })
    .await;
    rig.on_host(|stand, dh| {
        stand.slow = true;
        stand.copy_on_host(dh, "late");
        stand.press(47);
    })
    .await;
    assert_eq!(rig.next_input(WAIT).await, press(47));
    rig.on_host(|stand, _| stand.answer_slow_reader(b"late"))
        .await;
    assert_eq!(rig.next_input(WAIT).await, from_host("late"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cleared_or_unreadable_clipboard_clears_the_guests() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;
    rig.on_host(|stand, dh| {
        stand.clear_on_host();
        stand.copy_on_host(dh, "swapped");
    })
    .await;
    assert_eq!(rig.next_input(WAIT).await, cleared());
    assert_eq!(rig.next_input(WAIT).await, from_host("swapped"));
    rig.on_host(|stand, dh| stand.copy_on_host(dh, &[0xFF, 0xFE]))
        .await;
    assert_eq!(rig.next_input(WAIT).await, cleared());
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

fn picture(kind: Kind, data: &'static [u8]) -> ClipboardEvent {
    ClipboardEvent::SetPicture {
        selection: CLIPBOARD_SELECTION_CLIPBOARD,
        picture: Copied {
            kind,
            data: data.into(),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_reaches_a_guest_that_takes_them_and_clears_one_that_does_not() {
    for (pictures, mimes, expected) in [
        (true, &["image/jpeg", "image/png"][..], Some(Kind::Png)),
        // The bytes are no JPEG.
        (true, &["image/jpeg"], None),
        (true, &["image/webp"], None),
        (false, &["image/png"], None),
    ] {
        let mut rig = Rig::with_pictures(1, pictures);
        rig.until("a data control device", |s| s.device.is_some())
            .await;
        rig.on_host(move |stand, dh| stand.offer_on_host(dh, PNG, mimes))
            .await;
        let expected = expected.map_or_else(cleared, |kind| {
            Some(InputEvent::Clipboard(picture(kind, PNG)))
        });
        assert_eq!(rig.next_input(WAIT).await, expected, "{mimes:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_of_the_guests_is_read_whole_and_as_what_it_is() {
    let rig = Rig::with_pictures(1, true);
    rig.until("a data control device", |s| s.device.is_some())
        .await;
    rig.from_guest.send(picture(Kind::Png, PNG)).await.unwrap();
    rig.until("the guest's selection", |s| s.selection.is_some())
        .await;
    for (mime, expected) in [("image/png", PNG), ("text/plain", b"")] {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        rig.on_host(move |stand, _| {
            let source = stand.selection.as_ref().unwrap();
            source.send(mime.to_owned(), writer.as_fd());
        })
        .await;
        let read = tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut std::fs::File::from(reader), &mut data).unwrap();
            data
        });
        assert_eq!(read.await.unwrap(), expected, "{mime}");
    }
}

#[test]
fn a_client_that_never_reads_the_clipboard_does_not_hold_up_the_exit() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let reader = runtime.block_on(async {
        let rig = Rig::start(1);
        rig.until("a data control device", |s| s.device.is_some())
            .await;
        // More than a pipe holds.
        rig.from_guest
            .send(copied(&"x".repeat(200_000)))
            .await
            .unwrap();
        rig.until("the guest's selection", |s| s.selection.is_some())
            .await;
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        rig.on_host(move |stand, _| {
            let source = stand.selection.as_ref().unwrap();
            source.send("text/plain;charset=utf-8".to_owned(), writer.as_fd());
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        reader
    });
    let (exited, wait) = channel::channel();
    thread::spawn(move || {
        drop(runtime);
        let _ = exited.send(());
    });
    assert!(
        wait.recv_timeout(WAIT).is_ok(),
        "the runtime waits for the pipe"
    );
    drop(reader);
}

macro_rules! ignore_requests {
    ($($interface:ty),* $(,)?) => {$(
        impl Dispatch<$interface, ()> for Stand {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$interface,
                _: <$interface as Resource>::Request,
                (): &(),
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
            }
        }
    )*};
}

macro_rules! plain_globals {
    ($($interface:ty),* $(,)?) => {$(
        impl GlobalDispatch<$interface, ()> for Stand {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$interface>,
                (): &(),
                init: &mut DataInit<'_, Self>,
            ) {
                init.init(resource, ());
            }
        }
    )*};
}

ignore_requests!(
    wl_keyboard::WlKeyboard,
    wl_output::WlOutput,
    wl_region::WlRegion,
);
plain_globals!(
    wl_compositor::WlCompositor,
    wl_shm::WlShm,
    xdg_wm_base::XdgWmBase,
    dmabuf::ZwpLinuxDmabufV1,
    manager::ExtDataControlManagerV1,
    viewporter::WpViewporter,
);

impl GlobalDispatch<wl_output::WlOutput, ()> for Stand {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_output::WlOutput>,
        (): &(),
        init: &mut DataInit<'_, Self>,
    ) {
        state.outputs.push(init.init(resource, ()));
    }
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for Stand {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_seat::WlSeat>,
        (): &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let seat = init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
    }
}

/// A request handler naming only what it uses.
macro_rules! requests {
    ($interface:ty, |$state:ident, $resource:ident, $request:ident, $init:ident| $body:expr) => {
        impl Dispatch<$interface, ()> for Stand {
            fn request(
                $state: &mut Self,
                _: &Client,
                $resource: &$interface,
                $request: <$interface as Resource>::Request,
                (): &(),
                _: &DisplayHandle,
                $init: &mut DataInit<'_, Self>,
            ) {
                $body
            }
        }
    };
}

requests!(wl_compositor::WlCompositor, |_state, _it, request, init| {
    match request {
        wl_compositor::Request::CreateSurface { id } => {
            init.init(id, std::sync::Mutex::new(None));
        }
        wl_compositor::Request::CreateRegion { id } => {
            init.init(id, ());
        }
        _ => {}
    }
});

/// The buffer attached on each surface becomes visible only at commit.
type Attached = std::sync::Mutex<Option<wl_buffer::WlBuffer>>;
impl Dispatch<wl_surface::WlSurface, Attached> for Stand {
    fn request(
        state: &mut Self,
        _: &Client,
        surface: &wl_surface::WlSurface,
        request: wl_surface::Request,
        attached: &Attached,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                *attached.lock().unwrap() = buffer;
            }
            wl_surface::Request::Commit => {
                let Some(b) = attached.lock().unwrap().take() else {
                    return;
                };
                state.frames += 1;
                if let Some(window) = state.windows.iter().position(|w| w == surface) {
                    state.paints.push(window);
                    state.shown = state.files.get(&b.id()).map(|file| (b, Arc::clone(file)));
                }
            }
            wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => state.damage = Some((x, y, width, height)),
            wl_surface::Request::SetBufferScale { scale } => state.buffer_scale = scale,
            _ => {}
        }
    }
}

requests!(wl_seat::WlSeat, |state, _it, request, init| {
    match request {
        wl_seat::Request::GetPointer { id } => state.pointer = Some(init.init(id, ())),
        wl_seat::Request::GetKeyboard { id } => state.keyboard = Some(init.init(id, ())),
        _ => {}
    }
});
requests!(wl_pointer::WlPointer, |state, _it, request, _init| {
    if let wl_pointer::Request::SetCursor { surface, .. } = request {
        state.cursor_shown = Some(surface.is_some());
    }
});
requests!(wl_shm::WlShm, |state, _it, request, init| {
    if let wl_shm::Request::CreatePool { id, size, fd } = request {
        state.pool_size = size;
        state
            .files
            .insert(init.init(id, ()).id(), Arc::new(fd.into()));
    }
});
requests!(wl_shm_pool::WlShmPool, |state, it, request, init| {
    if let wl_shm_pool::Request::CreateBuffer {
        id,
        offset,
        width,
        height,
        stride,
        ..
    } = request
    {
        state.shm_buffers.push((offset, width));
        state.buffer_width = width;
        // Smithay's own check, which ends the client.
        if offset > state.pool_size - stride * height {
            it.post_error(wl_shm::Error::InvalidStride, "offset is too large");
        }
        let file = Arc::clone(&state.files[&it.id()]);
        state.files.insert(init.init(id, ()).id(), file);
    } else if let wl_shm_pool::Request::Destroy = request {
        state.files.remove(&it.id());
    }
});
requests!(wl_buffer::WlBuffer, |state, it, request, _init| {
    if let wl_buffer::Request::Destroy = request {
        state.files.remove(&it.id());
    }
});
requests!(viewporter::WpViewporter, |_state, _it, request, init| {
    if let viewporter::Request::GetViewport { id, .. } = request {
        init.init(id, ());
    }
});
requests!(viewport::WpViewport, |state, _it, request, _init| {
    if let viewport::Request::SetSource {
        x,
        y,
        width,
        height,
    } = request
    {
        state.source = Some((x, y, width, height));
    }
});
requests!(xdg_wm_base::XdgWmBase, |state, _it, request, init| {
    if let xdg_wm_base::Request::GetXdgSurface { id, surface } = request {
        state.windows.push(surface);
        init.init(id, ());
    }
});
requests!(xdg_surface::XdgSurface, |_state, it, request, init| {
    if let xdg_surface::Request::GetToplevel { id } = request {
        let toplevel = init.init(id, it.id());
        toplevel.configure(64, 64, Vec::new());
        it.configure(1);
    }
});

impl Dispatch<xdg_toplevel::XdgToplevel, ObjectId> for Stand {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &xdg_toplevel::XdgToplevel,
        request: xdg_toplevel::Request,
        _: &ObjectId,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let xdg_toplevel::Request::SetFullscreen { output } = request {
            state.fullscreen.push(output);
        }
    }
}

requests!(dmabuf::ZwpLinuxDmabufV1, |_state, _it, request, init| {
    if let dmabuf::Request::CreateParams { params_id } = request {
        init.init(params_id, ());
    }
});
requests!(
    params::ZwpLinuxBufferParamsV1,
    |state, it, request, _init| {
        if let params::Request::Create { .. } = request {
            state.imports.push((it.clone(), Instant::now()));
        }
    }
);
requests!(
    manager::ExtDataControlManagerV1,
    |state, _it, request, init| match request {
        manager::Request::CreateDataSource { id } => {
            init.init(id, ());
        }
        manager::Request::GetDataDevice { id, .. } => state.device = Some(init.init(id, ())),
        _ => {}
    }
);
requests!(
    device::ExtDataControlDeviceV1,
    |state, _it, request, _init| {
        if let device::Request::SetSelection { source } = request {
            state.selection = source;
        }
    }
);
requests!(
    offer::ExtDataControlOfferV1,
    |state, _it, request, _init| {
        if let offer::Request::Receive { fd, .. } = request {
            use std::io::Write;
            if std::mem::take(&mut state.slow) {
                state.slow_reader = Some(fd);
                return;
            }
            let _ = std::fs::File::from(fd).write_all(state.host_text);
        }
    }
);
ignore_requests!(source::ExtDataControlSourceV1);
