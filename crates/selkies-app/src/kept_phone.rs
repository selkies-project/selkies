/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where a phone keeps what its user downloads, so that they find it, and how it is opened.
//!
//! On Android it is the phone's own folder of downloads, in which a program may put files since Android
//! 11. Before, its user has to allow that, and is asked as the first file comes. On iOS it is the
//! program's own folder, which the Files app shows (`UIFileSharingEnabled`), and a file is opened by the
//! system's sheet that hands it to another program.

use std::io;
use std::path::Path;

pub use system::{folder, make_ready};

/// What the user knows the folder by.
pub const FOLDER: &str = if cfg!(target_os = "ios") {
    "Selkies"
} else {
    "Download"
};

/// Opens a file that was kept. Blocking, for as long as the system takes to say whether it did.
///
/// # Errors
///
/// Where nothing opens it.
pub fn open(path: &Path) -> io::Result<()> {
    system::open(path)
}

/// Whether `path` is that of a file in the folder.
pub fn is_kept(path: &Path) -> bool {
    folder().is_some_and(|folder| path != folder && path.starts_with(folder))
}

#[cfg(target_os = "android")]
mod system {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Instant;

    use jni::objects::{JClass, JObject, JString, JValue};
    use jni::refs::Global;
    use jni::{Env, jni_sig, jni_str};
    use parking_lot::Mutex;

    use crate::permission::{Permission, Stand};
    use crate::surface;

    /// Runs `what` with the package's class for this.
    fn with_class<T>(
        what: impl FnOnce(&mut Env<'_>, &JClass<'_>) -> jni::errors::Result<T>,
    ) -> io::Result<T> {
        let app = surface::activity().ok_or(io::ErrorKind::NotConnected)?;
        let done = surface::with_env(&app, |env| {
            let class = surface::class(env, &app, jni_str!("org.selkies.client.Kept"))?;
            what(env, &class)
        });
        done.map_err(io::Error::other)
    }

    pub fn folder() -> Option<PathBuf> {
        static FOLDER: OnceLock<PathBuf> = OnceLock::new();
        if let Some(folder) = FOLDER.get() {
            return Some(folder.clone());
        }
        let found = with_class(|env, class| {
            let folder = env
                .call_static_method(
                    class,
                    jni_str!("folder"),
                    jni_sig!(() -> java.lang.String),
                    &[],
                )?
                .l()?;
            env.cast_local::<JString<'_>>(folder)?.try_to_string(env)
        });
        match found {
            Ok(folder) => Some(FOLDER.get_or_init(|| folder.into()).clone()),
            Err(err) => {
                log::warn!(target: "files", "the folder of downloads is not known: {err}");
                None
            }
        }
    }

    /// Asks the user where the system wants that, and waits for the answer. A no is found as the file
    /// is made.
    pub fn make_ready() {
        static ALLOWED: Mutex<Option<Permission>> = Mutex::new(None);
        let asks = with_class(|env, class| {
            env.call_static_method(class, jni_str!("asks"), jni_sig!(() -> boolean), &[])?
                .z()
        });
        if !asks.unwrap_or(false) {
            return;
        }
        // Whoever comes meanwhile has the same answer.
        let mut allowed = ALLOWED.lock();
        let allowed = allowed.get_or_insert_with(Permission::files);
        while allowed.look(Instant::now()) == Stand::Asked {
            std::thread::sleep(crate::permission::LOOK);
        }
    }

    pub fn open(path: &Path) -> io::Result<()> {
        let app = surface::activity().ok_or(io::ErrorKind::NotConnected)?;
        let opened = with_class(|env, class| {
            let activity: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: a global reference to the activity, which `app` holds.
            let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
            let path = env.new_string(path.to_string_lossy())?;
            env.call_static_method(
                class,
                jni_str!("open"),
                jni_sig!((android.app.Activity, java.lang.String) -> boolean),
                &[JValue::Object(activity.as_ref()), JValue::Object(&path)],
            )?
            .z()
        })?;
        opened
            .then_some(())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

#[cfg(target_os = "ios")]
mod system {
    use std::io;
    use std::path::{Path, PathBuf};

    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, MainThreadOnly as _, msg_send};
    use objc2_foundation::{NSArray, NSString, NSURL};
    use objc2_ui_kit::{UIActivityViewController, UIApplication, UIViewController};

    pub fn folder() -> Option<PathBuf> {
        Some(dirs::home_dir()?.join("Documents"))
    }

    /// The folder is the program's own.
    pub const fn make_ready() {}

    pub fn open(path: &Path) -> io::Result<()> {
        if !path.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let path = path.to_string_lossy().into_owned();
        DispatchQueue::main().exec_async(move || {
            if let Some(main) = MainThreadMarker::new()
                && show(&path, main).is_none()
            {
                log::warn!(target: "files", "a file cannot be handed on: there is no window");
            }
        });
        Ok(())
    }

    /// Shows the system's sheet for the file over the program's window.
    fn show(path: &str, main: MainThreadMarker) -> Option<()> {
        let file = NSURL::fileURLWithPath(&NSString::from_str(path));
        let items = NSArray::<AnyObject>::from_slice(&[&*file]);
        // SAFETY: both have the signatures the system documents. The program has one window, and no
        // scenes, for which the system says to ask for the window otherwise.
        let (sheet, over): (
            Retained<UIActivityViewController>,
            Retained<UIViewController>,
        ) = unsafe {
            let window: Option<Retained<AnyObject>> =
                msg_send![&UIApplication::sharedApplication(main), keyWindow];
            let over: Option<Retained<UIViewController>> = msg_send![&*window?, rootViewController];
            let sheet = UIActivityViewController::alloc(main);
            let none: Option<&NSArray<AnyObject>> = None;
            let sheet =
                msg_send![sheet, initWithActivityItems: &*items, applicationActivities: none];
            (sheet, over?)
        };
        // A tablet shows it beside something, and ends a program that names nothing.
        if let (Some(beside), Some(view)) = (sheet.popoverPresentationController(), over.view()) {
            beside.setSourceView(Some(&view));
            let mut middle = view.bounds();
            middle.origin.x += middle.size.width / 2.0;
            middle.origin.y += middle.size.height / 2.0;
            (middle.size.width, middle.size.height) = (1.0, 1.0);
            beside.setSourceRect(middle);
        }
        over.presentViewController_animated_completion(&sheet, true, None);
        Some(())
    }
}
