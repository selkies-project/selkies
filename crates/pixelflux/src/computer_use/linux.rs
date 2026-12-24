/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Computer Use actions on Linux: the Wayland compositor of this process where one is
//! registered, otherwise the X server (`x11::computer_use`).

use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use smithay::input::keyboard::xkb;

use super::{
    CuBackend, CuButton, ReadbackSlot, SCREENSHOT_ADMISSION, ScreenshotAdmission, ScreenshotBuffer,
};
use crate::ThreadCommand;
pub(super) use crate::wayland::keymap::keysym_for_char;

/// The keysym xkb calls `name`, in its own case or any (`Minus` for `minus`); 0 for none.
pub(super) fn keysym_named(name: &str) -> u32 {
    let sym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS).raw();
    if sym != 0 {
        return sym;
    }
    xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE).raw()
}

/// How long a readback's fence may take.
pub(crate) const READBACK_TIMEOUT: Duration = crate::wayland::thread::RENDER_FENCE_TIMEOUT;

/// A screenshot the GPU is still reading back into a [`ReadbackSlot`].
pub struct GpuReadback {
    pub(crate) slot: Arc<ReadbackSlot>,
    pub(crate) sync: smithay::backend::renderer::sync::SyncPoint,
    pub(crate) len: usize,
}

impl GpuReadback {
    /// Wait for the readback until `deadline`, then copy the pixels out of the slot.
    pub(super) fn resolve(self, deadline: Instant) -> Result<ScreenshotBuffer, String> {
        self.read(deadline, ScreenshotBuffer::copy_of)
    }

    /// Wait for the readback until `deadline`, then take `f` of the pixels in the slot.
    pub(crate) fn read<R>(
        self,
        deadline: Instant,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, String> {
        while !self.sync.is_reached() {
            if Instant::now() >= deadline {
                return Err("Screenshot timed out".to_string());
            }
            thread::sleep(Duration::from_micros(200));
        }
        self.slot.read(self.len, f)
    }
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Reply deadline for compositor round-trips (screenshot readback, cursor position, fb size).
/// Bounded so a wedged render path turns into a JSON error instead of holding the caller,
/// and every request waiting behind it, forever.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Wayland implementation: every primitive is a `ThreadCommand` on the compositor's calloop
/// channel, so injection and readback serialize naturally with rendering and encoding.
#[derive(Clone)]
pub struct CuWaylandBackend {
    tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    wake_tx: smithay::reexports::calloop::channel::Sender<()>,
}

impl CuBackend for CuWaylandBackend {
    fn name(&self) -> &'static str {
        "wayland"
    }

    fn fb_size(&self) -> Result<(i32, i32), String> {
        self.display_fb_size(0)
    }

    fn display_fb_size(&self, display: u32) -> Result<(i32, i32), String> {
        let (resp_tx, resp_rx) = mpsc::channel();
        self.tx
            .send(ThreadCommand::CuGetInfo {
                display_id: display,
                resp: resp_tx,
            })
            .map_err(|_| "Failed to request compositor info".to_string())?;
        let (w, h, _) = resp_rx
            .recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| "Compositor info request failed".to_string())?;
        // CuGetInfo reports zeros for output ids that don't exist (and for an output
        // with no mode, which live outputs always have).
        if w <= 0 || h <= 0 {
            return Err(format!("Unknown display: {display}"));
        }
        Ok((w, h))
    }

    fn key(&self, scancode: u32, pressed: bool) {
        let _ = self.tx.send(ThreadCommand::KeyboardKey {
            scancode,
            state: if pressed { 1 } else { 0 },
        });
    }

    fn mouse_move(&self, x: f64, y: f64) {
        let _ = self
            .tx
            .send(ThreadCommand::PointerMotion { x, y, motion: 0 });
    }

    fn button(&self, btn: CuButton, pressed: bool) {
        let btn = match btn {
            CuButton::Left => BTN_LEFT,
            CuButton::Right => BTN_RIGHT,
            CuButton::Middle => BTN_MIDDLE,
        };
        let _ = self.tx.send(ThreadCommand::PointerButton {
            btn,
            state: if pressed { 1 } else { 0 },
        });
    }

    fn scroll(&self, dx: f64, dy: f64) {
        let _ = self.tx.send(ThreadCommand::PointerAxis { x: dx, y: dy });
    }

