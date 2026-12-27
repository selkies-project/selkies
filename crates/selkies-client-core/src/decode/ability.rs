/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which formats this device shows, asked of its decoders before the server is asked for one.
//!
//! A decoder's own word is not enough: a driver takes a configuration and fails the first frame, or
//! gives a picture of the wrong colors. So each format is asked by decoding a key frame of it, four
//! fields of red, green, blue, and yellow, and looking at what comes out. The ladder a session
//! decodes on is the one asked ([`AutoVideoDecoder`]).
//!
//! Opening a graphics card's decoder takes a while, so the answers are found once, on a thread of
//! their own that [`Abilities::ask`] starts as the program does.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::decode::{
    AutoVideoDecoder, DecodedFrame, StreamFormat, Tier, VideoDecoder as _, rungs_here, shun,
};
use crate::types::{EncodedVideoFrame, VideoCodec};

/// The samples' size.
const SIZE: (u32, u32) = (320, 240);
/// The colors of their fields, from the top left on.
const FIELDS: [[u8; 3]; 4] = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]];
/// How far a decoded color may be from the one drawn.
const NEAR: u8 = 24;

/// How a format is shown here.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub format: StreamFormat,
    /// The decoder's name.
    pub by: String,
    /// Whether that is the graphics card.
    pub hardware: bool,
    /// How long it took to open and to give the first picture.
    pub first: Duration,
}

/// What this device's decoders show.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Abilities {
    pub shown: Vec<Shown>,
    /// The others, and why.
    pub hidden: Vec<(StreamFormat, String)>,
}

static OURS: OnceLock<Abilities> = OnceLock::new();

impl Abilities {
    /// Has the decoders asked on a thread of their own, for [`Self::ours`] to find the answers.
    pub fn ask() {
        let asked = std::thread::Builder::new()
            .name("selkies-decoders".to_owned())
            .spawn(|| {
                Self::ours();
            });
        if let Err(err) = asked {
            log::warn!(target: "decode", "the decoders are not asked ahead: {err}");
        }
    }

    /// The answers of this device's decoders, waited for while they are asked.
    pub fn ours() -> &'static Self {
        OURS.get_or_init(|| {
            let begun = Instant::now();
            let ours = Self::find();
            log::info!(
                target: "decode",
                "decodes {} ({} ms)",
                ours.words(),
                begun.elapsed().as_millis()
            );
            ours
        })
    }

    /// Whether the format is shown.
    #[must_use]
    pub fn shows(&self, format: StreamFormat) -> bool {
        self.shown.iter().any(|shown| shown.format == format)
    }

    /// The codecs shown in 4:4:4, as a WebRTC hello names them.
    #[must_use]
    pub fn full_color_codecs(&self) -> Vec<&'static str> {
        let full = self.shown.iter().map(|shown| shown.format);
        full.filter(|format| format.full_color && !format.ten_bit)
            .map(|format| format.codec.wire_name())
            .collect()
    }

    /// The formats shown in 10 bit, as a WebRTC hello names them: `444` stands behind the codec of
    /// one in full color.
    #[must_use]
    pub fn ten_bit_formats(&self) -> Vec<String> {
        let deep = self.shown.iter().map(|shown| shown.format);
        deep.filter(|format| format.ten_bit)
            .map(|format| {
                let chroma = if format.full_color { "444" } else { "" };
                format!("{}{chroma}", format.codec.wire_name())
            })
            .collect()
    }

    /// Every format in a line, with what shows it and how long its first picture took.
    #[must_use]
    pub fn table(&self) -> String {
        let line = |format: StreamFormat| {
            let shown = self.shown.iter().find(|shown| shown.format == format);
            let why = self.hidden.iter().find(|hidden| hidden.0 == format);
            let how = shown.map_or_else(
                || format!("- ({})", why.map_or("", |(_, why)| why)),
                |shown| {
                    let on = if shown.hardware {
                        "graphics card"
                    } else {
                        "processor"
                    };
                    let first = shown.first.as_secs_f64() * 1000.0;
                    format!("{}, {on}, {first:.1} ms", shown.by)
                },
            );
            format!("{:<20}{how}\n", format.to_string())
        };
        StreamFormat::all().into_iter().map(line).collect()
    }

    /// The formats and what shows them, for the log.
    fn words(&self) -> String {
        if self.shown.is_empty() {
            return "JPEG alone".to_owned();
        }
        let each = self
            .shown
            .iter()
            .map(|shown| format!("{} by {}", shown.format, shown.by));
        each.collect::<Vec<_>>().join(", ")
    }

    /// Asks the decoders for a picture of each format.
    fn find() -> Self {
        let mut found = Self::default();
        for format in StreamFormat::all() {
            match try_format(format) {
                Ok(shown) => found.shown.push(shown),
                Err(why) => found.hidden.push((format, why)),
            }
        }
        found
    }
}

/// Shows the sample of a format on the first rung that shows it as it is, or says why none does.
fn try_format(format: StreamFormat) -> std::result::Result<Shown, String> {
    let mut refusals = Vec::new();
    for rung in rungs_here() {
        match try_on(rung, format) {
            Ok(shown) => return Ok(shown),
            Err(why) => refusals.push(why),
        }
    }
    Err(refusals.join("; "))
}

