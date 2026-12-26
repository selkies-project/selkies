/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The clipboard of a phone.
//!
//! A phone lets a program at it only while the user is in that program, and tells its user of each
//! reading: Android with a line on the screen, iOS with a question. So a reading happens once for
//! each copy, after the system's own mark for it has changed, which costs no such word.

use std::time::{Duration, Instant};

use crate::clipboard_io::{Copied, Local, Unread};

/// How often the system is asked for its mark.
const PAUSE: Duration = Duration::from_millis(500);

/// The phone's clipboard.
pub struct Device {
    /// The mark of the last copy looked at, or made here.
    seen: Option<i64>,
    looked: Option<Instant>,
}

impl Device {
    /// Opens the clipboard.
    pub fn open() -> Option<Device> {
        let device = Device {
            seen: system::mark(),
            looked: None,
        };
        Some(device)
    }
}

/// The text there is, for a field of the program's own.
pub fn text() -> Option<String> {
    match system::read(false) {
        Ok(Some(Copied::Text(text) | Copied::Formatted { text, .. })) => Some(text),
        _ => None,
    }
}

/// Puts `text` there, from a field of the program's own.
pub fn put(text: String) -> Result<(), String> {
    system::write(&Copied::Text(text), false)
}

impl Local for Device {
    fn changed(&mut self) -> bool {
        let now = Instant::now();
        if self.looked.is_some_and(|at| now.duration_since(at) < PAUSE) {
            return false;
        }
        self.looked = Some(now);
        // None while the user is in another program.
        let Some(mark) = system::mark() else {
            return false;
        };
        self.seen.replace(mark) != Some(mark)
    }

    fn read(&mut self, pictures: bool) -> Result<Option<Copied>, Unread> {
        system::read(pictures)
    }

    fn write(&mut self, copy: &Copied, secret: bool) -> Result<(), String> {
        let written = system::write(copy, secret);
        self.seen = system::mark().or(self.seen);
        written
    }

    fn holds(&mut self, _: &Copied) -> bool {
        // By its mark, for the phone tells its user of a reading.
        self.seen.is_some() && system::mark() == self.seen
    }

    fn clear(&mut self) {
        system::clear();
        self.seen = system::mark().or(self.seen);
    }
}

