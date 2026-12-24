// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session against a stand-in compositor on its own thread, which answers when and as a
//! test tells it to.

use std::os::fd::{AsFd, OwnedFd};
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
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_region, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
};

use super::run_session;
use crate::event::{
    CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, ClipboardSyncGate, DisplayEvent, DisplaySender,
    InputEvent, display_channel,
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
    pool_size: i32,
    outputs: Vec<wl_output::WlOutput>,
    /// The last viewport source: `(x, y, width, height)`.
    source: Option<(f64, f64, f64, f64)>,
    buffer_width: i32,
    buffer_scale: i32,
    /// Buffers of `create` requests not answered yet, with the time each arrived.
    imports: Vec<(params::ZwpLinuxBufferParamsV1, Instant)>,
    /// How long an import takes.
    import_time: Duration,
    device: Option<device::ExtDataControlDeviceV1>,
    selection: Option<source::ExtDataControlSourceV1>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// The bytes the host's selection holds.
    host_bytes: &'static [u8],
    /// The next reader of it gets no answer yet: its pipe waits in `slow_reader`.
    slow: bool,
    slow_reader: Option<OwnedFd>,
}

impl Stand {
    /// Puts `text` in the host's clipboard as Smithay does: the old source is cancelled first.
    fn copy_on_host(&mut self, dh: &DisplayHandle, text: &'static str) {
        self.copy_bytes_on_host(dh, text.as_bytes());
    }

    fn copy_bytes_on_host(&mut self, dh: &DisplayHandle, bytes: &'static [u8]) {
        if let Some(old) = self.selection.take() {
            old.cancelled();
        }
        self.host_bytes = bytes;
        let device = self.device.as_ref().expect("a data control device");
        let client = device.client().expect("the client");
        let offer = client
            .create_resource::<offer::ExtDataControlOfferV1, _, Self>(dh, 1, ())
            .unwrap();
        device.data_offer(&offer);
        offer.offer("text/plain;charset=utf-8".to_owned());
        device.selection(Some(&offer));
    }

