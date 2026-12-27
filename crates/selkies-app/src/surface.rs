/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What of a window is drawn on, and which edges of it the system covers.
//!
//! On a phone the window is the whole screen, and the system lays its clock, its bars, and the
//! camera's cutout over it. The desktop's picture goes under them, as the page's does, and the
//! interface stays within the insets ([`DisplayMetrics::insets`]). On every other system the
//! inside of the window is the program's own.
//!
//! [`DisplayMetrics::insets`]: selkies_ui::input::DisplayMetrics::insets

use parking_lot::Mutex;
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winit::dpi::PhysicalSize;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
use winit::window::Fullscreen;
use winit::window::Window;

/// The size to draw at. iOS calls the part within the insets the window's inside, and shows the
/// surface over all of the window.
#[must_use]
pub fn size(window: &Window) -> PhysicalSize<u32> {
    if cfg!(target_os = "ios") {
        window.outer_size()
    } else {
        window.inner_size()
    }
}

/// [`size`], where any thread may ask for it at no cost. X11's server is asked, whose answer wakes the
/// window's thread besides; Android's program may be locked, and the main thread of Apple's systems
/// wait, while that thread waits for the one that asks.
#[must_use]
pub fn known_size(window: &Window) -> Option<(u32, u32)> {
    let is_wayland = || {
        let handle = window.window_handle();
        handle.is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
    };
    (cfg!(windows) || is_wayland()).then(|| size(window).into())
}

/// Whether what is behind the window is seen through it where nothing is drawn, as in seamless mode.
///
/// Each window is made so that it can be. Any other time the system is told that it is not: it
/// then need not draw what is behind, and can show the picture of a window that fills the screen
/// without a copy of its own.
pub fn see_through(window: &Window, on: bool) {
    // Windows' form of it changes nothing.
    #[cfg(not(windows))]
    window.set_transparent(on);
    #[cfg(windows)]
    windows_see_through(window, on);
    #[cfg(target_os = "linux")]
    if let Err(err) = x11_see_through(window, on) {
        log::debug!(target: "desktop", "the window's opaque part is not told: {err}");
    }
}

/// Windows draws what is behind a window whose blur is on, though over no part of it.
#[cfg(windows)]
fn windows_see_through(window: &Window, on: bool) {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWM_BB_BLURREGION, DWM_BB_ENABLE, DWM_BLURBEHIND, DwmEnableBlurBehindWindow,
    };
    use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, DeleteObject};
    let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|handle| handle.as_raw())
    else {
        return;
    };
    // SAFETY: the window lives through the call, and the region, which is given back, too.
    unsafe {
        let nothing = CreateRectRgn(0, 0, -1, -1);
        let blur = DWM_BLURBEHIND {
            dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
            fEnable: i32::from(on),
            hRgnBlur: nothing,
            fTransitionOnMaximized: 0,
        };
        let result = DwmEnableBlurBehindWindow(handle.hwnd.get() as _, &raw const blur);
        if result < 0 {
            log::debug!(target: "desktop", "the window's blur is not set: 0x{result:08x}");
        }
        DeleteObject(nothing);
    }
}

/// On X11 a window's depth is for good, and with an alpha channel counts as one that is seen
/// through but for the part that a property names.
#[cfg(target_os = "linux")]
fn x11_see_through(window: &Window, on: bool) -> Result<(), String> {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;
    let handle = window.window_handle().map_err(|err| err.to_string())?;
    let id = match handle.as_raw() {
        RawWindowHandle::Xlib(handle) => {
            u32::try_from(handle.window).map_err(|err| err.to_string())?
        }
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        _ => return Ok(()),
    };
    let told = || -> Result<(), Box<dyn std::error::Error>> {
        let (conn, _) = x11rb::connect(None)?;
        let opaque = conn.intern_atom(false, b"_NET_WM_OPAQUE_REGION")?;
        let opaque = opaque.reply()?.atom;
        if on {
            conn.delete_property(id, opaque)?.check()?;
        } else {
            // Any size the window comes to; what is outside of it does not count.
            let all = [0, 0, u32::from(u16::MAX), u32::from(u16::MAX)];
            let how = PropMode::REPLACE;
            conn.change_property32(how, id, opaque, AtomEnum::CARDINAL, &all)?
                .check()?;
        }
        Ok(())
    };
    told().map_err(|err| err.to_string())
}