#[cfg(target_os = "ios")]
mod system {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSData, NSDate, NSDictionary, NSNumber, NSString};
    use objc2_ui_kit::{
        UIPasteboard, UIPasteboardOptionExpirationDate, UIPasteboardOptionLocalOnly,
    };

    use crate::clipboard_io::{Copied, SECRET, Unread};
    use crate::picture;

    const TEXT: &str = "public.utf8-plain-text";
    const HTML: &str = "public.html";
    const PICTURES: [&str; 2] = ["public.png", "public.jpeg"];
    /// What programs mark a copy with that no other is to keep.
    const CONCEALED: &str = "org.nspasteboard.ConcealedType";

    /// How many changes the system has counted.
    pub fn mark() -> Option<i64> {
        // SAFETY: a number the system keeps, which any thread may read.
        let count = unsafe { UIPasteboard::generalPasteboard().changeCount() };
        i64::try_from(count).ok()
    }

    pub fn read(pictures: bool) -> Result<Option<Copied>, Unread> {
        let board = UIPasteboard::generalPasteboard();
        let concealed = NSArray::from_retained_slice(&[NSString::from_str(CONCEALED)]);
        if board.containsPasteboardTypes(&concealed) {
            return Ok(None);
        }
        let data = |kind: &str| {
            let data = board.dataForPasteboardType(&NSString::from_str(kind));
            data.map(|data| data.to_vec())
        };
        // SAFETY: the text is a copy of the system's, which nothing changes.
        let text = unsafe { board.string() }.map(|text| text.to_string());
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            let html = data(HTML).and_then(|html| String::from_utf8(html).ok());
            return Ok(Some(match html.filter(|html| !html.is_empty()) {
                Some(html) => Copied::Formatted { html, text },
                None => Copied::Text(text),
            }));
        }
        if !pictures {
            return Ok(None);
        }
        match PICTURES.iter().find_map(|kind| data(kind)) {
            Some(file) => picture::read(&file)
                .map(|picture| Some(Copied::Picture(picture)))
                .map_err(Unread::Unfit),
            None => Ok(None),
        }
    }

    pub fn write(copy: &Copied, secret: bool) -> Result<(), String> {
        let word = |text: &str| Retained::<AnyObject>::from(NSString::from_str(text));
        let mut kinds: Vec<(&str, Retained<AnyObject>)> = match copy {
            Copied::Text(text) => vec![(TEXT, word(text))],
            Copied::Formatted { html, text } => vec![(HTML, word(html)), (TEXT, word(text))],
            Copied::Picture(picture) => {
                let file = NSData::from_vec(picture.png()?);
                vec![(PICTURES[0], Retained::<AnyObject>::from(file))]
            }
            Copied::Files(_) => return Err("a phone's clipboard takes no files".to_owned()),
        };
        if secret {
            kinds.push((CONCEALED, word("")));
        }
        let names: Vec<_> = kinds
            .iter()
            .map(|(name, _)| NSString::from_str(name))
            .collect();
        let names: Vec<&NSString> = names.iter().map(|name| &**name).collect();
        let values: Vec<_> = kinds.into_iter().map(|(_, value)| value).collect();
        let item = NSDictionary::from_retained_objects(&names, &values);
        let items = NSArray::from_retained_slice(&[item]);
        let options = if secret {
            // The system takes it away by itself, though the program may be asleep by then, and
            // gives it to no other device.
            let ends = NSDate::dateWithTimeIntervalSinceNow(SECRET.as_secs_f64());
            // SAFETY: both names are the system's own and are there since iOS 10.
            let names = unsafe {
                [
                    UIPasteboardOptionExpirationDate,
                    UIPasteboardOptionLocalOnly,
                ]
            };
            NSDictionary::from_retained_objects(
                &names,
                &[
                    Retained::<AnyObject>::from(ends),
                    Retained::<AnyObject>::from(NSNumber::new_bool(true)),
                ],
            )
        } else {
            NSDictionary::new()
        };
        // SAFETY: each value is of the class its kind or its option is documented to have.
        unsafe { UIPasteboard::generalPasteboard().setItems_options(&items, &options) };
        Ok(())
    }

    pub fn clear() {
        // SAFETY: no items have no value of a wrong class.
        unsafe { UIPasteboard::generalPasteboard().setItems(&NSArray::new()) };
    }
}

#[cfg(target_os = "android")]
mod system {
    use std::sync::Once;

    use jni::objects::{JObject, JString, JValue};
    use jni::refs::Global;
    use jni::{Env, jni_sig, jni_str};

    use crate::clipboard_io::{Copied, Unread};
    use crate::surface;

    type Outcome<T> = jni::errors::Result<T>;