    fn clear_on_host(&mut self) {
        if let Some(old) = self.selection.take() {
            old.cancelled();
        }
        let device = self.device.as_ref().expect("a data control device");
        device.selection(None);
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
    from_host: mpsc::Receiver<ClipboardEvent>,
    from_guest: mpsc::Sender<ClipboardEvent>,
    clipboard_sync: Arc<ClipboardSyncGate>,
    _session: JoinHandle<Result<(), String>>,
    _stop: watch::Sender<bool>,
    input: mpsc::Receiver<InputEvent>,
}

impl Rig {
    fn start(consoles: u32) -> Self {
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
        let (input_tx, input) = mpsc::channel(256);
        let (to_qemu, from_host) = mpsc::channel(16);
        let (from_guest, from_qemu) = mpsc::channel(16);
        let clipboard_sync = Arc::new(ClipboardSyncGate::new());
        let (_stop, stopped) = watch::channel(false);
        let _session = tokio::spawn({
            let clipboard_sync = Arc::clone(&clipboard_sync);
            async move {
                let connection = wayland_client::Connection::from_socket(ours).unwrap();
                run_session(
                    connection,
                    consoles,
                    &mut receiver,
                    &input_tx,
                    Some(to_qemu),
                    Some(from_qemu),
                    Some(clipboard_sync),
                    stopped,
                )
                .await
            }
        });
        Self {
            orders,
            display,
            from_host,
            from_guest,
            clipboard_sync,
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

    async fn next_from_host(&mut self) -> Option<ClipboardEvent> {
        tokio::time::timeout(WAIT, self.from_host.recv())
            .await
            .ok()
            .flatten()
    }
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
        assert_eq!(rig.next_from_host().await, Some(copied(text)));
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
    assert_eq!(rig.next_from_host().await, Some(copied("new")));
    rig.on_host(|stand, _| {
        use std::io::Write;
        let _ = std::fs::File::from(stand.slow_reader.take().unwrap()).write_all(b"old");
    })
    .await;
    let late = tokio::time::timeout(Duration::from_millis(200), rig.from_host.recv()).await;
    assert!(late.is_err(), "{late:?} came after it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_selection_none_is_debounced_during_swap_and_flushes_when_genuinely_cleared() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;

    // A Selection(None) followed immediately by a replacement Selection(Some) in the same
    // compositor swap must not forward a spurious Clear to QEMU.
    rig.on_host(|stand, dh| {
        stand.clear_on_host();
        stand.copy_on_host(dh, "swapped");
    })
    .await;
    assert_eq!(rig.next_from_host().await, Some(copied("swapped")));
    rig.clipboard_sync.note_grab_flushed();

    // A genuine Selection(None) with no replacement flushes Clear once the 50 ms debounce elapses.
    rig.on_host(|stand, _| stand.clear_on_host()).await;
    assert_eq!(
        rig.next_from_host().await,
        Some(ClipboardEvent::Clear {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_clear_flushes_if_replacement_selection_read_fails() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;

    // Selection(None) followed by a replacement selection whose pipe yields invalid UTF-8 must
    // still flush the deferred Clear instead of silently dropping it.
    rig.on_host(|stand, dh| {
        stand.clear_on_host();
        stand.copy_bytes_on_host(dh, &[0xFF, 0xFE]);
    })
    .await;
    assert_eq!(
        rig.next_from_host().await,
        Some(ClipboardEvent::Clear {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paste_shortcuts_gate_via_keyboard_dispatch_including_dvorak_modifiers_and_shift_insert() {
    use std::io::Write;

    let mut rig = Rig::start(1);
    rig.until("a data control device and keyboard", |s| {
        s.device.is_some() && s.keyboard.is_some()
    })
    .await;

    // Deliver a Dvorak XKB keymap where `v` sits on evdev code 52 (`<AB09> = 60`), plus a
    // `Modifiers` event reporting Ctrl already depressed across focus enter.
    let dvorak = b"xkb_keymap {\n  xkb_keycodes \"dvorak\" {\n    <AB04> = 55;\n    <AB09> = 60;\n  };\n  xkb_symbols \"dvorak\" {\n    key <AB04> { [ k, K ] };\n    key <AB09> { [ v, V ] };\n  };\n};\0";
    let mut tmp = tempfile::tempfile().unwrap();
    tmp.write_all(dvorak).unwrap();
    let km_len = u32::try_from(dvorak.len()).unwrap();
    rig.on_host(move |stand, _| {
        let kbd = stand.keyboard.as_ref().unwrap();
        kbd.keymap(wl_keyboard::KeymapFormat::XkbV1, tmp.as_fd(), km_len);
        kbd.modifiers(1, 1 << 2, 0, 0, 0);
    })
    .await;

    // Start a slow host clipboard read so `clipboard_sync` is busy, then press Dvorak `v` (52).
    rig.on_host(|stand, dh| {
        stand.slow = true;
        stand.copy_on_host(dh, "fresh-dvorak");
    })
    .await;
    rig.until("the reader", |s| s.slow_reader.is_some()).await;
    assert!(rig.clipboard_sync.is_busy());

    rig.on_host(|stand, _| {
        let kbd = stand.keyboard.as_ref().unwrap();
        kbd.key(2, 10, 52, wl_keyboard::KeyState::Pressed);
        kbd.key(3, 11, 52, wl_keyboard::KeyState::Released);
    })
    .await;

    // Drain any initial Resize events; the Dvorak V key must NOT arrive while Grab is in flight.
    let leaked = tokio::time::timeout(Duration::from_millis(25), async {
        loop {
            match rig.input.recv().await {
                Some(ev @ InputEvent::Key { evdev_code: 52, .. }) => return Some(ev),
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await;
    assert!(
        leaked.is_err(),
        "Dvorak Ctrl+V bypassed paste gate while clipboard read was in flight: {leaked:?}"
    );

    // Finish the clipboard pipe read and simulate QEMU Grab completion: both V events must flush
    // immediately in FIFO order via `wait_clipboard_sync`.
    rig.on_host(|stand, _| {
        let _ = std::fs::File::from(stand.slow_reader.take().unwrap()).write_all(b"fresh-dvorak");
    })
    .await;
    assert_eq!(rig.next_from_host().await, Some(copied("fresh-dvorak")));
    rig.clipboard_sync.note_grab_flushed();

    let first = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(ev @ InputEvent::Key { .. }) = rig.input.recv().await {
                return ev;
            }
        }
    })
    .await
    .expect("Dvorak V press did not release after grab flush");
    let second = tokio::time::timeout(WAIT, rig.input.recv())
        .await
        .expect("Dvorak V release did not follow press")
        .unwrap();
    assert_eq!(
        first,
        InputEvent::Key {
            console: 0,
            evdev_code: 52,
            pressed: true,
        }
    );
    assert_eq!(
        second,
        InputEvent::Key {
            console: 0,
            evdev_code: 52,
            pressed: false,
        }
    );

    // Also verify Shift+Insert (evdev 110) arms the paste gate via `Modifiers` Shift bit.
    rig.on_host(|stand, dh| {
        let kbd = stand.keyboard.as_ref().unwrap();
        kbd.modifiers(4, 1 << 0, 0, 0, 0);
        stand.slow = true;
        stand.copy_on_host(dh, "fresh-insert");
    })
    .await;
    rig.until("the insert reader", |s| s.slow_reader.is_some())
        .await;
    rig.on_host(|stand, _| {
        let kbd = stand.keyboard.as_ref().unwrap();
        kbd.key(5, 12, 110, wl_keyboard::KeyState::Pressed);
    })
    .await;
    let leaked_ins = tokio::time::timeout(Duration::from_millis(25), rig.input.recv()).await;
    assert!(
        leaked_ins.is_err(),
        "Shift+Insert bypassed paste gate: {leaked_ins:?}"
    );
    rig.on_host(|stand, _| {
        let _ = std::fs::File::from(stand.slow_reader.take().unwrap()).write_all(b"fresh-insert");
    })
    .await;
    assert_eq!(rig.next_from_host().await, Some(copied("fresh-insert")));
    rig.clipboard_sync.note_grab_flushed();
    let ins_ev = tokio::time::timeout(WAIT, rig.input.recv())
        .await
        .expect("Shift+Insert did not release after grab flush")
        .unwrap();
    assert_eq!(
        ins_ev,
        InputEvent::Key {
            console: 0,
            evdev_code: 110,
            pressed: true,
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_sync_gate_tracks_read_through_qemu_grab_flush() {
    let mut rig = Rig::start(1);
    rig.until("a data control device", |s| s.device.is_some())
        .await;
    assert!(!rig.clipboard_sync.is_busy());

    rig.on_host(|stand, dh| {
        stand.slow = true;
        stand.copy_on_host(dh, "fresh");
    })
    .await;
    rig.until("the reader", |s| s.slow_reader.is_some()).await;
    assert!(rig.clipboard_sync.is_busy());

    rig.on_host(|stand, _| {
        use std::io::Write;
        let _ = std::fs::File::from(stand.slow_reader.take().unwrap()).write_all(b"fresh");
    })
    .await;
    assert_eq!(rig.next_from_host().await, Some(copied("fresh")));
    // Still busy until QEMU Grab completes and notifies the gate.
    assert!(rig.clipboard_sync.is_busy());

    rig.clipboard_sync.note_grab_flushed();
    assert!(!rig.clipboard_sync.is_busy());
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
    wl_buffer::WlBuffer,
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

impl GlobalDispatch<wl_seat::WlSeat, ()> for Stand {
    fn bind(
        _state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_seat::WlSeat>,
        (): &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let seat = init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Keyboard);
    }
}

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

requests!(wl_seat::WlSeat, |state, _it, request, init| {
    if let wl_seat::Request::GetKeyboard { id } = request {
        state.keyboard = Some(init.init(id, ()));
    }
});

requests!(wl_compositor::WlCompositor, |_state, _it, request, init| {
    match request {
        wl_compositor::Request::CreateSurface { id } => {
            init.init(id, std::sync::atomic::AtomicBool::new(false));
        }
        wl_compositor::Request::CreateRegion { id } => {
            init.init(id, ());
        }
        _ => {}
    }
});

/// The user data says whether the pending state attaches a buffer.
impl Dispatch<wl_surface::WlSurface, std::sync::atomic::AtomicBool> for Stand {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_surface::WlSurface,
        request: wl_surface::Request,
        attached: &std::sync::atomic::AtomicBool,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                attached.store(buffer.is_some(), Relaxed);
            }
            wl_surface::Request::SetBufferScale { scale } => state.buffer_scale = scale,
            wl_surface::Request::Commit if attached.swap(false, Relaxed) => state.frames += 1,
            _ => {}
        }
    }
}

requests!(wl_shm::WlShm, |state, _it, request, init| {
    if let wl_shm::Request::CreatePool { id, size, .. } = request {
        state.pool_size = size;
        init.init(id, ());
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
        state.buffer_width = width;
        // Smithay's own check, which ends the client.
        if offset > state.pool_size - stride * height {
            it.post_error(wl_shm::Error::InvalidStride, "offset is too large");
        }
        init.init(id, ());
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
requests!(xdg_wm_base::XdgWmBase, |_state, _it, request, init| {
    if let xdg_wm_base::Request::GetXdgSurface { id, .. } = request {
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
            let _ = std::fs::File::from(fd).write_all(state.host_bytes);
        }
    }
);
ignore_requests!(source::ExtDataControlSourceV1);