/// Shows the sample of a format on one rung, or says why it does not. A rung that takes the format
/// and shows it wrong is not used for it from then on.
fn try_on(rung: Tier, format: StreamFormat) -> std::result::Result<Shown, String> {
    let sample = sample(format).ok_or("no sample of it")?;
    let begun = Instant::now();
    let mut decoder = AutoVideoDecoder::on(vec![rung]);
    let picture = decoder.decode_video(&EncodedVideoFrame {
        codec: format.codec,
        is_keyframe: true,
        is_anchor: false,
        frame_id: 0,
        stripe_y: 0,
        width: 0,
        height: 0,
        reference_frame_id: 0,
        payload: Bytes::from_static(sample),
        chop: None,
    });
    let first = begun.elapsed();
    let why = match picture {
        Err(_) => return Err(decoder.refusals().join("; ")),
        Ok(Some(picture)) if shows_fields(&picture) => {
            return Ok(Shown {
                format,
                by: decoder.decoder_label(),
                hardware: decoder.is_hardware(),
                first,
            });
        }
        Ok(Some(_)) => "shows other colors",
        Ok(None) => "gives no picture of a whole frame",
    };
    let label = decoder.decoder_label();
    log::info!(target: "decode", "{label} {why} in {format} and is left out for it");
    shun(rung, format);
    Err(format!("{label} {why}"))
}

/// Whether a picture shows the samples' four fields.
pub(crate) fn shows_fields(picture: &DecodedFrame) -> bool {
    if (picture.width, picture.height) != SIZE {
        return false;
    }
    let (across, down) = (SIZE.0 as usize, SIZE.1 as usize);
    FIELDS.iter().enumerate().all(|(field, wanted)| {
        let column = across / 4 + field % 2 * across / 2;
        let row = down / 4 + field / 2 * down / 2;
        let at = (row * across + column) * 4;
        picture.pixels().get(at..at + 3).is_some_and(|pixel| {
            pixel
                .iter()
                .zip(wanted)
                .all(|(is, wanted)| is.abs_diff(*wanted) <= NEAR)
        })
    })
}

/// A key frame of a format, made by the encoders the server has.
pub(crate) fn sample(format: StreamFormat) -> Option<&'static [u8]> {
    macro_rules! four {
        ($name:literal) => {
            [
                include_bytes!(concat!("samples/", $name, ".bin")).as_slice(),
                include_bytes!(concat!("samples/", $name, "-10.bin")).as_slice(),
                include_bytes!(concat!("samples/", $name, "-444.bin")).as_slice(),
                include_bytes!(concat!("samples/", $name, "-444-10.bin")).as_slice(),
            ]
        };
    }
    let of_codec: &[&[u8]] = match format.codec {
        VideoCodec::H264 => &four!("h264"),
        VideoCodec::H265 => &four!("h265"),
        VideoCodec::Vp9 => &four!("vp9"),
        VideoCodec::Av1 => &[
            include_bytes!("samples/av1.bin"),
            include_bytes!("samples/av1-10.bin"),
        ],
        VideoCodec::Vp8 => &[include_bytes!("samples/vp8.bin")],
        VideoCodec::Jpeg => &[],
    };
    let at = 2 * usize::from(format.full_color) + usize::from(format.ten_bit);
    of_codec.get(at).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{DecoderBackend, Picture, ffmpeg_dl};

    #[test]
    fn what_is_built_in_is_always_shown() {
        let ours = Abilities::ours();
        assert!(
            ours.shows(StreamFormat::plain(VideoCodec::H264)),
            "{ours:?}"
        );
    }

    /// Every Mac has these two, on the processor where a virtual one has no chip for them.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_decodes_h264_and_h265_itself() {
        use crate::decode::Way;

        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let format = StreamFormat::plain(codec);
            let shown = try_on(Tier::Hardware(Way::Only), format);
            assert!(shown.is_ok(), "{format}: {:?}", shown.err());
        }
    }

    #[test]
    fn ffmpeg_shows_every_format_of_the_codecs_it_has() {
        let codecs = ffmpeg_dl::available_codecs();
        for format in StreamFormat::all() {
            if codecs.contains(&format.codec) {
                try_format(format).unwrap_or_else(|err| panic!("{format}: {err}"));
            }
        }
    }

    #[test]
    fn a_hello_names_the_formats_as_the_server_reads_them() {
        let shown = StreamFormat::all().into_iter().map(|format| Shown {
            format,
            by: String::new(),
            hardware: false,
            first: Duration::ZERO,
        });
        let all = Abilities {
            shown: shown.collect(),
            ..Abilities::default()
        };
        assert_eq!(all.full_color_codecs(), ["h264", "h265", "vp9"]);
        let deep = ["h264", "h264444", "h265", "h265444", "vp9", "vp9444", "av1"];
        assert_eq!(all.ten_bit_formats(), deep);
    }

    #[test]
    fn a_picture_of_other_colors_is_none() {
        let picture = |pixel: [u8; 4]| {
            let pixels = Picture::Rgba(pixel.repeat((SIZE.0 * SIZE.1) as usize));
            DecodedFrame::new(SIZE, 0, DecoderBackend::HardwareVaapi, pixels).expect("a picture")
        };
        assert!(!shows_fields(&picture([0, 0, 0, 255])));
        assert!(!shows_fields(&picture([255, 0, 0, 255])));
    }
}