    fn screenshot_png(&self, display: u32) -> Result<Vec<u8>, String> {
        let permit = SCREENSHOT_ADMISSION
            .get_or_init(ScreenshotAdmission::default)
            .acquire(display)?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        let (resp_tx, resp_rx) = mpsc::channel();
        self.tx
            .send(ThreadCommand::CuScreenshot {
                display_id: display,
                resp: resp_tx,
                canceled: Arc::clone(&permit.canceled),
                deadline,
            })
            .map_err(|_| "Failed to request screenshot".to_string())?;
        let _ = self.wake_tx.send(());
        let frame = resp_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => "Screenshot timed out".to_string(),
                mpsc::RecvTimeoutError::Disconnected => {
                    "Screenshot compositor disconnected".to_string()
                }
            })??;
        let frame = frame.resolve(deadline)?;
        if Instant::now() >= deadline {
            return Err("Screenshot timed out".to_string());
        }
        frame.encode_png()
    }

    fn cursor_pos(&self) -> Result<(f64, f64), String> {
        let (resp_tx, resp_rx) = mpsc::channel();
        self.tx
            .send(ThreadCommand::CuCursorPosition { resp: resp_tx })
            .map_err(|_| "Failed to request cursor position".to_string())?;
        resp_rx
            .recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| "Cursor position failed".to_string())
    }

    fn resolve_keysyms(&self, keysyms: &[u32]) -> Vec<(u32, u32)> {
        let (resp_tx, resp_rx) = mpsc::channel();
        if self
            .tx
            .send(ThreadCommand::BindKeysyms {
                keysyms: keysyms.to_vec(),
                reply: resp_tx,
            })
            .is_err()
        {
            return vec![(0, 0); keysyms.len()];
        }
        resp_rx
            .recv_timeout(REPLY_TIMEOUT)
            .unwrap_or_else(|_| vec![(0, 0); keysyms.len()])
    }
}

static WAYLAND_BACKEND: Mutex<Option<CuWaylandBackend>> = Mutex::new(None);

/// Type `text` as a virtual-keyboard client of the app compositor nested under pixelflux, which owns
/// the apps on its own socket: keys on pixelflux's own seat carry an overlay keymap the inner
/// compositor never sees. False without one, or where its socket is unreachable, and the text
/// is then typed on the local seat.
pub(super) fn type_in_app(backend: &dyn CuBackend, text: &str) -> bool {
    if backend.name() == "wayland"
        && let Some(sock) = app_wayland_socket_path()
    {
        // Failures log once per socket value; every request still
        // retries, so a compositor that comes back is used again
        // immediately (and re-arms the logging).
        static FAILED_SOCK: Mutex<Option<String>> = Mutex::new(None);
        match crate::wayland::vkclient::type_text_to(&sock, text) {
            Ok(()) => {
                *FAILED_SOCK.lock().unwrap() = None;
                return true;
            }
            Err(e) => {
                let mut last = FAILED_SOCK.lock().unwrap();
                if last.as_deref() != Some(sock.as_str()) {
                    eprintln!(
                        "[ComputerUse] app-compositor type via {sock} failed ({e}); using local seat until it is reachable"
                    );
                    *last = Some(sock);
                }
            }
        }
    }
    false
}

/// Arm the backend's screen-change feed: the compositor feeds the tracker itself, the X server
/// through `DAMAGE` on a background connection.
pub(super) fn watch_changes() {
    if WAYLAND_BACKEND.lock().unwrap().is_none() {
        crate::x11::computer_use::ensure_x11_change_watcher();
    }
}

/// Socket of the compositor apps run under when it is nested under pixelflux
/// (labwc/kwin): keys injected into pixelflux's own seat carry an overlay keymap
/// the inner compositor never sees, so CU text is typed as a client of this
/// socket instead. Set by selkies over the ScreenCapture ABI.
static CU_APP_WAYLAND_DISPLAY: Mutex<Option<String>> = Mutex::new(None);

/// Set (or clear, with None/empty) the app compositor socket for CU text injection
/// and for relative pointer motion into a nested KWin session.
pub fn set_app_wayland_display(display: Option<String>) {
    *CU_APP_WAYLAND_DISPLAY.lock().unwrap() = display.filter(|s| !s.is_empty());
    crate::wayland::ficlient::arm(app_wayland_socket_path());
}

/// Resolve the app compositor socket PATH for CU typing, or None to type on the
/// local seat. The ABI value selkies set wins; a standalone CU (no selkies) falls
/// back to PIXELFLUX_APP_WAYLAND_DISPLAY. A value naming pixelflux's own
/// compositor means nothing is nested.
pub(crate) fn app_wayland_socket_path() -> Option<String> {
    let name = CU_APP_WAYLAND_DISPLAY
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::var("PIXELFLUX_APP_WAYLAND_DISPLAY").ok())
        .filter(|s| !s.is_empty())?;
    if crate::wayland::compositor::wait_socket_name(Duration::from_millis(0)).as_deref()
        == Some(name.as_str())
    {
        return None;
    }
    crate::wayland::wlclient::socket_path(&name)
}

