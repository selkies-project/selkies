/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a session may do with the computer its user sits at.
//!
//! Of most settings a server may lock the value, and the user's own does not count. That is right for
//! what the server does, and wrong for what touches this device: its clipboard, its files, its camera
//! and microphone. There a thing happens only where the server allows it and the user wants it, so
//! that a server's word, whatever it says, only ever takes something away.

use selkies_ui::settings::{ServerSettingState, SettingsStore};
use serde_json::Value;

/// Something of this device's that a session may be given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Own {
    /// The user's switch for it, which the server has a setting for as well.
    switch: &'static str,
    /// What else the server says no to it with.
    policies: &'static [&'static str],
    /// Whether it is wanted where neither the user nor the server has said.
    begins: bool,
}

/// This device's copies go to the session.
pub const COPIES_OUT: Own = Own {
    switch: "clipboard_send",
    policies: &["clipboard_enabled", "clipboard_in_enabled"],
    begins: true,
};
/// The session's copies come to this device.
pub const COPIES_IN: Own = Own {
    switch: "clipboard_receive",
    policies: &["clipboard_enabled", "clipboard_out_enabled"],
    begins: true,
};
/// Copies cross by themselves, and not only when asked.
pub const COPIES_BY_THEMSELVES: Own = Own {
    switch: "clipboard_seamless",
    policies: &[],
    begins: true,
};
/// Pictures are among the copies.
pub const COPIED_PICTURES: Own = Own {
    switch: "enable_binary_clipboard",
    policies: &[],
    begins: false,
};
/// Printed documents come to this device by themselves.
pub const PRINTS: Own = Own {
    switch: "print_auto",
    policies: &["printing_enabled"],
    begins: true,
};
/// The camera, whose user turns it on anew in each session.
pub const CAMERA: Own = Own {
    switch: "webcam_enabled",
    policies: &["enable_webcam"],
    begins: false,
};
/// The microphone, whose user turns it on anew in each session.
pub const MICROPHONE: Own = Own {
    switch: "microphone_enabled",
    policies: &["enable_mic"],
    begins: false,
};
/// The MIDI devices, which a server's word never turns on: only their user's switch does.
pub const MIDI: Own = Own {
    switch: "midi_enabled",
    policies: &[],
    begins: false,
};

/// Whether a server that says `state` of a switch leaves its user the choice to have it on.
fn leaves_on(state: &ServerSettingState) -> bool {
    let off = state.locked && state.value == Value::Bool(false);
    !off && state.accepts(&Value::Bool(true))
}

impl Own {
    /// The user's switch for it.
    #[must_use]
    pub const fn switch(self) -> &'static str {
        self.switch
    }

    /// Whether the server allows it.
    #[must_use]
    pub fn allowed(self, settings: &SettingsStore) -> bool {
        self.policies
            .iter()
            .all(|key| settings.policy_flag(key, true))
            && settings.server_setting(self.switch).is_none_or(leaves_on)
    }

    /// Whether the user wants it: by the user's own word, and where there is none as the server has
    /// it begin.
    #[must_use]
    pub fn wanted(self, settings: &SettingsStore) -> bool {
        let own = settings
            .client_override(self.switch)
            .and_then(Value::as_bool);
        own.unwrap_or_else(|| settings.policy_flag(self.switch, self.begins))
    }

    /// Whether it happens.
    #[must_use]
    pub fn granted(self, settings: &SettingsStore) -> bool {
        self.allowed(settings) && self.wanted(settings)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    /// A store with what a server says of `key`, and what the user picked of the switch.
    fn store(said: &[(&str, Value)], own: Option<(&str, bool)>) -> SettingsStore {
        let mut settings = SettingsStore::new();
        let said = said.iter().map(|(key, state)| {
            let state = serde_json::from_value(state.clone()).expect("a setting");
            ((*key).to_owned(), state)
        });
        settings.apply_server_settings(said.collect::<BTreeMap<_, _>>());
        if let Some((key, on)) = own {
            settings.set_client_override(key, json!(on), true);
        }
        settings
    }

    #[test]
    fn a_server_takes_away_and_never_gives() {
        let on = json!({"value": true});
        let off = json!({"value": false});
        let locked_on = json!({"value": true, "locked": true});
        let locked_off = json!({"value": false, "locked": true});
        let only_on = json!({"value": true, "allowed": [true]});
        let only_off = json!({"value": false, "allowed": [false]});
        // What the server says, and what comes of it where the user said on, off, and nothing.
        let table = [
            (&on, [true, false, true]),
            (&off, [true, false, false]),
            (&locked_on, [true, false, true]),
            (&locked_off, [false, false, false]),
            (&only_on, [true, false, true]),
            (&only_off, [false, false, false]),
        ];
        let owns = [
            COPIES_OUT,
            COPIES_IN,
            COPIES_BY_THEMSELVES,
            COPIED_PICTURES,
            PRINTS,
            CAMERA,
            MICROPHONE,
        ];
        for own in owns {
            for (said, comes) in &table {
                for (word, comes) in [Some(true), Some(false), None].into_iter().zip(comes) {
                    let said = [(own.switch, (*said).clone())];
                    let settings = store(&said, word.map(|on| (own.switch, on)));
                    let case = format!("{said:?}, the user says {word:?}");
                    assert_eq!(own.granted(&settings), *comes, "{case}");
                }
            }
            for policy in own.policies {
                let settings = store(&[(policy, off.clone())], Some((own.switch, true)));
                assert!(!own.granted(&settings), "{policy}");
                let settings = store(&[(policy, locked_on.clone())], Some((own.switch, false)));
                assert!(!own.granted(&settings), "{policy}");
            }
            assert_eq!(own.granted(&store(&[], None)), own.begins, "nothing said");
        }
    }
}
