/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Keeping a session to the formats this device's decoders show.
//!
//! A decoder that lacks a stream's format shows nothing of it rather than a worse picture, so a
//! native program says what its decoders show ([`Playable`]) and [`UiState::settle_stream`] holds
//! the settings to that: ten bits go first and then full color, which keep the codec, and only then
//! another encoder is asked for. The order of encoders is the web page's (`nextRung` in
//! `selkies-ws-core.ts`): those the server has a graphics card for, the most efficient first, then
//! the others by the time their encoders take, JPEG last. In a browser the page settles this itself
//! and [`Device::playable`] is `None`.
//!
//! [`Device::playable`]: crate::state::Device::playable

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::contract::{SessionRole, TransportKind};
use crate::rules::{Backends, codec};
use crate::state::UiState;

/// The codecs with a 4:4:4 form the server encodes.
const FULL_COLOR: [&str; 3] = ["h264", "h265", "vp9"];
/// The codecs with a 10-bit form the server encodes.
const TEN_BIT: [&str; 4] = ["h264", "h265", "vp9", "av1"];
/// The encoders by the time a frame takes in software.
const SOFTWARE_ORDER: [&str; 6] = ["h264enc", "av1enc", "vp8enc", "h265enc", "vp9enc", "jpeg"];
/// The encoders by what they make of a bit, which counts where a graphics card has them.
const HARDWARE_ORDER: [&str; 5] = ["av1enc", "h265enc", "vp9enc", "h264enc", "vp8enc"];

/// The format of a stream, its codec as the server's tables name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    pub codec: String,
    pub full_color: bool,
    pub ten_bit: bool,
}

/// What this device shows, and what a session has taught of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playable {
    /// The formats its decoders showed when they were asked.
    pub formats: Vec<Format>,
    /// Those a decoder then failed on in this session.
    pub refused: Vec<Format>,
    /// The settings the server kept as they were when asked to change them.
    pub held: BTreeSet<String>,
}

impl Playable {
    fn shows(&self, format: &Format) -> bool {
        format.codec == "jpeg" || (self.formats.contains(format) && !self.refused.contains(format))
    }

    /// Forgets what a session taught.
    pub fn begin_session(&mut self) {
        self.refused.clear();
        self.held.clear();
    }
}

