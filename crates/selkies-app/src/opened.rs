/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The links and the files that a phone's other programs open with this one.
//!
//! On a phone the package says once and for all that it takes them, and they come while the program
//! runs as well. Android hands them to an activity of the package's own
//! (`infra/client/android/org/selkies/client/Opened.java`), which keeps the last until it is fetched
//! here; iOS to the application's delegate, which `winit` leaves free. Either way the program comes to
//! the screen after, which turns its loop, and the loop looks each time. Whether it is followed the
//! user is asked ([`crate::front::FrontController::open_link`]).

use crate::front::{Linked, SealSkinLaunchConfig};
use crate::handlers::{self, HandlerResult, HandoffIntent};

/// Where what was opened last leads, or why it leads nowhere; `None` where nothing was.
pub fn take() -> Option<HandlerResult<Linked>> {
    let came = system::take()?;
    log::info!(target: "front", "another program opened a link or a file");
    Some(read(&came))
}

/// Reads a link, or the text of a file, which begins with a line's end.
fn read(came: &str) -> HandlerResult<Linked> {
    let intent = match came.strip_prefix('\n') {
        Some(file) => handlers::parse_handoff_text(file)?,
        None => handlers::parse_handoff_url(came)?,
    };
    // How the interface looks is the user's own to say, not a link's.
    Ok(match intent {
        HandoffIntent::DirectConnect { config, .. } => Linked::Session(Box::new(config)),
        HandoffIntent::SealSkinLaunch {
            server_url,
            app_id,
            open_url,
            app_key,
        } => Linked::SealSkin(SealSkinLaunchConfig {
            server_url,
            app_key,
            key_file: None,
            launch_app_id: app_id,
            open_url,
        }),
    })
}

/// Listens for them from the program's start on.
#[cfg(target_os = "ios")]
pub fn listen() {
    system::listen();
}

#[cfg(target_os = "android")]
mod system {
    use std::sync::OnceLock;

    use jni::objects::{JClass, JString};
    use jni::refs::Global;
    use jni::{jni_sig, jni_str};

    use crate::surface;

    /// The class that keeps them, looked up once as the loop asks it at every turn.
    static KEEPS: OnceLock<Global<JClass<'static>>> = OnceLock::new();

    pub fn take() -> Option<String> {
        let app = surface::activity()?;
        let taken = surface::with_env(&app, |env| {
            let class = match KEEPS.get() {
                Some(class) => class,
                None => {
                    let class = surface::class(env, &app, jni_str!("org.selkies.client.Opened"))?;
                    let class = env.new_global_ref(class)?;
                    KEEPS.get_or_init(|| class)
                }
            };
            let came = env
                .call_static_method(
                    class,
                    jni_str!("take"),
                    jni_sig!(() -> java.lang.String),
                    &[],
                )?
                .l()?;
            if came.is_null() {
                return Ok(None);
            }
            let came = env.cast_local::<JString<'_>>(came)?;
            came.try_to_string(env).map(Some)
        });
        taken.unwrap_or_else(|err| {
            log::warn!(target: "front", "what another program opened is lost: {err}");
            None
        })
    }
}

#[cfg(target_os = "ios")]
mod system {
    use std::cell::OnceCell;
    use std::fs::{self, File};
    use std::io::Read as _;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_foundation::{NSDictionary, NSString, NSURL};
    use objc2_ui_kit::{UIApplication, UIApplicationDelegate};
    use parking_lot::Mutex;

    /// More than a file that names a session is long.
    const MOST: u64 = 64 * 1024;

    static LAST: Mutex<Option<String>> = Mutex::new(None);

    thread_local! {
        /// The application holds its delegate by no more than its address.
        static DELEGATE: OnceCell<Retained<Delegate>> = const { OnceCell::new() };
    }

