/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The system's own picker of files on a phone.
//!
//! Android's is an activity, whose answer goes to the activity that started it. The program's is the
//! system's `NativeActivity`, which tells nobody of it, so the package has one for this
//! (`infra/client/android/org/selkies/client/Picked.java`), and a thread waits for what it says. iOS
//! has a view over the window, and gives copies, which are opened and removed at once.

use winit::window::Window;

use crate::picked::PickedFile;

/// What is picked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// One file.
    One,
    /// Several files.
    Several,
    /// A place to save a file, which iOS has only for files that are there already.
    #[cfg(target_os = "android")]
    Place,
}

/// Asks the user, and tells `answer` what was picked, which is nothing where they went back. One who
/// is asked again meanwhile has answered the first with nothing.
pub fn pick(
    kind: Kind,
    name: &str,
    window: Option<&Window>,
    answer: impl FnOnce(Vec<PickedFile>) + Send + 'static,
) {
    system::pick(kind, name, window, Box::new(answer));
}

/// Who waits for what was picked.
type Answer = Box<dyn FnOnce(Vec<PickedFile>) + Send>;

#[cfg(target_os = "android")]
mod system {
    use std::fs::File;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use jni::objects::{JObject, JObjectArray, JString, JValue};
    use jni::refs::Global;
    use jni::{jni_sig, jni_str};
    use winit::window::Window;

    use super::{Answer, Kind};
    use crate::picked::PickedFile;
    use crate::surface;

    /// The number of the last question.
    static ASKED: AtomicI64 = AtomicI64::new(0);

    pub fn pick(kind: Kind, name: &str, _: Option<&Window>, answer: Answer) {
        let name = name.to_owned();
        let id = ASKED.fetch_add(1, Ordering::Relaxed) + 1;
        let waiting = move || {
            answer(ask(id, kind, &name).unwrap_or_else(|err| {
                log::warn!(target: "front", "no file can be picked: {err}");
                Vec::new()
            }));
        };
        let thread = std::thread::Builder::new().name("selkies-picker".to_owned());
        if let Err(err) = thread.spawn(waiting) {
            log::warn!(target: "front", "no file can be picked: {err}");
        }
    }

    /// Asks, and waits for the answer.
    fn ask(id: i64, kind: Kind, name: &str) -> jni::errors::Result<Vec<PickedFile>> {
        let Some(app) = surface::activity() else {
            return Ok(Vec::new());
        };
        let kind = match kind {
            Kind::One => 0,
            Kind::Several => 1,
            Kind::Place => 2,
        };
        surface::with_env(&app, |env| {
            let class = surface::class(env, &app, jni_str!("org.selkies.client.Picked"))?;
            let activity: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: a global reference to the activity, which `app` holds.
            let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
            let name = env.new_string(name)?;
            env.call_static_method(
                &class,
                jni_str!("ask"),
                jni_sig!((android.app.Activity, long, int, java.lang.String) -> void),
                &[
                    JValue::Object(activity.as_ref()),
                    JValue::Long(id),
                    JValue::Int(kind),
                    JValue::Object(&name),
                ],
            )?;
            let files = env
                .call_static_method(
                    &class,
                    jni_str!("await"),
                    jni_sig!((long) -> [java.lang.String]),
                    &[JValue::Long(id)],
                )?
                .l()?;
            let files = env.cast_local::<JObjectArray<'_, JString<'_>>>(files)?;
            let mut picked = Vec::new();
            for at in 0..files.len(env)? {
                let file = files.get_element(env, at)?.try_to_string(env)?;
                picked.extend(opened(&file));
            }
            Ok(picked)
        })
    }

    /// A file as the activity tells of it: its descriptor and its name.
    fn opened(file: &str) -> Option<PickedFile> {
        let (descriptor, name) = file.split_once(' ')?;
        let descriptor: i32 = descriptor.parse().ok()?;
        let file = (descriptor >= 0).then(|| {
            // SAFETY: the activity opened it for this program and let go of it.
            Arc::new(File::from(unsafe { OwnedFd::from_raw_fd(descriptor) }))
        });
        Some(PickedFile::Open {
            name: name.to_owned(),
            file,
        })
    }
}

