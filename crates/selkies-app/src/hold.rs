/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Keeps the system from taking its own shortcuts while the session has the whole keyboard.
//!
//! A program can ask this of each system in another way. Windows shows every key to a hook before
//! it acts on it. X11 gives the keyboard to one program. A Wayland compositor is asked to leave its
//! shortcuts be, and may ask its user. macOS stops switching programs, and has no more to offer
//! without a permission its user would have to give. What is the system's alone stays that:
//! Ctrl+Alt+Del and Windows+L, the virtual terminals of Linux, and Spotlight.

use winit::window::{Window, WindowId};

/// The system's shortcuts, taken from it for one window at a time.
#[derive(Default)]
pub struct Hold {
    held: Option<(WindowId, system::Taken)>,
    /// The window whose system refused, which is not asked again until the grab begins anew.
    refused: Option<WindowId>,
}

impl Hold {
    /// Holds the shortcuts for `window`, or lets the system have them back.
    pub fn follow(&mut self, window: Option<&Window>) {
        let wanted = window.map(Window::id);
        if self.held.as_ref().map(|(id, _)| *id) != wanted {
            self.held = None;
        }
        if self.refused != wanted {
            self.refused = None;
        }
        let Some(window) = window.filter(|_| self.held.is_none() && self.refused.is_none()) else {
            return;
        };
        match system::take(window) {
            Ok(taken) => self.held = Some((window.id(), taken)),
            Err(why) => {
                log::warn!(target: "grab", "the system keeps its shortcuts: {why}");
                self.refused = Some(window.id());
            }
        }
    }

    /// Whether the system does not know of a Windows key that is down, as it was not shown it.
    pub const fn hides_meta(&self) -> bool {
        cfg!(windows) && self.held.is_some()
    }
}

#[cfg(windows)]
mod system {
    //! A hook on a thread of its own, since the system waits for it with every key of every program.
    //! It is not shown those of the program's own window where the program has the keyboards' raw
    //! input, which winit asked for too, so the copy in `vendor/winit` asks for the mice's alone.

