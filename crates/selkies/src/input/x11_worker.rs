/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The dedicated thread every blocking X request of the input handler runs on.
//!
//! The thread owns the connection and the XTEST keyboard built on it; the handler hands it jobs
//! over a channel and awaits a reply only where it needs one (a resolve that may fail, a pointer
//! read, a cursor fetch), so the runtime never blocks on the display server. Jobs run in order,
//! which is what keeps a group lock, the key it serves, and a bind's settle in sequence. Between
//! jobs the thread restores a lingering group lock when its linger elapses, and gives a pen's state
//! again where the system would forget it. A second thread blocks on the connection's event stream
//! and feeds every keymap change back as a job, so the overlay and the keymap cache stay coherent
//! with zero wakeups while nothing happens.
//!
//! A reply the server does not give within `X_REPLY_TIMEOUT` is the handler's cue to abandon
//! this connection and open another (`Dispatcher::reconnect_x`): a server hung under another
//! client's grab, the condition the reconnect exists to survive, would otherwise hold input for
//! the whole outage. Shutting the socket down wakes both threads with an error, and they end,
//! giving up the X client slot, since a dropped connection held by a blocked thread would keep
//! it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use log::debug;
use tokio::sync::{oneshot, watch};

use super::touch::{Fingers, TouchPanel, TouchSample};
use super::x11_keyboard::XTestKeyboard;
use super::x11_link::{KernelPenState, LinkEvent, XLink};
use super::x11_pen::{self, KernelPen, XPen};

/// X reply wait on the input connection. Generous: no healthy round trip comes near it, so it
/// fires only on an unresponsive server (bounded stall and reconnect).
pub const X_REPLY_TIMEOUT: Duration = Duration::from_secs(20);

/// How often, and how many times, the server is asked whether it took the uinput tablet: udev and
/// the server's hotplug take a fraction of a second.
const KERNEL_PEN_POLL: Duration = Duration::from_millis(100);
const KERNEL_PEN_POLLS: u32 = 30;

/// The state the X thread owns: the keyboard shim over the shared connection, the pen in range of
/// the server's tablet, and the fingers on its touchscreen.
pub struct XState {
    pub keyboard: XTestKeyboard<Arc<dyn XLink>>,
    pub pen: XPen,
    pub touch: Fingers,
}

impl XState {
    /// The connection, for pointer, cursor, and query jobs.
    pub fn link(&self) -> &Arc<dyn XLink> {
        self.keyboard.link()
    }

    /// Report a pen's sample on the server's tablet.
    pub fn pen_sample(&mut self, sample: &pixelflux::PenSample) {
        self.pen.sample(&**self.keyboard.link(), sample);
    }

    /// Put a page's fingers on the touchscreen as `sample` says they are.
    pub fn touch_sample(&mut self, sample: &TouchSample) {
        let link = &**self.keyboard.link();
        self.touch.sample(link, sample, Instant::now());
    }

    /// Take the fingers of `page`, or of every page, off the touchscreen.
    pub fn cancel_touch(&mut self, page: Option<u64>) {
        let link = &**self.keyboard.link();
        self.touch.cancel(link, page, Instant::now());
    }
}

/// One unit of work for the X thread.
type Job = Box<dyn FnOnce(&mut XState) + Send>;

/// The handle the handler keeps to its X thread.
#[derive(Clone)]
pub struct XWorker {
    tx: mpsc::Sender<Job>,
    link: Arc<dyn XLink>,
    /// The server reads the uinput tablet the pen is on.
    kernel_pen: Arc<AtomicBool>,
    /// The host takes fingers as contacts.
    touch: Arc<AtomicBool>,
    /// Told of input devices the server switched on; gone with the connection.
    devices_on: watch::Receiver<()>,
}

