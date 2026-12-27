/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What the server says of seamless mode in its `windows` messages: whether the frames carry the
//! masks that cut the session's windows out of the picture ([`crate::chop`]), and a mask that comes
//! by itself.

use serde::Deserialize;

use crate::chop::ChopMask;

/// One `windows` message.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Message {
    Chop { available: bool },
    Mask { after: u16, data: String },
    Unavailable { reason: String },
}

/// The mask a control message tells of by itself, as no frame came to carry it, and the frame
/// after which it is the picture's; `None` for every other message.
#[must_use]
pub fn late_mask(text: &str) -> Option<(u16, ChopMask)> {
    use base64::Engine as _;
    #[derive(Deserialize)]
    struct System {
        action: String,
    }
    let json = text.strip_prefix("system,")?;
    // Most of what comes is something else, and long.
    if !json.contains("windows,") || !json.contains("mask") {
        return None;
    }
    let system: System = serde_json::from_str(json).ok()?;
    let Ok(Message::Mask { after, data }) =
        serde_json::from_str(system.action.strip_prefix("windows,")?)
    else {
        return None;
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(data);
    let mask = bytes
        .map_err(|e| e.to_string())
        .and_then(|bytes| ChopMask::decode(&bytes));
    match mask {
        Ok(mask) => Some((after, mask)),
        Err(error) => {
            log::warn!(target: "decode", "a mask is not understood: {error}");
            None
        }
    }
}

/// What the server answers to seamless mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Whether the frames carry masks from now on.
    Masks(bool),
    /// The mode is not to be had; the server's key for why.
    Unavailable(String),
}

/// Reads the JSON of one `windows` message; `None` for a mask, which is the picture's and taken
/// ahead of this ([`late_mask`]).
///
/// # Errors
///
/// Returns the parser's words for a message that is none.
pub fn answer(json: &str) -> Result<Option<Answer>, String> {
    let message = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(match message {
        Message::Chop { available } => Some(Answer::Masks(available)),
        Message::Mask { .. } => None,
        Message::Unavailable { reason } => Some(Answer::Unavailable(reason)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mask_is_told_by_itself() {
        use base64::Engine as _;
        let mask = ChopMask::from_rects(640, 360, &[(10, 20, 30, 40)]);
        let told = |bytes: &[u8]| {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            let action = format!(r#"windows,{{"kind":"mask","after":7,"data":"{data}"}}"#);
            format!("system,{}", serde_json::json!({ "action": action }))
        };
        let bytes = mask.encode().unwrap();
        assert_eq!(late_mask(&told(&bytes)), Some((7, mask)));
        assert_eq!(late_mask(&told(&bytes[1..])), None);
        assert_eq!(
            late_mask(r#"system,{"action":"apps_state,windows,mask"}"#),
            None
        );
        let chop = r#"windows,{"kind":"chop","available":true,"x":"mask"}"#;
        let chop = format!("system,{}", serde_json::json!({ "action": chop }));
        assert_eq!(late_mask(&chop), None);
    }

    #[test]
    fn an_answer_is_told_from_a_mask_and_from_what_is_none() {
        for (json, told) in [
            (
                r#"{"kind":"chop","available":true}"#,
                Some(Answer::Masks(true)),
            ),
            (r#"{"kind":"mask","after":7,"data":""}"#, None),
            (
                r#"{"kind":"unavailable","reason":"viewer"}"#,
                Some(Answer::Unavailable("viewer".into())),
            ),
        ] {
            assert_eq!(answer(json), Ok(told), "{json}");
        }
        assert!(answer(r#"{"kind":"full","windows":[]}"#).is_err());
    }
}