    use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
    use std::sync::mpsc::channel;

    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_F4, VK_LWIN, VK_RWIN, VK_SNAPSHOT, VK_SPACE,
        VK_TAB,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT,
        LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_UP, MSG, PostMessageW, PostThreadMessageW,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    };
    use winit::window::Window;

    /// The window that has the keys, or 0.
    static WINDOW: AtomicIsize = AtomicIsize::new(0);
    /// Which keys were taken and are down, a bit for each of the 256.
    static DOWN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

    pub struct Taken {
        thread: u32,
    }

    /// Whether the system has a use of its own for a key.
    fn is_systems(key: u16, alt: bool) -> bool {
        // SAFETY: the call has no preconditions.
        let ctrl = || unsafe { GetAsyncKeyState(i32::from(VK_CONTROL)) } < 0;
        match key {
            VK_LWIN | VK_RWIN | VK_SNAPSHOT => true,
            VK_TAB | VK_SPACE | VK_F4 => alt,
            VK_ESCAPE => alt || ctrl(),
            _ => false,
        }
    }

    /// Sees each key before the system does, and hands its own ones to the window instead.
    unsafe extern "system" fn watch(code: i32, kind: WPARAM, about: LPARAM) -> LRESULT {
        // SAFETY: the system calls this with the arguments its next hook takes.
        let pass = || unsafe { CallNextHookEx(std::ptr::null_mut(), code, kind, about) };
        let window = WINDOW.load(Ordering::Acquire) as HWND;
        // SAFETY: the call has no preconditions.
        let front = unsafe { GetForegroundWindow() };
        if code != HC_ACTION.cast_signed() || window.is_null() || front != window {
            return pass();
        }
        // SAFETY: with this code `about` points to such a structure for the time of the call.
        let about = unsafe { &*(about as *const KBDLLHOOKSTRUCT) };
        let Ok(key) = u8::try_from(about.vkCode) else {
            return pass();
        };
        let (down, bit) = (&DOWN[usize::from(key / 64)], 1_u64 << (key % 64));
        let was_down = down.load(Ordering::Relaxed) & bit != 0;
        let up = about.flags & LLKHF_UP != 0;
        // A key that was taken goes up here too, though Alt may be up by then.
        let taken = if up {
            was_down
        } else {
            is_systems(u16::from(key), about.flags & LLKHF_ALTDOWN != 0)
        };
        if !taken {
            return pass();
        }
        if up {
            down.fetch_and(!bit, Ordering::Relaxed);
        } else {
            down.fetch_or(bit, Ordering::Relaxed);
        }
        // As the window would have had it, but never as a system key, which it acts on itself.
        let extended = about.flags & LLKHF_EXTENDED != 0;
        let mut told = 1 | (about.scanCode & 0xff) << 16 | u32::from(extended) << 24;
        told |= u32::from(was_down) << 30 | u32::from(up) << 31;
        let message = if up { WM_KEYUP } else { WM_KEYDOWN };
        let told = told.cast_signed() as LPARAM;
        // SAFETY: a window that is gone makes the call fail.
        unsafe { PostMessageW(window, message, usize::from(key), told) };
        1
    }

    pub fn take(window: &Window) -> Result<Taken, String> {
        let handle = window.window_handle().map_err(|err| err.to_string())?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err("this is no window of Windows".to_owned());
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // SAFETY: the hook is a function of this module, which stays loaded, and is removed by
            // the thread that set it; `message` outlives each call that writes to it.
            unsafe {
                let module = GetModuleHandleW(std::ptr::null());
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(watch), module, 0);
                if hook.is_null() {
                    let _ = tx.send(Err(std::io::Error::last_os_error().to_string()));
                    return;
                }
                let mut message = MSG::default();
                // The queue is there once it was looked into, so that the end can be sent to it.
                let _ = tx.send(Ok(GetCurrentThreadId()));
                while GetMessageW(&raw mut message, std::ptr::null_mut(), 0, 0) > 0 {}
                UnhookWindowsHookEx(hook);
            }
        });
        let thread = rx.recv().map_err(|err| err.to_string())??;
        for keys in &DOWN {
            keys.store(0, Ordering::Relaxed);
        }
        WINDOW.store(handle.hwnd.get(), Ordering::Release);
        Ok(Taken { thread })
    }

    impl Drop for Taken {
        fn drop(&mut self) {
            WINDOW.store(0, Ordering::Release);
            // SAFETY: a thread that is gone makes the call fail.
            unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    //! X11's keyboard grab, or Wayland's shortcut inhibitor.

    use std::ptr::NonNull;

    use raw_window_handle::{
        HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
    };
    use wayland_client::protocol::wl_seat::{self, WlSeat};
    use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1 as Inhibitor,
    };
    use winit::window::Window;
    use x11_dl::xlib::{CurrentTime, Display, GrabModeAsync, GrabSuccess, True, Xlib};

    use crate::compositor::{Asked, Deaf};

    pub enum Taken {
        X11 {
            xlib: Box<Xlib>,
            display: NonNull<Display>,
        },
        Wayland {
            inhibitor: Inhibitor,
            connection: Connection,
        },
    }

    pub fn take(window: &Window) -> Result<Taken, String> {
        let display = window.display_handle().map_err(|err| err.to_string())?;
        let handle = window.window_handle().map_err(|err| err.to_string())?;
        match (display.as_raw(), handle.as_raw()) {
            (RawDisplayHandle::Xlib(display), RawWindowHandle::Xlib(handle)) => {
                let display = display.display.ok_or("there is no display")?.cast();
                take_x11(display, handle.window)
            }
            (_, RawWindowHandle::Wayland(_)) => take_wayland(window),
            _ => Err("it is neither X11 nor Wayland".to_owned()),
        }
    }

    fn take_x11(display: NonNull<Display>, window: u64) -> Result<Taken, String> {
        let xlib = Box::new(Xlib::open().map_err(|err| err.to_string())?);
        let (now, later) = (GrabModeAsync, GrabModeAsync);
        // SAFETY: the display is the one of the program's loop, on whose thread this is, and the
        // window is one of its own.
        let got = unsafe {
            (xlib.XGrabKeyboard)(display.as_ptr(), window, True, now, later, CurrentTime)
        };
        if got == GrabSuccess {
            Ok(Taken::X11 { xlib, display })
        } else {
            Err(format!("X11 answered {got}"))
        }
    }

    impl Dispatch<WlSeat, ()> for Deaf {
        fn event(
            _: &mut Self,
            _: &WlSeat,
            _: wl_seat::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    delegate_noop!(Deaf: Manager);
    delegate_noop!(Deaf: ignore Inhibitor);

    fn take_wayland(window: &Window) -> Result<Taken, String> {
        let asked = Asked::of(window)?;
        let manager: Manager = asked.bind()?;
        let seat: WlSeat = asked.bind()?;
        let own = asked.queue.handle();
        let inhibitor = manager.inhibit_shortcuts(&asked.surface, &seat, &own, ());
        manager.destroy();
        Ok(Taken::Wayland {
            inhibitor,
            connection: asked.sent()?,
        })
    }

    impl Drop for Taken {
        fn drop(&mut self) {
            match self {
                Self::X11 { xlib, display } => {
                    // SAFETY: the display is the one of the program's loop, which ends the hold.
                    unsafe {
                        (xlib.XUngrabKeyboard)(display.as_ptr(), CurrentTime);
                        (xlib.XFlush)(display.as_ptr());
                    }
                }
                Self::Wayland {
                    inhibitor,
                    connection,
                } => {
                    inhibitor.destroy();
                    let _ = connection.flush();
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    //! The presentation options a program can set for as long as it is in front.

    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions as Options};
    use winit::window::Window;

    pub struct Taken {
        before: Options,
    }

    pub fn take(_window: &Window) -> Result<Taken, String> {
        let thread = MainThreadMarker::new().ok_or("this is not the main thread")?;
        let program = NSApplication::sharedApplication(thread);
        let before = program.presentationOptions();
        let mut wanted =
            before | Options::DisableProcessSwitching | Options::DisableHideApplication;
        // Those two are only taken with the Dock out of the way.
        if !wanted.contains(Options::HideDock) {
            wanted |= Options::AutoHideDock;
        }
        program.setPresentationOptions(wanted);
        Ok(Taken { before })
    }

    impl Drop for Taken {
        fn drop(&mut self) {
            if let Some(thread) = MainThreadMarker::new() {
                NSApplication::sharedApplication(thread).setPresentationOptions(self.before);
            }
        }
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
mod system {
    //! A phone's program cannot.

    use winit::window::Window;

    pub struct Taken;

    pub fn take(_window: &Window) -> Result<Taken, String> {
        Err("a phone has no such thing".to_owned())
    }
}