/// A shared connection is the connection: the X thread, the event thread, and the handle hold one.
impl<T: XLink + ?Sized> XLink for Arc<T> {
    fn keycode_range(&self) -> (u8, u8) {
        (**self).keycode_range()
    }
    fn keysym_to_keycode(&self, keysym: u32) -> u8 {
        (**self).keysym_to_keycode(keysym)
    }
    fn keycode_to_keysym(&self, keycode: u8, level: usize) -> u32 {
        (**self).keycode_to_keysym(keycode, level)
    }
    fn keyboard_mapping(&self, first: u8, count: u8) -> Result<Vec<Vec<u32>>, String> {
        (**self).keyboard_mapping(first, count)
    }
    fn modifier_mapping(&self) -> Result<Vec<u8>, String> {
        (**self).modifier_mapping()
    }
    fn change_keyboard_mapping(&self, first: u8, rows: &[Vec<u32>]) -> Result<(), String> {
        (**self).change_keyboard_mapping(first, rows)
    }
    fn refresh_keyboard_mapping(&self, first: u8, count: u8) -> Result<(), String> {
        (**self).refresh_keyboard_mapping(first, count)
    }
    fn fake_key(&self, keycode: u8, down: bool) {
        (**self).fake_key(keycode, down)
    }
    fn fake_motion(&self, x: i16, y: i16, relative: bool) {
        (**self).fake_motion(x, y, relative)
    }
    fn fake_button(&self, button: u8, down: bool) {
        (**self).fake_button(button, down)
    }
    fn holds_signs(&self) -> bool {
        (**self).holds_signs()
    }
    fn turns_wheel_in_fractions(&self) -> bool {
        (**self).turns_wheel_in_fractions()
    }
    fn turn_wheel(&self, horizontal: bool, delta: i32) {
        (**self).turn_wheel(horizontal, delta)
    }
    fn pointer_only(&self) -> bool {
        (**self).pointer_only()
    }
    fn has_pen(&self) -> bool {
        (**self).has_pen()
    }
    fn root_size(&self) -> Option<(u16, u16)> {
        (**self).root_size()
    }
    fn fake_pen(
        &self,
        eraser: bool,
        event: super::x11_pen::PenEvent,
        axes: super::x11_pen::PenAxes,
    ) {
        (**self).fake_pen(eraser, event, axes)
    }
    fn is_xvfb(&self) -> bool {
        (**self).is_xvfb()
    }
    fn kernel_pen(&self) -> super::x11_link::KernelPenState {
        (**self).kernel_pen()
    }
    fn kernel_pen_screen(&self) -> Option<(u16, u16)> {
        (**self).kernel_pen_screen()
    }
    fn watch_devices(&self) {
        (**self).watch_devices()
    }
    fn span_kernel_pen(&self) {
        (**self).span_kernel_pen()
    }
    fn flush(&self) {
        (**self).flush()
    }
    fn sync(&self) -> Result<(), String> {
        (**self).sync()
    }
    fn shifts_bound_capitals(&self) -> bool {
        (**self).shifts_bound_capitals()
    }
    fn has_xkb(&self) -> bool {
        (**self).has_xkb()
    }
    fn xkb_placement(
        &self,
    ) -> Result<std::collections::HashMap<u32, super::x11_link::XkbPlacement>, String> {
        (**self).xkb_placement()
    }
    fn xkb_locked_group(&self) -> Result<u8, String> {
        (**self).xkb_locked_group()
    }
    fn xkb_lock_group(&self, group: u8) {
        (**self).xkb_lock_group(group)
    }
    fn query_pointer(&self) -> Result<(i16, i16, u16), String> {
        (**self).query_pointer()
    }
    fn cursor_image(&self) -> Result<super::x11_link::XCursorImage, String> {
        (**self).cursor_image()
    }
    fn screen_dpi(&self) -> Option<f64> {
        (**self).screen_dpi()
    }
    fn autorepeat(&self) -> Option<(u16, u16)> {
        (**self).autorepeat()
    }
    fn reads_kernel_input(&self) -> bool {
        (**self).reads_kernel_input()
    }
    fn wait_event(&self) -> Option<LinkEvent> {
        (**self).wait_event()
    }
    fn broken(&self) -> bool {
        (**self).broken()
    }
    fn close(&self) {
        (**self).close()
    }
}

impl XWorker {
    /// Start the thread over `link`, building the keyboard shim on it, and the event thread
    /// beside it where the link delivers events.
    pub fn spawn(link: Arc<dyn XLink>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        let handle_link = link.clone();
        let events_link = link.clone();
        let events_tx = tx.clone();
        let (devices_on_tx, devices_on) = watch::channel(());
        thread::Builder::new()
            .name("x-input".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                crate::input::windows_link::prepare_input_thread();
                let mut state = XState {
                    keyboard: XTestKeyboard::new(link),
                    pen: XPen::default(),
                    touch: Fingers::default(),
                };
                loop {
                    let due = [
                        state.keyboard.group_restore_due(),
                        state.pen.keep_alive_due(),
                        state.touch.due(),
                    ];
                    let wait = due
                        .into_iter()
                        .flatten()
                        .min()
                        .map(|at| at.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_secs(3600));
                    match rx.recv_timeout(wait) {
                        Ok(job) => job(&mut state),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    state.keyboard.restore_group_if_due();
                    state.pen.keep_alive_if_due();
                    let link = &**state.keyboard.link();
                    state.touch.keep_alive(link, Instant::now());
                }
                state.keyboard.release_group_lock();
                state.link().close();
                debug!(target: "input", "X input thread ended");
            })?;
        thread::Builder::new()
            .name("x-input-events".into())
            .spawn(move || {
                while let Some(event) = events_link.wait_event() {
                    if event == (LinkEvent::Devices { enabled: true }) {
                        devices_on_tx.send_replace(());
                    }
                    let sent = events_tx.send(Box::new(move |state: &mut XState| match event {
                        LinkEvent::Keymap(event) => state.keyboard.keymap_changed(event),
                        LinkEvent::Devices { .. } => {
                            state.pen.devices_changed(&**state.keyboard.link());
                        }
                    }));
                    if sent.is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            tx,
            link: handle_link,
            kernel_pen: Arc::default(),
            touch: Arc::default(),
            devices_on,
        })
    }

    /// Whether the connection has broken, read without a job, so a hung thread cannot hide it.
    pub fn broken(&self) -> bool {
        self.link.broken()
    }

    /// Whether the digit or sign `keysym` is held: the server holds them, and the layout has it on a
    /// key without Shift. One the layout has with Shift alone, sent by a page whose keyboard has it
    /// without, is typed whole: a Shift nobody pressed would be held along with it.
    pub fn holds_sign(&self, keysym: u32) -> bool {
        self.link.holds_signs()
            && self
                .link
                .keycode_to_keysym(self.link.keysym_to_keycode(keysym), 0)
                == keysym
    }

    /// Whether the server's wheel turns by less than a notch.
    pub fn turns_wheel_in_fractions(&self) -> bool {
        self.link.turns_wheel_in_fractions()
    }

    /// Whether the server has a tablet to give a pen.
    pub fn has_pen(&self) -> bool {
        self.link.has_pen() || self.kernel_pen.load(Ordering::Relaxed)
    }

    /// Whether the host takes fingers as contacts.
    pub fn has_touch(&self) -> bool {
        self.touch.load(Ordering::Relaxed)
    }

    /// Put the pages' fingers on `panel`; true once they are.
    pub async fn adopt_touch<P: TouchPanel + 'static>(&self, panel: P) -> bool {
        let used = self.call(move |s| s.touch.use_panel(Box::new(panel)));
        let used = used.await.is_some();
        self.touch.store(used, Ordering::Relaxed);
        used
    }

