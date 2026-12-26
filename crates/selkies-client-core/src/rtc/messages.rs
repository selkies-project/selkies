/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a WebRTC session's data channel and tracks carry, as the messages of a WebSockets session.
//!
//! The server answers a page's verbs with typed JSON on the data channel, where it answers with verbs
//! on a WebSocket, and sends its picture and its sound as RTP. [`verbs`], [`picture`] and [`sound`]
//! turn each into the message the WebSocket would have brought, so that one session reads both.

use bytes::{BufMut, Bytes, BytesMut};
use selkies_rtc::rtp::ReceivedFrame;
use selkies_rtc::rtp::codecs::{self, Codec};
use serde_json::{Map, Value, json};

use crate::types::{EncodedVideoFrame, VideoCodec};
use crate::ws::protocol::{AUDIO_QUIET, OPCODE_AUDIO, encode_video_frame};

/// The longest part of a clipboard payload a message holds, in base64.
const CLIPBOARD_PART: usize = 1 << 20;

fn text<'a>(data: &'a Value, key: &str) -> &'a str {
    data.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// What stands ahead of a clipboard payload that answers a request or holds a secret.
fn marks(data: &Value, out: &mut Vec<String>) {
    if let Some(id) = data.get("reply_to").and_then(Value::as_str) {
        out.push(format!("clipboard_reply,{id}"));
    }
    if data.get("secret").and_then(Value::as_bool) == Some(true) {
        out.push("clipboard_secret".to_owned());
    }
}

/// An action of the session's, which the WebSocket has verbs for.
fn action(action: &str) -> String {
    let (name, rest) = action.split_once(',').unwrap_or((action, ""));
    match name {
        "mk_access" => format!("MK_ACCESS,{rest}"),
        "auth_success" => format!("AUTH_SUCCESS,{rest}"),
        "role_update" => format!("ROLE_UPDATE,{rest}"),
        "capture_demand" => format!("CAPTURE_DEMAND {}", rest.replace(',', " ")),
        "resolution" => {
            let size = rest.split_once('x');
            let size =
                size.and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)));
            size.map_or_else(
                || format!("system,{}", json!({ "action": action })),
                |(width, height)| {
                    json!({"type": "stream_resolution", "width": width, "height": height})
                        .to_string()
                },
            )
        }
        _ => format!("system,{}", json!({ "action": action })),
    }
}

/// The verbs a typed message of the data channel stands for, none for one that is no message.
pub fn verbs(message: &str) -> Vec<String> {
    let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(message) else {
        return Vec::new();
    };
    let kind = message.remove("type");
    let kind = kind.as_ref().and_then(Value::as_str).unwrap_or_default();
    let data = message.remove("data").unwrap_or(Value::Null);
    let mut out = Vec::new();
    match kind {
        "" => {}
        "cursor" => out.push(format!("cursor,{data}")),
        "system" => out.push(action(text(&data, "action"))),
        "display_config_update" => out.push(format!("DISPLAY_CONFIG_UPDATE,{data}")),
        "stream_info" => out.push(json!({"type": kind, "info": data}).to_string()),
        "stream_stats" => out.push(json!({"type": kind, "stats": data}).to_string()),
        "clipboard-msg" => {
            marks(&data, &mut out);
            let content = text(&data, "content");
            if data.get("is_binary_data").and_then(Value::as_bool) == Some(true) {
                out.push(format!(
                    "clipboard_binary,{},{content}",
                    text(&data, "mime_type")
                ));
            } else {
                out.push(format!("clipboard,{content}"));
            }
        }
        "clipboard-msg-start" => {
            marks(&data, &mut out);
            let size = data.get("total_size").and_then(Value::as_u64).unwrap_or(0);
            out.push(format!(
                "clipboard_start,{},{size}",
                text(&data, "mime_type")
            ));
        }
        "clipboard-msg-data" => {
            let content = text(&data, "content");
            if content.len() <= CLIPBOARD_PART {
                out.push(format!("clipboard_data,{content}"));
            }
        }
        "clipboard-msg-end" => out.push("clipboard_finish".to_owned()),
        _ => {
            let mut whole = match data {
                Value::Object(data) => data,
                Value::Null => Map::new(),
                data => Map::from_iter([("data".to_owned(), data)]),
            };
            whole.insert("type".to_owned(), Value::from(kind));
            out.push(Value::Object(whole).to_string());
        }
    }
    out
}