/// What is to be done for the session's picture to be seen.
#[derive(Clone, Debug, PartialEq)]
pub enum Settling {
    /// It is seen.
    Plays,
    /// The server is to change these settings.
    Ask(Vec<(&'static str, Value)>),
    /// Nothing helps: the format is not shown here, and the session is held to it.
    Never(Format),
}

impl UiState {
    /// The format `encoder` streams in, were full color and 10 bit asked for or not.
    fn format_of(&self, encoder: &str, full_color: bool, ten_bit: bool) -> Format {
        let codec = codec(encoder);
        let table = self.settings.server_setting("encoder_backends");
        let backends = table.and_then(|t| t.value.get(codec)).map(Backends);
        let cpu = self.on("use_cpu");
        let full_color = full_color
            && FULL_COLOR.contains(&codec)
            && backends.is_none_or(|b| b.streams_full_color(cpu));
        let ten_bit = ten_bit
            && TEN_BIT.contains(&codec)
            && backends.is_some_and(|b| b.ten_bit_in_software(cpu, full_color).is_some());
        Format {
            codec: codec.to_owned(),
            full_color,
            ten_bit,
        }
    }

    /// Whether this device shows what `encoder` makes, at least in its plain form.
    pub fn plays(&self, encoder: &str) -> bool {
        self.device
            .playable
            .as_ref()
            .is_none_or(|here| here.shows(&self.format_of(encoder, false, false)))
    }

    /// Whether this device shows the encoder in use in full color or in 10 bit.
    pub(crate) fn shows_form(&self, full_color: bool, ten_bit: bool) -> bool {
        self.device
            .playable
            .as_ref()
            .is_none_or(|here| here.shows(&self.format_of(&self.encoder(), full_color, ten_bit)))
    }

    /// Whether the encoder in use streams 4:4:4, which full color asks of one that may lack it.
    pub(crate) fn streams_full_color(&self) -> bool {
        self.format_of(&self.encoder(), self.on("video_fullcolor"), false)
            .full_color
    }

    /// Whether the setting can be changed by this client.
    fn movable(&self, key: &str) -> bool {
        let held = self.device.playable.as_ref();
        self.settings.is_renderable(key) && !held.is_some_and(|here| here.held.contains(key))
    }

    /// The settings that keep `encoder` and give a picture this device shows, none where it shows
    /// it as it is.
    fn settled_on(&self, here: &Playable, encoder: &str) -> Option<Vec<(&'static str, Value)>> {
        let (full, ten) = (self.on("video_fullcolor"), self.on("video_10bit"));
        let kept = [(true, true), (true, false), (false, true), (false, false)];
        kept.into_iter().find_map(|(keep_full, keep_ten)| {
            let mut changes = Vec::new();
            for (key, on, keep) in [
                ("video_10bit", ten, keep_ten),
                ("video_fullcolor", full, keep_full),
            ] {
                if on && !keep {
                    if !self.movable(key) {
                        return None;
                    }
                    changes.push((key, json!(false)));
                }
            }
            let format = self.format_of(encoder, full && keep_full, ten && keep_ten);
            here.shows(&format).then_some(changes)
        })
    }

    /// The format of the stream as the settings say it.
    pub fn format_now(&self) -> Format {
        let (full, ten) = (self.on("video_fullcolor"), self.on("video_10bit"));
        self.format_of(&self.encoder(), full, ten)
    }

    /// What has to change for the picture to be seen here.
    pub fn settle_stream(&self) -> Settling {
        let Some(here) = &self.device.playable else {
            return Settling::Plays;
        };
        let encoder = self.encoder();
        let now = self.format_now();
        if here.shows(&now) {
            return Settling::Plays;
        }
        if self.snapshot.role != SessionRole::Controller {
            return Settling::Never(now);
        }
        if let Some(changes) = self.settled_on(here, &encoder) {
            return Settling::Ask(changes);
        }
        if !self.movable("encoder") {
            return Settling::Never(now);
        }
        let next = self.rungs().into_iter().filter(|next| *next != encoder);
        next.into_iter()
            .find_map(|next| {
                let changes = self.settled_on(here, next)?;
                let mut all = vec![("encoder", json!(next))];
                all.extend(changes);
                Some(Settling::Ask(all))
            })
            .unwrap_or(Settling::Never(now))
    }

    /// The encoders the server offers, in the order they are asked for.
    fn rungs(&self) -> Vec<&'static str> {
        let offered = self.choices("encoder");
        let offered = |encoder: &&str| offered.iter().any(|word| word == encoder);
        let table = self.settings.server_setting("encoder_backends");
        let accelerated = |encoder: &&str| {
            let backends = table.and_then(|t| t.value.get(codec(encoder)));
            !self.on("use_cpu") && backends.is_some_and(|b| Backends(b).has("hardware"))
        };
        let web_rtc = self.snapshot.transport == TransportKind::WebRtc;
        HARDWARE_ORDER
            .into_iter()
            .filter(accelerated)
            .chain(SOFTWARE_ORDER.into_iter().filter(|e| !accelerated(e)))
            .filter(offered)
            .filter(|encoder| !(web_rtc && *encoder == "jpeg"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ServerSettingState;

    fn format(codec: &str, full_color: bool, ten_bit: bool) -> Format {
        Format {
            codec: codec.to_owned(),
            full_color,
            ten_bit,
        }
    }

    fn server(state: &mut UiState, key: &str, value: Value) {
        let setting = ServerSettingState {
            value,
            locked: false,
            overridden: false,
            allowed: None,
            min: None,
            max: None,
        };
        state.settings.set_server_setting(key, setting);
    }

    fn lock(state: &mut UiState, key: &str, value: Value) {
        server(state, key, value);
        let mut setting = state.settings.server_setting(key).cloned().expect("set");
        setting.locked = true;
        state.settings.set_server_setting(key, setting);
    }

    /// A session on `encoder` with a server that has everything, shown by a device with `formats`.
    fn session(encoder: &str, formats: &[Format]) -> UiState {
        let mut state = UiState::default();
        state.snapshot.role = SessionRole::Controller;
        state.device.playable = Some(Playable {
            formats: formats.to_vec(),
            ..Playable::default()
        });
        server(&mut state, "encoder", json!(encoder));
        for key in ["video_fullcolor", "video_10bit", "use_cpu"] {
            server(&mut state, key, json!(false));
        }
        let sides = json!({"420": true, "444": true});
        let mut table = serde_json::Map::new();
        for codec in ["h264", "h265", "vp8", "vp9", "av1"] {
            let hardware = matches!(codec, "h264" | "h265").then_some("nvenc");
            table.insert(
                codec.to_owned(),
                json!({
                    "hardware": hardware, "software": "software",
                    "fullcolor": {"hardware": true, "software": true},
                    "ten_bit": {"hardware": sides, "software": sides},
                }),
            );
        }
        server(&mut state, "encoder_backends", Value::Object(table));
        state
    }

    #[test]
    fn a_stream_that_is_shown_is_left_alone() {
        let state = session("h265enc", &[format("h265", false, false)]);
        assert_eq!(state.settle_stream(), Settling::Plays);
        let mut page = session("h265enc", &[]);
        page.device.playable = None;
        assert_eq!(
            page.settle_stream(),
            Settling::Plays,
            "the page's own matter"
        );
    }

    #[test]
    fn the_codec_is_kept_where_a_plainer_form_of_it_is_shown() {
        let formats = [format("h264", false, false), format("h264", true, false)];
        let mut state = session("h264enc", &formats);
        server(&mut state, "video_fullcolor", json!(true));
        server(&mut state, "video_10bit", json!(true));
        let less_deep = vec![("video_10bit", json!(false))];
        assert_eq!(state.settle_stream(), Settling::Ask(less_deep.clone()));
        state.device.playable.as_mut().expect("set").formats.pop();
        let plain = [less_deep, vec![("video_fullcolor", json!(false))]].concat();
        assert_eq!(state.settle_stream(), Settling::Ask(plain));
    }

    #[test]
    fn another_encoder_is_asked_for_in_the_pages_order() {
        let shown = [
            format("h264", false, false),
            format("vp8", false, false),
            format("vp9", false, false),
        ];
        let mut state = session("av1enc", &shown);
        let to = |encoder: &str| Settling::Ask(vec![("encoder", json!(encoder))]);
        assert_eq!(state.settle_stream(), to("h264enc"), "on a graphics card");
        let refused = &mut state.device.playable.as_mut().expect("set").refused;
        refused.push(format("h264", false, false));
        assert_eq!(state.settle_stream(), to("vp8enc"));
        state.device.playable = Some(Playable::default());
        assert_eq!(state.settle_stream(), to("jpeg"));
        state.snapshot.transport = TransportKind::WebRtc;
        let av1 = Settling::Never(format("av1", false, false));
        assert_eq!(state.settle_stream(), av1, "WebRTC carries no JPEG");
    }

    #[test]
    fn what_the_server_holds_is_not_asked_for() {
        let av1 = Settling::Never(format("av1", false, false));
        let mut state = session("av1enc", &[format("h264", false, false)]);
        lock(&mut state, "encoder", json!("av1enc"));
        assert_eq!(state.settle_stream(), av1);

        let mut state = session("av1enc", &[format("h264", false, false)]);
        let here = state.device.playable.as_mut().expect("set");
        here.held.insert("encoder".to_owned());
        assert_eq!(state.settle_stream(), av1);

        let mut state = session("av1enc", &[format("h264", false, false)]);
        state.snapshot.role = SessionRole::Viewer;
        assert_eq!(state.settle_stream(), av1, "a viewer changes nothing");

        // Full color the server holds on is kept, on a codec whose 4:4:4 is shown.
        let shown = [format("h264", false, false), format("vp9", true, false)];
        let mut state = session("h264enc", &shown);
        lock(&mut state, "video_fullcolor", json!(true));
        let vp9 = vec![("encoder", json!("vp9enc"))];
        assert_eq!(state.settle_stream(), Settling::Ask(vp9));
    }

    #[test]
    fn a_form_the_server_does_not_encode_is_not_declined() {
        let mut state = session("av1enc", &[format("av1", false, false)]);
        server(&mut state, "video_fullcolor", json!(true));
        assert_eq!(
            state.settle_stream(),
            Settling::Plays,
            "AV1 has no 4:4:4 here"
        );
    }

    #[test]
    fn exact_still_pixels_are_offered_beside_every_subsampled_stream() {
        let mut state = session("h265enc", &[]);
        state.device.playable = None;
        server(&mut state, "video_lossless_still", json!(true));
        server(&mut state, "use_paint_over_quality", json!(true));
        let offers = |state: &UiState| {
            let [still, crf] = ["video_lossless_still", "video_paintover_crf"];
            (state.shown(still), state.shown(crf))
        };
        server(&mut state, "video_paintover_crf", json!(18));
        assert_eq!(offers(&state), (true, false), "4:2:0 as asked");
        server(&mut state, "video_fullcolor", json!(true));
        assert_eq!(offers(&state), (false, true), "4:4:4");
        for encoder in ["av1enc", "vp8enc"] {
            server(&mut state, "encoder", json!(encoder));
            assert_eq!(offers(&state), (true, false), "{encoder} has no 4:4:4");
        }
        server(&mut state, "encoder", json!("jpeg"));
        assert_eq!(offers(&state), (false, false), "no video");
    }

    #[test]
    fn an_engine_without_full_color_streams_as_the_server_has_it() {
        for (engine, cpu, full) in [
            ("vaapi", false, true),
            ("mediafoundation", false, true),
            ("nvenc", false, false),
            ("nvenc", true, true),
        ] {
            let mut state = session("h265enc", &[]);
            let table = json!({"h265": {"hardware": engine, "software": "x265",
                "fullcolor": {"hardware": false, "software": true}}});
            server(&mut state, "encoder_backends", table);
            server(&mut state, "video_fullcolor", json!(true));
            server(&mut state, "use_cpu", json!(cpu));
            assert_eq!(state.streams_full_color(), full, "{engine} {cpu}");
        }
    }
}