    /// Whether the server may take the kernel's tablet: one with a tablet of its own needs none,
    /// and an Xvfb takes no device.
    pub async fn may_adopt_kernel_pen(&self) -> bool {
        let may = |s: &mut XState| {
            let may = !s.link().has_pen() && !s.link().is_xvfb();
            if may {
                s.link().watch_devices();
            }
            may
        };
        self.call(may).await == Some(true)
    }

    /// Wait for the server to switch an input device on from now, as one does whose virtual
    /// terminal comes to the front; false once the connection is gone.
    pub async fn device_switched_on(&self) -> bool {
        let mut devices_on = self.devices_on.clone();
        devices_on.mark_unchanged();
        devices_on.changed().await.is_ok()
    }

    /// Give a pen the kernel's tablet `pen`, once the server is seen to have taken it; true if it
    /// has, and the tablet goes again if not. The driver of a tablet may tell its tools apart only
    /// as they come into range, so the pen and the eraser do once, where the pointer is.
    pub async fn adopt_kernel_pen<P: KernelPen + 'static>(&self, mut pen: P) -> bool {
        let mut shown = false;
        for _ in 0..KERNEL_PEN_POLLS {
            tokio::time::sleep(KERNEL_PEN_POLL).await;
            match self.call(|s| s.link().kernel_pen()).await {
                Some(KernelPenState::Ready) => {
                    let used = self.call(move |s| s.pen.use_kernel(Box::new(pen)));
                    let used = used.await.is_some();
                    self.kernel_pen.store(used, Ordering::Relaxed);
                    return used;
                }
                Some(KernelPenState::Opened) if !shown => {
                    shown = true;
                    let shown = self.call(move |s| {
                        x11_pen::show_tools(&mut pen, &**s.link());
                        pen
                    });
                    match shown.await {
                        Some(back) => pen = back,
                        None => return false,
                    }
                }
                Some(_) => {}
                None => return false,
            }
        }
        debug!(target: "input", "the X server took no uinput tablet; a pen is the mouse");
        false
    }

    /// Give the connection up now: a job blocked on a reply wakes with an error, so a hung
    /// server cannot hold the thread for the rest of its outage.
    pub fn abandon(&self) {
        self.link.close();
    }

    /// Queue a job and move on.
    pub fn send(&self, job: impl FnOnce(&mut XState) + Send + 'static) -> bool {
        self.tx.send(Box::new(job)).is_ok()
    }

    /// Run a job and await its result; None when the thread is gone or the reply did not come
    /// within `X_REPLY_TIMEOUT`.
    pub async fn call<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut XState) -> R + Send + 'static,
    ) -> Option<R> {
        let (tx, rx) = oneshot::channel();
        let sent = self.tx.send(Box::new(move |state: &mut XState| {
            let _ = tx.send(job(state));
        }));
        if sent.is_err() {
            return None;
        }
        match tokio::time::timeout(X_REPLY_TIMEOUT, rx).await {
            Ok(Ok(result)) => Some(result),
            _ => None,
        }
    }

    /// Wait until every job queued before now has run.
    pub async fn drain(&self) {
        let _ = self.call(|_| ()).await;
    }
}