/// How far the system covers the window from the top, the right, the bottom, and the left, in
/// points.
#[must_use]
pub fn insets(window: &Window) -> [f32; 4] {
    #[cfg(target_os = "ios")]
    let covered = {
        note_turned();
        let (at, from) = (window.inner_position(), window.outer_position());
        match (at, from) {
            (Ok(at), Ok(from)) => beside(
                (at.x - from.x, at.y - from.y),
                window.inner_size(),
                window.outer_size(),
            ),
            _ => [0; 4],
        }
    };
    #[cfg(target_os = "android")]
    let covered = android::covered();
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let covered = [0; 4];
    note(covered);
    in_points(covered, window.scale_factor())
}

/// How the screen is turned, by the system's number for it, as it was drawn last.
#[cfg(target_os = "ios")]
static TURNED: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// How the screen is turned, by the system's number for it: 1 upright, 2 upside down, 3 and 4 with
/// the home button to the right and to the left; 0 where nobody knows.
#[cfg(target_os = "ios")]
#[must_use]
pub fn turned() -> isize {
    TURNED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Notes how the screen is turned, which the system tells its own thread alone.
#[cfg(target_os = "ios")]
fn note_turned() {
    use objc2_ui_kit::UIApplication;
    if let Some(main) = objc2::MainThreadMarker::new() {
        // SAFETY: the system has it for a program without scenes, and it is a number (NSInteger).
        let held: isize = unsafe {
            objc2::msg_send![
                &UIApplication::sharedApplication(main),
                statusBarOrientation
            ]
        };
        TURNED.store(held, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Has the window fill the screen, or not any more. A phone's window always does, so there the
/// system's clock and bars go and come: a swipe from the edge shows them for a moment.
pub fn fill(window: &Window, on: bool) {
    #[cfg(target_os = "ios")]
    {
        use winit::platform::ios::WindowExtIOS as _;
        window.set_prefers_status_bar_hidden(on);
        window.set_prefers_home_indicator_hidden(on);
    }
    #[cfg(target_os = "android")]
    {
        android::hide_bars(on);
        window.request_redraw();
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
}

/// Whether the window fills the screen. A phone's says yes, or no, whatever was asked, so there
/// what was `asked` last counts.
#[must_use]
pub fn fills(window: &Window, asked: bool) -> bool {
    if cfg!(any(target_os = "ios", target_os = "android")) {
        asked
    } else {
        window.fullscreen().is_some()
    }
}

/// Logs the insets where they are others than before, for whoever looks at a picture of the
/// screen (`scripts/ci/client-picture.sh`).
fn note(covered: [i32; 4]) {
    static SAID: Mutex<[i32; 4]> = Mutex::new([0; 4]);
    if std::mem::replace(&mut *SAID.lock(), covered) != covered {
        let [top, right, bottom, left] = covered;
        log::info!(target: "desktop", "insets in pixels: {top} {right} {bottom} {left}");
    }
}

fn in_points(covered: [i32; 4], scale: f64) -> [f32; 4] {
    covered.map(|edge| (f64::from(edge.max(0)) / scale.max(0.1)) as f32)
}

/// What lies around a part of `inner` size at `at` of an `outer` one: top, right, bottom, left.
#[cfg(any(target_os = "ios", test))]
fn beside(at: (i32, i32), inner: PhysicalSize<u32>, outer: PhysicalSize<u32>) -> [i32; 4] {
    let rest = |outer: u32, inner: u32, before: i32| {
        i32::try_from(outer.saturating_sub(inner)).unwrap_or(0) - before
    };
    [
        at.1,
        rest(outer.width, inner.width, at.0),
        rest(outer.height, inner.height, at.1),
        at.0,
    ]
}

#[cfg(target_os = "android")]
pub use android::{activity, ask, ask_as_it_settles, belongs_to, class, keep_on, turned, with_env};

/// Android's insets, which only its views know. They are read on the thread the views belong to
/// and kept here for the thread that draws.
#[cfg(target_os = "android")]
mod android {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use android_activity::AndroidApp;
    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::refs::Global;
    use jni::{jni_sig, jni_str};
    use parking_lot::Mutex;
    use winit::window::Window;

    /// The least time between two readings: nothing tells the drawing thread of a change.
    const PAUSE: Duration = Duration::from_millis(500);

    /// The waits before each reading that follows a new size of the window. The system lays it out
    /// anew in its own time, and answers with the insets from before until then.
    const SETTLES: [Duration; 3] = [
        Duration::from_millis(100),
        Duration::from_millis(400),
        Duration::from_millis(1500),
    ];

    /// The last activity that was made: the system may make a new one in the same process.
    static APP: Mutex<Option<AndroidApp>> = Mutex::new(None);
    static COVERED: Mutex<[i32; 4]> = Mutex::new([0; 4]);
    static ASKED: Mutex<Option<Instant>> = Mutex::new(None);
    /// How many sizes the window has had.
    static SIZES: AtomicU64 = AtomicU64::new(0);

    /// Names the activity whose window is drawn on.
    pub fn belongs_to(app: &AndroidApp) {
        *APP.lock() = Some(app.clone());
        *ASKED.lock() = None;
    }

    /// The activity whose window is drawn on.
    pub fn activity() -> Option<AndroidApp> {
        APP.lock().clone()
    }

    /// Has the system keep the screen on while the activity's window is seen, or not any more;
    /// returns whether there is an activity.
    ///
    /// The window is asked on the thread it belongs to. `AndroidApp::set_window_flags` is not to be
    /// called from the program's loop: it waits for a lock the loop itself holds in its turn.
    pub fn keep_on(on: bool) -> bool {
        let Some(app) = activity() else {
            return false;
        };
        let app_there = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            if let Err(err) = with_env(&app_there, |env| flag(env, &app_there, on)) {
                log::warn!(target: "desktop", "the screen may go dark: {err}");
            }
        }));
        true
    }

    /// Hides the clock and the bars of the system, or shows them.
    pub(super) fn hide_bars(hidden: bool) {
        let Some(app) = activity() else {
            return;
        };
        let app_there = app.clone();
        app.run_on_java_main_thread(Box::new(move || {
            if let Err(err) = with_env(&app_there, |env| bars(env, &app_there, hidden)) {
                log::warn!(target: "desktop", "the system's bars stay as they are: {err}");
            }
            // They are where they were until the window was laid out anew.
            *ASKED.lock() = None;
        }));
    }

    fn bars(env: &mut jni::Env<'_>, app: &AndroidApp, hidden: bool) -> jni::errors::Result<()> {
        let window = window_of(env, app)?;
        if AndroidApp::sdk_version() < 30 {
            // IMMERSIVE_STICKY, FULLSCREEN, and HIDE_NAVIGATION of android.view.View, and the
            // LAYOUT_ flags that keep the window under them as they come
            let flags = if hidden { 0x1706 } else { 0 };
            let view = env
                .call_method(
                    &window,
                    jni_str!("getDecorView"),
                    jni_sig!(() -> android.view.View),
                    &[],
                )?
                .l()?;
            env.call_method(
                &view,
                jni_str!("setSystemUiVisibility"),
                jni_sig!((int) -> void),
                &[JValue::Int(flags)],
            )?;
            return Ok(());
        }
        let bars = env
            .call_method(
                &window,
                jni_str!("getInsetsController"),
                jni_sig!(() -> android.view.WindowInsetsController),
                &[],
            )?
            .l()?;
        let kinds = env
            .call_static_method(
                jni_str!("android/view/WindowInsets$Type"),
                jni_str!("systemBars"),
                jni_sig!(() -> int),
                &[],
            )?
            .i()?;
        if hidden {
            /// `WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE`
            const BY_SWIPE: i32 = 2;
            env.call_method(
                &bars,
                jni_str!("setSystemBarsBehavior"),
                jni_sig!((int) -> void),
                &[JValue::Int(BY_SWIPE)],
            )?;
        }
        let name = if hidden {
            jni_str!("hide")
        } else {
            jni_str!("show")
        };
        env.call_method(&bars, name, jni_sig!((int) -> void), &[JValue::Int(kinds)])?;
        Ok(())
    }

    fn flag(env: &mut jni::Env<'_>, app: &AndroidApp, on: bool) -> jni::errors::Result<()> {
        /// `WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON`
        const KEEP_SCREEN_ON: i32 = 0x80;
        let window = window_of(env, app)?;
        let name = if on {
            jni_str!("addFlags")
        } else {
            jni_str!("clearFlags")
        };
        env.call_method(
            &window,
            name,
            jni_sig!((int) -> void),
            &[KEEP_SCREEN_ON.into()],
        )?;
        Ok(())
    }

    pub(super) fn covered() -> [i32; 4] {
        *COVERED.lock()
    }

    /// Has the insets read anew, and `window` drawn again where they changed.
    pub fn ask(window: &Arc<Window>) {
        let Some(app) = activity() else {
            return;
        };
        let now = Instant::now();
        {
            let mut asked = ASKED.lock();
            if asked.is_some_and(|at| now.duration_since(at) < PAUSE) {
                return;
            }
            *asked = Some(now);
        }
        read_anew(&app, window);
    }

    /// Has the insets read a few times after `window` got another size: a program that stands still
    /// draws once then, and asks no more.
    pub fn ask_as_it_settles(window: &Arc<Window>) {
        let size = SIZES.fetch_add(1, Ordering::Relaxed) + 1;
        let window = Arc::downgrade(window);
        let settles = move || {
            for wait in SETTLES {
                std::thread::sleep(wait);
                let (Some(app), Some(window)) = (activity(), window.upgrade()) else {
                    return;
                };
                if SIZES.load(Ordering::Relaxed) != size {
                    return;
                }
                read_anew(&app, &window);
            }
        };
        let thread = std::thread::Builder::new().name("selkies-insets".to_owned());
        if let Err(err) = thread.spawn(settles) {
            log::warn!(target: "desktop", "the window's insets may be old: {err}");
        }
    }

    fn read_anew(app: &AndroidApp, window: &Arc<Window>) {
        let (app_there, window) = (app.clone(), Arc::clone(window));
        app.run_on_java_main_thread(Box::new(move || match read(&app_there) {
            Ok(Some(covered)) => {
                let before = std::mem::replace(&mut *COVERED.lock(), covered);
                if before != covered {
                    window.request_redraw();
                }
            }
            Ok(None) => {}
            Err(err) => log::warn!(target: "desktop", "the window's insets are unknown: {err}"),
        }));
    }

    /// The insets of the bars and of the cutout, whichever reaches further, or `None` while the
    /// window is not shown.
    fn read(app: &AndroidApp) -> jni::errors::Result<Option<[i32; 4]>> {
        with_env(app, |env| insets_of(env, app))
    }

    /// Runs `what` with the virtual machine at hand on this thread.
    pub fn with_env<T>(
        app: &AndroidApp,
        what: impl FnOnce(&mut jni::Env<'_>) -> jni::errors::Result<T>,
    ) -> jni::errors::Result<T> {
        // SAFETY: the pointer is this process' own virtual machine, which outlives the activity.
        let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
        vm.attach_current_thread(|env| {
            let found = what(env);
            if found.is_err() {
                // One left behind would end the program when the thread returns to the system
                env.exception_clear();
            }
            found
        })
    }

    /// How far what the screen shows is turned from how the phone stands by itself, in degrees.
    pub fn turned() -> Option<u32> {
        let app = activity()?;
        let quarters = with_env(&app, |env| {
            let activity: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: a global reference to the activity, which `app` holds.
            let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
            let windows = env
                .call_method(
                    activity.as_ref(),
                    jni_str!("getWindowManager"),
                    jni_sig!(() -> android.view.WindowManager),
                    &[],
                )?
                .l()?;
            let display = env
                .call_method(
                    &windows,
                    jni_str!("getDefaultDisplay"),
                    jni_sig!(() -> android.view.Display),
                    &[],
                )?
                .l()?;
            env.call_method(&display, jni_str!("getRotation"), jni_sig!(() -> int), &[])?
                .i()
        });
        u32::try_from(quarters.ok()?).ok().map(|by| by % 4 * 90)
    }

    /// The class of the package's own that is called `name`. The activity's class is the system's,
    /// whose loader does not know the package's classes.
    pub fn class<'a>(
        env: &mut jni::Env<'a>,
        app: &AndroidApp,
        name: &jni::strings::JNIStr,
    ) -> jni::errors::Result<JClass<'a>> {
        let activity: jni::sys::jobject = app.activity_as_ptr().cast();
        // SAFETY: a global reference to the activity, which `app` holds.
        let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
        let loader = env
            .call_method(
                activity.as_ref(),
                jni_str!("getClassLoader"),
                jni_sig!(() -> java.lang.ClassLoader),
                &[],
            )?
            .l()?;
        let name = JString::from_jni_str(env, name)?;
        let class = env
            .call_method(
                &loader,
                jni_str!("loadClass"),
                jni_sig!((java.lang.String) -> java.lang.Class),
                &[JValue::Object(&name)],
            )?
            .l()?;
        env.cast_local::<JClass<'_>>(class)
    }

    /// The window of the activity.
    fn window_of<'a>(env: &mut jni::Env<'a>, app: &AndroidApp) -> jni::errors::Result<JObject<'a>> {
        let activity: jni::sys::jobject = app.activity_as_ptr().cast();
        // SAFETY: a global reference to the activity, which `app` holds.
        let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
        env.call_method(
            activity.as_ref(),
            jni_str!("getWindow"),
            jni_sig!(() -> android.view.Window),
            &[],
        )?
        .l()
    }

    fn insets_of(
        env: &mut jni::Env<'_>,
        app: &AndroidApp,
    ) -> jni::errors::Result<Option<[i32; 4]>> {
        let window = window_of(env, app)?;
        let view = env
            .call_method(
                &window,
                jni_str!("getDecorView"),
                jni_sig!(() -> android.view.View),
                &[],
            )?
            .l()?;
        let insets = env
            .call_method(
                &view,
                jni_str!("getRootWindowInsets"),
                jni_sig!(() -> android.view.WindowInsets),
                &[],
            )?
            .l()?;
        if insets.is_null() {
            return Ok(None);
        }
        let mut covered = [0; 4];
        for (edge, name) in covered.iter_mut().zip([
            jni_str!("getSystemWindowInsetTop"),
            jni_str!("getSystemWindowInsetRight"),
            jni_str!("getSystemWindowInsetBottom"),
            jni_str!("getSystemWindowInsetLeft"),
        ]) {
            *edge = env
                .call_method(&insets, name, jni_sig!(() -> int), &[])?
                .i()?;
        }
        let cutout = env
            .call_method(
                &insets,
                jni_str!("getDisplayCutout"),
                jni_sig!(() -> android.view.DisplayCutout),
                &[],
            )?
            .l()?;
        if !cutout.is_null() {
            for (edge, name) in covered.iter_mut().zip([
                jni_str!("getSafeInsetTop"),
                jni_str!("getSafeInsetRight"),
                jni_str!("getSafeInsetBottom"),
                jni_str!("getSafeInsetLeft"),
            ]) {
                let there = env
                    .call_method(&cutout, name, jni_sig!(() -> int), &[])?
                    .i()?;
                *edge = (*edge).max(there);
            }
        }
        Ok(Some(covered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insets_lie_around_the_part_the_system_leaves() {
        // A phone upright, its clock above and its bar below, and the same one on its side
        let upright = beside(
            (0, 186),
            PhysicalSize::new(1206, 2334),
            PhysicalSize::new(1206, 2622),
        );
        assert_eq!(upright, [186, 0, 102, 0]);
        assert_eq!(in_points(upright, 3.0), [62.0, 0.0, 34.0, 0.0]);
        let on_its_side = beside(
            (186, 0),
            PhysicalSize::new(2250, 1143),
            PhysicalSize::new(2622, 1206),
        );
        assert_eq!(on_its_side, [0, 186, 63, 186]);
        // A window smaller than what is said to be its inside covers nothing
        let odd = beside((0, 0), PhysicalSize::new(20, 20), PhysicalSize::new(10, 10));
        assert_eq!(in_points(odd, 1.0), [0.0; 4]);
    }
}