/// Whether the settings a message tells name a trouble of the machine whose picture the session
/// shows; `None` for a message that tells none.
pub fn machine_away(message: &str) -> Option<bool> {
    if !message.contains("server_settings") {
        return None;
    }
    let message: Value = serde_json::from_str(message).ok()?;
    if message.get("type").and_then(Value::as_str) != Some("server_settings") {
        return None;
    }
    let trouble = message.pointer("/data/machine_trouble/value");
    Some(trouble.is_some_and(Value::is_string))
}

/// What the data channel is told in place of a verb, which is mostly the verb itself.
#[derive(Debug, PartialEq, Eq)]
pub enum Said {
    Verb(String),
    /// The server is asked for a key frame over RTCP.
    Keyframe,
    /// Said by the transport itself: acknowledgments, and what only a WebSocket can do.
    Nothing,
}

pub fn said(verb: String) -> Said {
    let name = verb.split([',', ' ']).next().unwrap_or_default();
    match name {
        "CLIENT_FRAME_ACK" | "LOST_FRAME" | "DECODE_PACE" | "_ping" | "_pong" | "_frag"
        | "_pad" | "_audio" => Said::Nothing,
        "REQUEST_KEYFRAME" => Said::Keyframe,
        _ => Said::Verb(verb),
    }
}

/// A frame of the video track as the WebSocket's message; `None` for what is no picture.
pub fn picture(frame: &ReceivedFrame, frame_id: u16) -> Option<Bytes> {
    let codec = match frame.codec {
        Codec::H264 => VideoCodec::H264,
        Codec::H265 => VideoCodec::H265,
        Codec::Vp8 => VideoCodec::Vp8,
        Codec::Vp9 => VideoCodec::Vp9,
        Codec::Av1 => VideoCodec::Av1,
        _ => return None,
    };
    encode_video_frame(&EncodedVideoFrame {
        codec,
        is_keyframe: codecs::is_keyframe(frame.codec, &frame.data),
        is_anchor: false,
        frame_id,
        stripe_y: 0,
        // The picture says its own size.
        width: 0,
        height: 0,
        reference_frame_id: frame_id.wrapping_sub(1),
        payload: frame.data.clone(),
        chop: None,
    })
    .ok()
}

/// The mark of a pause in the sound, as the WebSocket carries it.
pub const PAUSE: [u8; 2] = [OPCODE_AUDIO, AUDIO_QUIET];

/// The Opus of an audio packet itself, behind the redundant blocks where it is RED.
fn primary(frame: &ReceivedFrame) -> Option<&[u8]> {
    let mut data = &frame.data[..];
    if frame.codec != Codec::Red {
        return Some(data);
    }
    let mut before = 0;
    while let [flag, _, high, low, rest @ ..] = data
        && flag & 0x80 != 0
    {
        before += usize::from(high & 3) << 8 | usize::from(*low);
        data = rest;
    }
    data.get(1 + before..)
}

/// Tells the pauses of the server, which sends nothing while it is silent and says so over the
/// WebSocket alone, from packets that were lost: the numbers of the packets go on over a pause, and
/// their time does not.
#[derive(Debug, Default)]
pub struct Pauses {
    /// The number and the time the next packet has where nothing is missing, and the length of the
    /// last one.
    next: Option<(u16, u32, u32)>,
}

impl Pauses {
    /// Whether the server paused before `frame`, the packet of this `number`.
    pub fn before(&mut self, number: u16, frame: &ReceivedFrame) -> bool {
        let at = frame.rtp_timestamp;
        let length = primary(frame).and_then(samples);
        let next = length.map(|long| (number.wrapping_add(1), at.wrapping_add(long), long));
        let Some((due, due_at, long)) = std::mem::replace(&mut self.next, next) else {
            return false;
        };
        let lost = u32::from(number.wrapping_sub(due)) * long;
        at.wrapping_sub(due_at).cast_signed() > lost.cast_signed()
    }
}