/// Make the Wayland compositor the preferred CU backend: once a live calloop sender is
/// registered, every subsequent request routes to it instead of an X11 connection.
pub fn register_wayland_backend(
    tx: smithay::reexports::calloop::channel::Sender<ThreadCommand>,
    wake_tx: smithay::reexports::calloop::channel::Sender<()>,
) {
    let wake_for_waiter = wake_tx.clone();
    crate::screen_change::global().set_waiter_wake(Some(Box::new(move || {
        let _ = wake_for_waiter.send(());
    })));
    *WAYLAND_BACKEND.lock().unwrap() = Some(CuWaylandBackend { tx, wake_tx });
}

/// The registered compositor's command channel, if a Wayland compositor is running in this
/// process. The recorder uses it to attach to (or start) a capture without any Python client.
pub(crate) fn wayland_command_sender()
-> Option<smithay::reexports::calloop::channel::Sender<ThreadCommand>> {
    WAYLAND_BACKEND
        .lock()
        .unwrap()
        .as_ref()
        .map(|be| be.tx.clone())
}

/// Pick the backend for one request: the registered Wayland compositor when present,
/// otherwise a fresh private connection to `DISPLAY`. The X11 connection is per-request so a
/// restarted X server never leaves the CU thread holding a dead connection.
pub(crate) fn resolve_backend() -> Result<Box<dyn CuBackend>, String> {
    if let Some(backend) = WAYLAND_BACKEND.lock().unwrap().clone() {
        return Ok(Box::new(backend));
    }
    crate::x11::computer_use::CuX11Backend::connect().map(|be| Box::new(be) as Box<dyn CuBackend>)
}

#[cfg(test)]
mod tests {
    use super::super::{ScreenshotFrame, ScreenshotPixelFormat, ScreenshotPixels};
    use super::*;
    use std::sync::atomic::Ordering;

    /// A fence the test signals by hand.
    #[derive(Debug, Default)]
    struct TestFence(std::sync::atomic::AtomicBool);

    impl smithay::backend::renderer::sync::Fence for TestFence {
        fn is_signaled(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
        fn wait(&self) -> Result<(), smithay::backend::renderer::sync::Interrupted> {
            Ok(())
        }
        fn is_exportable(&self) -> bool {
            false
        }
        fn export(&self) -> Option<std::os::fd::OwnedFd> {
            None
        }
    }

    #[test]
    fn screenshot_gpu_readback_waits_for_its_fence_until_the_deadline() {
        let mapping = [9u8; 12];
        // SAFETY: `mapping` outlives the readbacks below.
        let slot = Arc::new(unsafe { ReadbackSlot::new(1, mapping.as_ptr(), mapping.len()) });
        let fence = Arc::new(TestFence::default());
        let pending = |fence: &Arc<TestFence>| GpuReadback {
            slot: Arc::clone(&slot),
            sync: smithay::backend::renderer::sync::SyncPoint::from(TestFenceRef(Arc::clone(
                fence,
            ))),
            len: 12,
        };
        let late = pending(&fence).resolve(Instant::now() + Duration::from_millis(5));
        assert_eq!(late.err().unwrap(), "Screenshot timed out");
        assert!(!slot.in_use(), "a timed-out readback releases its slot");
        fence.0.store(true, Ordering::Release);
        let ready = pending(&fence)
            .resolve(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(&*ready, &mapping[..]);
        let frame = ScreenshotFrame {
            pixels: ScreenshotPixels::Gpu(pending(&fence)),
            width: 3,
            height: 1,
            format: ScreenshotPixelFormat::Rgba,
        };
        assert!(
            ScreenshotFrame {
                pixels: ScreenshotPixels::Gpu(pending(&fence)),
                ..frame.resolve(Instant::now()).unwrap()
            }
            .encode_png()
            .is_err(),
            "pixels still on their way are never encoded"
        );
    }

    /// Shares a [`TestFence`] with the sync point that takes it.
    #[derive(Debug)]
    struct TestFenceRef(Arc<TestFence>);

    impl smithay::backend::renderer::sync::Fence for TestFenceRef {
        fn is_signaled(&self) -> bool {
            self.0.is_signaled()
        }
        fn wait(&self) -> Result<(), smithay::backend::renderer::sync::Interrupted> {
            Ok(())
        }
        fn is_exportable(&self) -> bool {
            false
        }
        fn export(&self) -> Option<std::os::fd::OwnedFd> {
            None
        }
    }
}