    /// Runs `what` with the activity and its clipboard; `None` where there is no activity.
    fn with<T>(
        what: impl FnOnce(&mut Env<'_>, &JObject<'_>, &JObject<'_>) -> Outcome<T>,
    ) -> Option<Outcome<T>> {
        let app = surface::activity()?;
        Some(surface::with_env(&app, |env| {
            let activity: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: a global reference to the activity, which `app` holds.
            let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
            let name = env.new_string("clipboard")?;
            let board = env
                .call_method(
                    activity.as_ref(),
                    jni_str!("getSystemService"),
                    jni_sig!((java.lang.String) -> java.lang.Object),
                    &[JValue::Object(&name)],
                )?
                .l()?;
            what(env, activity.as_ref(), &board)
        }))
    }

    /// The description of what is there, null while the user is in another program.
    fn described<'a>(env: &mut Env<'a>, board: &JObject<'_>) -> Outcome<JObject<'a>> {
        env.call_method(
            board,
            jni_str!("getPrimaryClipDescription"),
            jni_sig!(() -> android.content.ClipDescription),
            &[],
        )?
        .l()
    }

    /// When it was copied, which the system tells its user nothing of.
    pub fn mark() -> Option<i64> {
        let mark = with(|env, _, board| {
            let description = described(env, board)?;
            if description.is_null() {
                return Ok(None);
            }
            let at = env.call_method(
                &description,
                jni_str!("getTimestamp"),
                jni_sig!(() -> long),
                &[],
            )?;
            at.j().map(Some)
        });
        mark?.unwrap_or_else(|err| {
            static SAID: Once = Once::new();
            SAID.call_once(|| {
                log::warn!(target: "clipboard", "the clipboard cannot be looked at: {err}");
            });
            None
        })
    }

    pub fn read(pictures: bool) -> Result<Option<Copied>, Unread> {
        let read = with(|env, activity, board| {
            let description = described(env, board)?;
            if description.is_null() || is_sensitive(env, &description)? {
                return Ok(Ok(None));
            }
            let kind = env.new_string("image/*")?;
            let is_picture = env
                .call_method(
                    &description,
                    jni_str!("hasMimeType"),
                    jni_sig!((java.lang.String) -> boolean),
                    &[JValue::Object(&kind)],
                )?
                .z()?;
            if is_picture {
                let why = "a picture does not cross from this phone".to_owned();
                return Ok(if pictures { Err(why) } else { Ok(None) });
            }
            copied(env, activity, board).map(Ok)
        });
        match read {
            None => Ok(None),
            Some(Ok(read)) => read.map_err(Unread::Unfit),
            Some(Err(err)) => Err(Unread::Unfit(err.to_string())),
        }
    }

    /// Whether the program that copied it wants it left alone.
    fn is_sensitive(env: &mut Env<'_>, description: &JObject<'_>) -> Outcome<bool> {
        let extras = env
            .call_method(
                description,
                jni_str!("getExtras"),
                jni_sig!(() -> android.os.PersistableBundle),
                &[],
            )?
            .l()?;
        if extras.is_null() {
            return Ok(false);
        }
        let name = env.new_string(SENSITIVE)?;
        env.call_method(
            &extras,
            jni_str!("getBoolean"),
            jni_sig!((java.lang.String, boolean) -> boolean),
            &[JValue::Object(&name), JValue::Bool(false)],
        )?
        .z()
    }

    /// `ClipDescription.EXTRA_IS_SENSITIVE`, which a phone older than the name passes over.
    const SENSITIVE: &str = "android.content.extra.IS_SENSITIVE";

    fn copied(
        env: &mut Env<'_>,
        activity: &JObject<'_>,
        board: &JObject<'_>,
    ) -> Outcome<Option<Copied>> {
        let clip = env
            .call_method(
                board,
                jni_str!("getPrimaryClip"),
                jni_sig!(() -> android.content.ClipData),
                &[],
            )?
            .l()?;
        if clip.is_null()
            || env
                .call_method(&clip, jni_str!("getItemCount"), jni_sig!(() -> int), &[])?
                .i()?
                == 0
        {
            return Ok(None);
        }
        let item = env
            .call_method(
                &clip,
                jni_str!("getItemAt"),
                jni_sig!((int) -> android.content.ClipData::Item),
                &[JValue::Int(0)],
            )?
            .l()?;
        let text = env
            .call_method(
                &item,
                jni_str!("coerceToText"),
                jni_sig!((android.content.Context) -> java.lang.CharSequence),
                &[JValue::Object(activity)],
            )?
            .l()?;
        let text = written(env, &text)?;
        if text.is_empty() {
            return Ok(None);
        }
        let html = env
            .call_method(
                &item,
                jni_str!("getHtmlText"),
                jni_sig!(() -> java.lang.String),
                &[],
            )?
            .l()?;
        let html = written(env, &html)?;
        Ok(Some(if html.is_empty() {
            Copied::Text(text)
        } else {
            Copied::Formatted { html, text }
        }))
    }

    /// What a `CharSequence` says, nothing where there is none.
    fn written(env: &mut Env<'_>, words: &JObject<'_>) -> Outcome<String> {
        if words.is_null() {
            return Ok(String::new());
        }
        let words = env
            .call_method(
                words,
                jni_str!("toString"),
                jni_sig!(() -> java.lang.String),
                &[],
            )?
            .l()?;
        env.cast_local::<JString<'_>>(words)?.try_to_string(env)
    }

    pub fn write(copy: &Copied, secret: bool) -> Result<(), String> {
        let (text, html) = match copy {
            Copied::Text(text) => (text, None),
            Copied::Formatted { html, text } => (text, Some(html)),
            Copied::Picture(_) => return Err("this phone's clipboard takes no pictures".to_owned()),
            Copied::Files(_) => return Err("a phone's clipboard takes no files".to_owned()),
        };
        let put = with(|env, _, board| {
            let label = env.new_string("Selkies")?;
            let text = env.new_string(text)?;
            let clip = if let Some(html) = html {
                let html = env.new_string(html)?;
                env.call_static_method(
                    jni_str!("android/content/ClipData"),
                    jni_str!("newHtmlText"),
                    jni_sig!((java.lang.CharSequence, java.lang.CharSequence, java.lang.String) -> android.content.ClipData),
                    &[
                        JValue::Object(&label),
                        JValue::Object(&text),
                        JValue::Object(&html),
                    ],
                )?
            } else {
                env.call_static_method(
                    jni_str!("android/content/ClipData"),
                    jni_str!("newPlainText"),
                    jni_sig!((java.lang.CharSequence, java.lang.CharSequence) -> android.content.ClipData),
                    &[JValue::Object(&label), JValue::Object(&text)],
                )?
            }
            .l()?;
            if secret {
                keep_out_of_sight(env, &clip)?;
            }
            env.call_method(
                board,
                jni_str!("setPrimaryClip"),
                jni_sig!((android.content.ClipData) -> void),
                &[JValue::Object(&clip)],
            )?;
            Ok(())
        });
        match put {
            Some(put) => put.map_err(|err| err.to_string()),
            None => Err("the program is not on the screen".to_owned()),
        }
    }

    /// Has the phone show nothing of `clip` as it is copied.
    fn keep_out_of_sight(env: &mut Env<'_>, clip: &JObject<'_>) -> Outcome<()> {
        let extras = env.new_object(
            jni_str!("android/os/PersistableBundle"),
            jni_sig!(() -> void),
            &[],
        )?;
        let name = env.new_string(SENSITIVE)?;
        env.call_method(
            &extras,
            jni_str!("putBoolean"),
            jni_sig!((java.lang.String, boolean) -> void),
            &[JValue::Object(&name), JValue::Bool(true)],
        )?;
        let description = env
            .call_method(
                clip,
                jni_str!("getDescription"),
                jni_sig!(() -> android.content.ClipDescription),
                &[],
            )?
            .l()?;
        env.call_method(
            &description,
            jni_str!("setExtras"),
            jni_sig!((android.os.PersistableBundle) -> void),
            &[JValue::Object(&extras)],
        )?;
        Ok(())
    }

    pub fn clear() {
        let cleared = with(|env, _, board| {
            env.call_method(
                board,
                jni_str!("clearPrimaryClip"),
                jni_sig!(() -> void),
                &[],
            )?;
            Ok(())
        });
        if let Some(Err(err)) = cleared {
            log::warn!(target: "clipboard", "the clipboard keeps what it has: {err}");
        }
    }
}