/// A packet of the audio track as the WebSocket's message: RED behind the count of its redundant
/// blocks and its time, its own block headers as they came. Opus alone goes as RED too, behind an
/// empty block, since only that form carries the time by which a lost packet is known.
pub fn sound(frame: &ReceivedFrame) -> Option<Bytes> {
    let data = &frame.data;
    let mut out = BytesMut::with_capacity(11 + data.len());
    out.put_u8(OPCODE_AUDIO);
    if frame.codec != Codec::Red {
        // One block, a sample before the packet and 0 bytes long, then the packet's own header.
        out.put_u8(1);
        out.put_u32(frame.rtp_timestamp);
        out.put_slice(&[0x80, 0, 1 << 2, 0, 0]);
        out.put_slice(data);
        return Some(out.freeze());
    }
    let headers = data
        .chunks(4)
        .take_while(|head| head.len() == 4 && head[0] & 0x80 != 0);
    let count = headers.count();
    let blocks = u8::try_from(count).ok().filter(|count| *count < 128)?;
    let last = data.get(4 * count).filter(|head| *head & 0x80 == 0)?;
    debug_assert!(last & 0x80 == 0);
    out.put_u8(blocks);
    if blocks == 0 {
        out.put_slice(&data[1..]);
    } else {
        out.put_u32(frame.rtp_timestamp);
        out.put_slice(data);
    }
    Some(out.freeze())
}

