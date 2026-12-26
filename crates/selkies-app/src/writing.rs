/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Android's keyboard on the screen, and the text it composes.
//!
//! A keyboard composes text only for a view with an input connection, which `NativeActivity` has
//! none of, and which only Java can make. The package brings that view
//! (`infra/client/android/org/selkies/client/Writing.java`): this shows the keyboard for it, and
//! keeps what it wrote until the thread that draws takes it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use android_activity::AndroidApp;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::refs::Global;
use jni::{Env, NativeMethod, jni_sig, jni_str, native_method};
use parking_lot::Mutex;

use crate::painter::Painter;

/// What the keyboard did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wrote {
    /// Text it is still composing, in place of what it composed before.
    Composing(String),
    /// Finished text, in place of what was being composed.
    Text(String),
    /// This many characters before the caret are to go, and this many after it.
    Erased(usize, usize),
}

static CAME: Mutex<Vec<Wrote>> = Mutex::new(Vec::new());
static WAKES: Mutex<Option<Arc<Painter>>> = Mutex::new(None);

/// The most a keyboard has erased at once: it asks for a word, not for a page.
const ERASED_MOST: i32 = 256;

const METHODS: [NativeMethod; 2] = [
    native_method! {
        java_type = "org.selkies.client.Writing",
        static extern fn wrote(what: jint, text: JString),
    },
    native_method! {
        java_type = "org.selkies.client.Writing",
        static extern fn erased(before: jint, after: jint),
    },
];

/// Says which thread takes what comes.
pub fn wakes(painter: &Arc<Painter>) {
    *WAKES.lock() = Some(Arc::clone(painter));
}

/// What was written since the last time.
pub fn take() -> Vec<Wrote> {
    std::mem::take(&mut *CAME.lock())
}

fn came(what: Wrote) {
    CAME.lock().push(what);
    if let Some(painter) = WAKES.lock().as_ref() {
        painter.wake();
    }
}

fn wrote<'local>(
    env: &mut Env<'local>,
    _class: JClass<'local>,
    what: i32,
    text: JString<'local>,
) -> jni::errors::Result<()> {
    let text = text.try_to_string(env)?;
    came(if what == 0 {
        Wrote::Composing(text)
    } else {
        Wrote::Text(text)
    });
    Ok(())
}

fn erased<'local>(
    _env: &mut Env<'local>,
    _class: JClass<'local>,
    before: i32,
    after: i32,
) -> jni::errors::Result<()> {
    let count = |n: i32| usize::try_from(n.min(ERASED_MOST)).unwrap_or(0);
    came(Wrote::Erased(count(before), count(after)));
    Ok(())
}

/// Shows the keyboard, for a password if it is `secret`, or hides it.
pub fn show(app: &AndroidApp, shown: bool, secret: bool) {
    let there = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        // SAFETY: the pointer is this process' own virtual machine, which outlives the activity.
        let vm = unsafe { jni::JavaVM::from_raw(there.vm_as_ptr().cast()) };
        let done = vm.attach_current_thread(|env| {
            let done = ask(env, &there, shown, secret);
            if done.is_err() {
                env.exception_describe();
                // One left behind would end the program when the thread returns to the system
                env.exception_clear();
            }
            done
        });
        if let Err(err) = done {
            log::warn!(target: "desktop", "the keyboard on the screen cannot be asked for: {err}");
        }
    }));
}

fn ask(env: &mut Env<'_>, app: &AndroidApp, shown: bool, secret: bool) -> jni::errors::Result<()> {
    static KNOWN: AtomicBool = AtomicBool::new(false);
    let activity: jni::sys::jobject = app.activity_as_ptr().cast();
    // SAFETY: a global reference to the activity, which `app` holds.
    let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
    // The activity's class is the system's, whose loader does not know the package's classes
    let loader = env
        .call_method(
            activity.as_ref(),
            jni_str!("getClassLoader"),
            jni_sig!(() -> java.lang.ClassLoader),
            &[],
        )?
        .l()?;
    let name = JString::from_jni_str(env, jni_str!("org.selkies.client.Writing"))?;
    let class = env
        .call_method(
            &loader,
            jni_str!("loadClass"),
            jni_sig!((java.lang.String) -> java.lang.Class),
            &[JValue::Object(&name)],
        )?
        .l()?;
    let class = env.cast_local::<JClass<'_>>(class)?;
    if !KNOWN.swap(true, Ordering::Relaxed) {
        // SAFETY: both methods are static and declared in the class as they are here.
        unsafe { env.register_native_methods(&class, &METHODS)? };
    }
    env.call_static_method(
        &class,
        jni_str!("show"),
        jni_sig!((android.app.Activity, boolean, boolean) -> void),
        &[
            JValue::Object(activity.as_ref()),
            JValue::Bool(shown),
            JValue::Bool(secret),
        ],
    )?;
    Ok(())
}
