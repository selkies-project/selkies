/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What Android's user has to allow the program while it runs.
//!
//! The system asks the user in a window of its own over the program's, and tells the answer to a
//! method of the activity that `NativeActivity` leaves empty. So the program looks: the thing is
//! allowed, or the program has the focus back and it is not. A user who said no twice is not asked
//! again, which looks the same.

use std::time::{Duration, Instant};

/// How often the system is looked at while its user is being asked.
pub const LOOK: Duration = Duration::from_millis(250);
/// How long the program has the focus after it asked before that is a no: the system's window takes
/// a moment to come.
const NO: Duration = Duration::from_secs(2);

/// Where a permission stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stand {
    /// The user allows it.
    Given,
    /// The user is being asked.
    Asked,
    /// The user does not allow it. Whoever looks once more asks once more.
    Refused,
}

/// One permission, by the system's name for it.
#[derive(Debug)]
pub struct Permission {
    name: &'static str,
    given: bool,
    /// Since when the program has the focus and no answer, once it asked.
    asked: Option<Instant>,
    looked: Option<Instant>,
}

impl Permission {
    /// The microphone.
    pub const fn microphone() -> Self {
        Self::of("android.permission.RECORD_AUDIO")
    }

    /// The camera.
    #[cfg(target_os = "android")]
    pub const fn camera() -> Self {
        Self::of("android.permission.CAMERA")
    }

    /// The folder of downloads, up to Android 10.
    #[cfg(target_os = "android")]
    pub const fn files() -> Self {
        Self::of("android.permission.WRITE_EXTERNAL_STORAGE")
    }

    const fn of(name: &'static str) -> Self {
        Self {
            name,
            given: false,
            asked: None,
            looked: None,
        }
    }

    /// Asks the user where that was not done, and says how it stands.
    #[cfg(target_os = "android")]
    pub fn look(&mut self, now: Instant) -> Stand {
        self.look_with(now, |name, ask| {
            android::stands(name, ask).unwrap_or_else(|err| {
                log::warn!(target: "desktop", "{name} cannot be asked for: {err}");
                (false, true)
            })
        })
    }

    /// Looks through `system`, which is told whether to ask, and says whether the thing is allowed
    /// and whether the program has the focus.
    fn look_with(
        &mut self,
        now: Instant,
        system: impl FnOnce(&'static str, bool) -> (bool, bool),
    ) -> Stand {
        // It is not taken away from a program that runs: the system ends the program.
        if self.given {
            return Stand::Given;
        }
        if self.looked.is_some_and(|at| now.duration_since(at) < LOOK) {
            return Stand::Asked;
        }
        self.looked = Some(now);
        let (given, focused) = system(self.name, self.asked.is_none());
        self.given = given;
        if given {
            return Stand::Given;
        }
        let since = *self.asked.get_or_insert(now);
        if !focused {
            self.asked = Some(now);
        } else if now.duration_since(since) >= NO {
            (self.asked, self.looked) = (None, None);
            return Stand::Refused;
        }
        Stand::Asked
    }
}

#[cfg(target_os = "android")]
mod android {
    use jni::objects::{JObject, JString, JValue};
    use jni::refs::Global;
    use jni::{jni_sig, jni_str};

    use crate::surface;

    /// Whether `name` is allowed and the activity has the focus; has the system ask for it where it
    /// is not allowed and `ask` says so.
    pub fn stands(name: &str, ask: bool) -> jni::errors::Result<(bool, bool)> {
        let Some(app) = surface::activity() else {
            // Between two activities: neither a yes nor a no.
            return Ok((false, false));
        };
        surface::with_env(&app, |env| {
            let activity: jni::sys::jobject = app.activity_as_ptr().cast();
            // SAFETY: a global reference to the activity, which `app` holds.
            let activity = unsafe { env.as_cast_raw::<Global<JObject<'_>>>(&activity)? };
            let name = env.new_string(name)?;
            // PackageManager.PERMISSION_GRANTED is 0
            let given = env
                .call_method(
                    activity.as_ref(),
                    jni_str!("checkSelfPermission"),
                    jni_sig!((java.lang.String) -> int),
                    &[JValue::Object(&name)],
                )?
                .i()?
                == 0;
            if !given && ask {
                let names = env.new_object_type_array::<JString<'_>>(1, &name)?;
                env.call_method(
                    activity.as_ref(),
                    jni_str!("requestPermissions"),
                    jni_sig!((java.lang.String[], int) -> void),
                    &[JValue::Object(&names), JValue::Int(1)],
                )?;
            }
            let focused = env
                .call_method(
                    activity.as_ref(),
                    jni_str!("hasWindowFocus"),
                    jni_sig!(() -> boolean),
                    &[],
                )?
                .z()?;
            Ok((given, focused))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks every half second, with what the system says each time, and returns each stand and
    /// how often the user was asked.
    fn looks(said: &[(bool, bool)]) -> (Vec<Stand>, usize) {
        let (mut permission, start) = (Permission::microphone(), Instant::now());
        let mut asked = 0;
        let stands = said.iter().zip(0_u32..).map(|(said, turn)| {
            permission.look_with(start + turn * Duration::from_millis(500), |_, ask| {
                asked += usize::from(ask && !said.0);
                *said
            })
        });
        (stands.collect(), asked)
    }

    #[test]
    fn a_question_is_answered_once_the_focus_is_back() {
        use Stand::{Asked, Given, Refused};
        let (here, over) = ((false, true), (false, false));
        let yes = (true, true);
        assert_eq!(looks(&[yes, here]), (vec![Given, Given], 0));
        assert_eq!(
            looks(&[here, over, over, over, over, over, over, yes]).0,
            [Asked, Asked, Asked, Asked, Asked, Asked, Asked, Given]
        );
        // A no, or a system that does not even ask: two seconds with the focus.
        let (stands, asked) = looks(&[here, over, here, here, here, here, here, here]);
        assert_eq!(
            stands,
            [Asked, Asked, Asked, Asked, Asked, Refused, Asked, Asked]
        );
        assert_eq!(asked, 2);
    }
}