    define_class!(
        // SAFETY: NSObject asks nothing of who derives from it, and there is no `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "SelkiesDelegate"]
        struct Delegate;

        // SAFETY: the protocol asks for nothing.
        unsafe impl NSObjectProtocol for Delegate {}

        // SAFETY: the method has the protocol's own signature.
        unsafe impl UIApplicationDelegate for Delegate {
            #[unsafe(method(application:openURL:options:))]
            fn open(
                &self,
                _application: &UIApplication,
                link: &NSURL,
                options: &NSDictionary<NSString, AnyObject>,
            ) -> bool {
                let came = if link.isFileURL() {
                    let text = read(link, is_in_place(options));
                    Some(format!("\n{}", text.unwrap_or_default()))
                } else {
                    link.absoluteString().map(|link| link.to_string())
                };
                *LAST.lock() = came;
                true
            }
        }
    );

    /// Whether a file is the user's own where they keep it, and no copy for the program.
    fn is_in_place(options: &NSDictionary<NSString, AnyObject>) -> bool {
        #[expect(
            deprecated,
            reason = "the key for programs with scenes, which this is none of"
        )]
        // SAFETY: the system sets it before the program starts.
        let key = unsafe { objc2_ui_kit::UIApplicationOpenURLOptionsOpenInPlaceKey };
        options.objectForKey(key).is_some_and(|told| {
            // SAFETY: the value is a number that is yes or no, by the system's documentation.
            unsafe { msg_send![&*told, boolValue] }
        })
    }

    /// The text of a file. A copy the system made for the program goes with the reading: it may hold a
    /// password. The user's own, `in_place`, stays.
    fn read(file: &NSURL, in_place: bool) -> Option<String> {
        let path = file.path()?.to_string();
        // SAFETY: it is ended below where it was given.
        let given = in_place && unsafe { file.startAccessingSecurityScopedResource() };
        let mut text = String::new();
        // No more than a byte past what it may have is looked at.
        let read = File::open(&path).and_then(|file| file.take(MOST + 1).read_to_string(&mut text));
        if given {
            // SAFETY: it was given above.
            unsafe { file.stopAccessingSecurityScopedResource() };
        }
        if !in_place {
            let _ = fs::remove_file(&path);
        }
        (read.ok()? as u64 <= MOST).then_some(text)
    }

    pub fn take() -> Option<String> {
        LAST.lock().take()
    }

    pub fn listen() {
        let Some(main) = MainThreadMarker::new() else {
            return;
        };
        DELEGATE.with(|kept| {
            let delegate = kept.get_or_init(|| {
                let delegate = Delegate::alloc(main).set_ivars(());
                // SAFETY: NSObject's own way to make one.
                unsafe { msg_send![super(delegate), init] }
            });
            let application = UIApplication::sharedApplication(main);
            // SAFETY: the thread keeps the delegate for as long as it runs.
            unsafe { application.setDelegate(Some(ProtocolObject::from_ref(&**delegate))) };
        });
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod system {
    /// Elsewhere a link comes as an argument.
    pub const fn take() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use selkies_client_core::types::AuthConfig;

    use super::*;

    #[test]
    fn a_link_and_a_file_lead_where_they_say() {
        let session = |came: &str| match read(came) {
            Ok(Linked::Session(config)) => (config.endpoint.clone(), config.auth.clone()),
            other => panic!("{other:?}"),
        };
        let (endpoint, auth) = session("selkies://connect?url=https%3A%2F%2F10.0.0.5%3A3001");
        assert!(endpoint.contains("10.0.0.5:3001") && auth == AuthConfig::None);
        let (endpoint, auth) = session(
            "\n{\"url\":\"https://10.0.0.6\",\"username\":\"u\",\"password\":\"p\",\"fullscreen\":true}",
        );
        assert!(endpoint.contains("10.0.0.6") && matches!(auth, AuthConfig::Basic { .. }));
        assert!(matches!(
            read("selkies://sealskin?url=https%3A%2F%2Fss.example&app=x"),
            Ok(Linked::SealSkin(config)) if config.launch_app_id.as_deref() == Some("x")
        ));
        // A file that could not be read, and one of another program's.
        assert!(read("\n").is_err() && read("\n%PDF-1.7").is_err());
    }
}