/// How many samples at 48 kHz an Opus packet holds (RFC 6716, 3.1), none for one that is no packet.
pub fn samples(opus: &[u8]) -> Option<u32> {
    let toc = *opus.first()?;
    let config = u32::from(toc >> 3);
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][config as usize & 3],
        12..=15 => [480, 960][config as usize & 1],
        _ => 120 << (config & 3),
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*opus.get(1)? & 0x3f),
    };
    Some(frame * frames).filter(|samples| (1..=5760).contains(samples))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    use super::*;
    use crate::ws::protocol::{
        AudioRedExtractor, ParsedBinaryFrame, ServerControlAction, parse_binary_frame,
        parse_server_control,
    };

    fn decoded(content: &str) -> Vec<u8> {
        BASE64.decode(content).expect("base64")
    }

    fn encoded(text: &str) -> String {
        BASE64.encode(text)
    }

    fn one(message: &Value) -> ServerControlAction {
        let verbs = verbs(&message.to_string());
        assert_eq!(verbs.len(), 1, "{verbs:?}");
        parse_server_control(&verbs[0])
    }

    #[test]
    fn typed_messages_are_read_as_the_verbs_they_stand_for() {
        let settings =
            json!({"type": "server_settings", "data": {"settings": {"mode": {"value": "webrtc"}}}});
        assert!(
            matches!(one(&settings), ServerControlAction::ServerSettings(map) if map.contains_key("mode"))
        );
        let cursor = json!({"type": "cursor", "data": {"curdata": "", "handle": 3}});
        assert!(
            matches!(one(&cursor), ServerControlAction::CursorUpdate(text) if text.contains("handle"))
        );
        let demand = json!({"type": "system", "data": {"action": "capture_demand,microphone,1"}});
        assert_eq!(verbs(&demand.to_string()), ["CAPTURE_DEMAND microphone 1"]);
        let size = json!({"type": "system", "data": {"action": "resolution,1280x720"}});
        assert!(matches!(
            one(&size),
            ServerControlAction::StreamResolution {
                width: 1280,
                height: 720,
                ..
            }
        ));
        let copied = json!({"type": "clipboard-msg", "data": {"content": encoded("copied"), "mime_type": "text/plain", "is_binary_data": false}});
        let copied = verbs(&copied.to_string());
        assert_eq!(copied, [format!("clipboard,{}", encoded("copied"))]);
        let secret = json!({"type": "clipboard-msg", "data": {"content": encoded("x"), "secret": true, "reply_to": "7"}});
        let secret = verbs(&secret.to_string());
        assert_eq!(secret[..2], ["clipboard_reply,7", "clipboard_secret"]);
        assert_eq!(decoded(secret[2].trim_start_matches("clipboard,")), b"x");
        for nonsense in ["", "[]", "{}", "{\"type\":5}", "null", "{\"data\":1}"] {
            assert_eq!(verbs(nonsense), [""; 0], "{nonsense}");
        }
    }

    #[test]
    fn a_long_clipboard_comes_in_its_parts() {
        let parts = [
            json!({"type": "clipboard-msg-start", "data": {"mime_type": "text/html", "total_size": 9}}),
            json!({"type": "clipboard-msg-data", "data": {"content": "QUJD"}}),
            json!({"type": "clipboard-msg-end", "data": {}}),
        ];
        let verbs: Vec<_> = parts
            .iter()
            .flat_map(|part| verbs(&part.to_string()))
            .collect();
        assert_eq!(
            verbs,
            [
                "clipboard_start,text/html,9",
                "clipboard_data,QUJD",
                "clipboard_finish"
            ]
        );
    }

    #[test]
    fn what_only_a_websocket_does_is_not_said() {
        assert_eq!(said("CLIENT_FRAME_ACK 3 0.0 1.0 4".into()), Said::Nothing);
        assert_eq!(said("_ping,1".into()), Said::Nothing);
        assert_eq!(said("REQUEST_KEYFRAME".into()), Said::Keyframe);
        assert_eq!(said("kd,65,0".into()), Said::Verb("kd,65,0".into()));
    }

    fn received(codec: Codec, data: &[u8]) -> ReceivedFrame {
        ReceivedFrame {
            codec,
            data: Bytes::copy_from_slice(data),
            rtp_timestamp: 48_000,
            timestamp: 0,
            ssrc: 1,
        }
    }

    #[test]
    fn sound_is_read_as_the_websockets() {
        let read = |frame: &ReceivedFrame| {
            let message = sound(frame)?;
            match parse_binary_frame(message, &mut AudioRedExtractor::new()) {
                Ok(ParsedBinaryFrame::Audio(packets)) => Some(packets),
                _ => None,
            }
        };
        let plain = read(&received(Codec::Opus, &[0xf8, 1, 2])).expect("read");
        assert_eq!(plain[0].data, [0xf8, 1, 2][..]);
        assert_eq!((plain.len(), plain[0].timestamp), (1, Some(48_000)));
        // One redundant block of two bytes, 960 samples before the primary's three.
        let red = [
            0x80 | 111,
            (960u16 >> 6) as u8,
            ((960u16 & 0x3f) << 2) as u8,
            2,
            111,
            9,
            9,
            7,
            7,
            7,
        ];
        let red = read(&received(Codec::Red, &red)).expect("read");
        assert_eq!(red.last().expect("a primary").data, [7, 7, 7][..]);
        for bad in [&[][..], &[0x80], &[0x80, 0, 0, 1], &[0xff; 40]] {
            assert!(sound(&received(Codec::Red, bad)).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_settings_say_whether_the_machine_shown_is_away() {
        let said = |data: Value| {
            machine_away(&json!({"type": "server_settings", "data": data}).to_string())
        };
        assert_eq!(
            said(json!({"machine_trouble": {"value": "away"}})),
            Some(true)
        );
        assert_eq!(said(json!({"framerate": {"value": 60}})), Some(false));
        let other = json!({"type": "clipboard-msg", "data": {"content": "server_settings"}});
        assert_eq!(machine_away(&other.to_string()), None);
    }

    #[test]
    fn a_pause_is_told_from_lost_packets() {
        // Packets of 20 ms, as plain Opus and as RED behind a block of two bytes.
        let red = [0x80 | 111, 15, 0, 2, 111, 9, 9, 0xf8, 7];
        for (codec, data) in [(Codec::Opus, &[0xf8, 1][..]), (Codec::Red, &red)] {
            let mut pauses = Pauses::default();
            let mut before = |number: u16, packets: u32| {
                let mut frame = received(codec, data);
                frame.rtp_timestamp = 0xffff_f000u32.wrapping_add(packets * 960);
                pauses.before(number, &frame)
            };
            assert!(!before(65_534, 0), "the first says nothing");
            assert!(!before(65_535, 1));
            assert!(before(0, 60), "none missing, and later than due");
            assert!(!before(2, 62), "one lost");
            assert!(before(5, 90), "two lost, and a pause");
            assert!(!before(6, 3), "the sender started over");
        }
        let mut pauses = Pauses::default();
        assert!(!pauses.before(1, &received(Codec::Red, &[0x80, 0])));
        assert!(!pauses.before(9, &received(Codec::Opus, &[0xf8])));
    }

    #[test]
    fn an_opus_packet_says_how_long_it_is() {
        assert_eq!(samples(&[0b1111_1000]), Some(960), "20 ms, CELT");
        assert_eq!(samples(&[0b0000_1001]), Some(1920), "two of 20 ms, SILK");
        assert_eq!(samples(&[0b1110_0011, 5]), Some(600), "five of 2.5 ms");
        assert_eq!(samples(&[]), None);
        assert_eq!(samples(&[0b1111_1011, 63]), None, "over 120 ms");
    }
}