#[cfg(target_os = "ios")]
mod system {
    use std::cell::{Cell, RefCell};
    use std::fs::{self, File};
    use std::sync::Arc;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_foundation::{NSArray, NSString, NSURL};
    use objc2_ui_kit::{
        UIDocumentPickerDelegate, UIDocumentPickerViewController, UIViewController,
    };
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use winit::window::Window;

    use super::{Answer, Kind};
    use crate::picked::PickedFile;

    thread_local! {
        /// Who hears of the picker that is open, which holds it by no more than its address.
        static OPEN: RefCell<Option<Retained<Hears>>> = const { RefCell::new(None) };
    }

    struct Waiting(Cell<Option<Answer>>);

    define_class!(
        // SAFETY: NSObject asks nothing of who derives from it, and there is no `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "SelkiesPicked"]
        #[ivars = Waiting]
        struct Hears;

        // SAFETY: the protocol asks for nothing.
        unsafe impl NSObjectProtocol for Hears {}

        // SAFETY: the methods have the protocol's own signatures.
        unsafe impl UIDocumentPickerDelegate for Hears {
            #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
            fn picked(&self, _picker: &UIDocumentPickerViewController, files: &NSArray<NSURL>) {
                self.tell(files.iter().filter_map(|file| opened(&file)).collect());
            }

            #[unsafe(method(documentPickerWasCancelled:))]
            fn went_back(&self, _picker: &UIDocumentPickerViewController) {
                self.tell(Vec::new());
            }
        }
    );

    impl Hears {
        fn tell(&self, files: Vec<PickedFile>) {
            if let Some(answer) = self.ivars().0.take() {
                answer(files);
            }
        }
    }

    pub fn pick(kind: Kind, _: &str, window: Option<&Window>, answer: Answer) {
        let shown = window.and_then(controller).zip(MainThreadMarker::new());
        let Some((picker, (over, main))) = picker(kind).zip(shown) else {
            log::warn!(target: "front", "no file can be picked here");
            answer(Vec::new());
            return;
        };
        let hears = Hears::alloc(main).set_ivars(Waiting(Cell::new(Some(answer))));
        // SAFETY: NSObject's own way to make one.
        let hears: Retained<Hears> = unsafe { msg_send![super(hears), init] };
        picker.setDelegate(Some(ProtocolObject::from_ref(&*hears)));
        // One that is open still is answered with nothing.
        if let Some(before) = OPEN.with(|open| open.borrow_mut().replace(hears)) {
            before.tell(Vec::new());
        }
        over.presentViewController_animated_completion(&picker, true, None);
    }

    /// A picker of any file, which gives copies.
    fn picker(kind: Kind) -> Option<Retained<UIDocumentPickerViewController>> {
        let main = MainThreadMarker::new()?;
        let types = AnyClass::get(c"UTType")?;
        let any = NSString::from_str("public.data");
        // SAFETY: both have the signatures the system documents, and the types' framework is loaded
        // with UIKit, as the class was found.
        let picker: Retained<UIDocumentPickerViewController> = unsafe {
            let any: Option<Retained<AnyObject>> = msg_send![types, typeWithIdentifier: &*any];
            let any = NSArray::from_retained_slice(&[any?]);
            let picker = UIDocumentPickerViewController::alloc(main);
            msg_send![picker, initForOpeningContentTypes: &*any, asCopy: true]
        };
        picker.setAllowsMultipleSelection(kind == Kind::Several);
        Some(picker)
    }

    /// What shows the window's content.
    fn controller(window: &Window) -> Option<Retained<UIViewController>> {
        let RawWindowHandle::UiKit(held) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let controller = held.ui_view_controller?.cast::<UIViewController>();
        // SAFETY: the window's own controller, which lives as long as the window, on its thread.
        unsafe { Retained::retain(controller.as_ptr()) }
    }

    /// A copy the system made, open and off the disk once it is closed.
    fn opened(file: &NSURL) -> Option<PickedFile> {
        let path = file.path()?.to_string();
        let name = path.rsplit('/').next()?.to_owned();
        let file = File::open(&path).ok().map(Arc::new);
        let _ = fs::remove_file(&path);
        Some(PickedFile::Open { name, file })
    }
}
