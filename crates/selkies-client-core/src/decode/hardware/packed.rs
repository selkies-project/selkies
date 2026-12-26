/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A stream's frames as a media file holds them, which is how Apple's decoders take them.
//!
//! In a file a decoder is told of the stream once and apart from the frames: H.264 and H.265 by
//! their parameter sets, and VP9 and AV1 by a short record. The units of a frame have their length
//! in front of them instead of a start code.

use crate::decode::format::{Bits, KeyFrame, Obu, av1_units, nal_units};
use crate::types::VideoCodec;

/// A frame in the form of a file, and what it says of the stream.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Packed {
    /// The parameter sets the frame came with, in the order the decoder wants them, or the one
    /// record of VP9 and AV1; none where the frame brings none.
    pub(super) head: Vec<Vec<u8>>,
    pub(super) data: Vec<u8>,
}

/// Repacks a frame of a stream; `key` is of its last key frame.
pub(super) fn repack(key: &KeyFrame, is_key: bool, payload: &[u8]) -> Packed {
    match key.format.codec {
        VideoCodec::H264 | VideoCodec::H265 => by_length(key.format.codec, payload),
        VideoCodec::Av1 => {
            let units = av1_units(payload).filter(|unit| unit.kind != Obu::TEMPORAL_DELIMITER);
            Packed {
                data: units.flat_map(|unit| unit.whole).copied().collect(),
                head: av1_record(key, payload).into_iter().collect(),
            }
        }
        _ => Packed {
            data: payload.to_vec(),
            head: is_key.then(|| vp9_record(key)).into_iter().collect(),
        },
    }
}

/// Which parameter set a unit is, in the order of the decoder's list, or whether it is only a
/// mark between frames.
enum Kind {
    Set(usize),
    Mark,
    Data,
}

fn kind(codec: VideoCodec, unit: &[u8]) -> Kind {
    let Some(&head) = unit.first() else {
        return Kind::Mark;
    };
    if codec == VideoCodec::H264 {
        match head & 0x1f {
            7 => Kind::Set(0),
            8 => Kind::Set(1),
            9..=12 => Kind::Mark,
            _ => Kind::Data,
        }
    } else {
        match head >> 1 & 0x3f {
            at @ 32..=34 => Kind::Set(usize::from(at) - 32),
            35..=38 => Kind::Mark,
            _ => Kind::Data,
        }
    }
}

fn by_length(codec: VideoCodec, payload: &[u8]) -> Packed {
    let mut packed = Packed {
        head: Vec::new(),
        data: Vec::with_capacity(payload.len() + 64),
    };
    let mut sets: Vec<(usize, &[u8])> = Vec::new();
    for unit in nal_units(payload) {
        match kind(codec, unit) {
            Kind::Set(at) => sets.push((at, unit)),
            Kind::Mark => {}
            Kind::Data => {
                let length = u32::try_from(unit.len()).unwrap_or(0);
                packed.data.extend_from_slice(&length.to_be_bytes());
                packed.data.extend_from_slice(unit);
            }
        }
    }
    sets.sort_by_key(|(at, _)| *at);
    packed.head = sets.into_iter().map(|(_, unit)| unit.to_vec()).collect();
    packed
}

/// The number that stands for the matrix of a stream's colors.
const fn matrix(key: &KeyFrame) -> u8 {
    if key.colors.bt601 { 6 } else { 1 }
}

const fn bits(key: &KeyFrame) -> u8 {
    if key.format.ten_bit { 10 } else { 8 }
}

/// What a file says of a VP9 stream (`vpcC`).
fn vp9_record(key: &KeyFrame) -> Vec<u8> {
    let (full, ten) = (key.format.full_color, key.format.ten_bit);
    let profile = u8::from(full) + 2 * u8::from(ten);
    let chroma = if full { 3 } else { 1 };
    let level = 51;
    let shape = bits(key) << 4 | chroma << 1 | u8::from(key.colors.full_range);
    let matrix = matrix(key);
    // Version 1, no flags, and at the end no data of the codec's.
    vec![
        1, 0, 0, 0, profile, level, shape, matrix, matrix, matrix, 0, 0,
    ]
}

/// What a file says of an AV1 stream (`av1C`), from the sequence header of its key frame.
fn av1_record(key: &KeyFrame, payload: &[u8]) -> Option<Vec<u8>> {
    let mut units = av1_units(payload);
    let header = units.find(|unit| unit.kind == Obu::SEQUENCE_HEADER)?;
    let (profile, level, tier) = av1_level(header.payload)?;
    // Which of the pixels of a square of four has its color is left unsaid.
    let chroma = if key.format.full_color { 0 } else { 0b0_1100 };
    let mut record = vec![
        0x81,
        profile << 5 | level,
        tier << 7 | u8::from(key.format.ten_bit) << 6 | chroma,
        0,
    ];
    record.extend_from_slice(header.whole);
    Some(record)
}

/// The profile of an AV1 sequence, and the level and tier of its first operating point.
fn av1_level(header: &[u8]) -> Option<(u8, u8, u8)> {
    let mut bits = Bits::new(header);
    let profile = bits.take(3)? as u8;
    bits.skip(1);
    if bits.flag()? {
        return Some((profile, bits.take(5)? as u8, 0));
    }
    if bits.flag()? {
        bits.skip(64);
        if bits.flag()? {
            bits.golomb()?;
        }
        if bits.flag()? {
            bits.skip(5 + 32 + 5 + 5);
        }
    }
    bits.skip(1 + 5 + 12);
    let level = bits.take(5)? as u8;
    let tier = level > 7 && bits.flag()?;
    Some((profile, level, u8::from(tier)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::ability::sample;
    use crate::decode::format::{StreamFormat, read_key_frame};

    fn packed(codec: VideoCodec) -> Packed {
        let sample = sample(StreamFormat::plain(codec)).expect("a sample");
        let key = read_key_frame(codec, sample).expect("a key frame");
        repack(&key, true, sample)
    }

    #[test]
    fn units_get_their_length_and_parameter_sets_stand_apart() {
        for (codec, sets) in [(VideoCodec::H264, 2), (VideoCodec::H265, 3)] {
            let Packed { head, data } = packed(codec);
            assert_eq!(head.len(), sets, "{codec:?}");
            let mut rest = data.as_slice();
            while !rest.is_empty() {
                let (length, unit) = rest.split_at(4);
                let length = u32::from_be_bytes(length.try_into().unwrap()) as usize;
                assert!(matches!(kind(codec, &unit[..length]), Kind::Data));
                rest = &unit[length..];
            }
        }
    }

    #[test]
    fn sets_are_put_in_the_decoders_order() {
        let units = [
            0, 0, 1, 0x68, 2, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 3,
        ];
        let Packed { head, data } = by_length(VideoCodec::H264, &units);
        assert_eq!(head, [vec![0x67, 1], vec![0x68, 2]]);
        assert_eq!(data, [0, 0, 0, 2, 0x65, 3]);
    }

    #[test]
    fn a_frame_between_key_frames_brings_no_head() {
        let sample = sample(StreamFormat::plain(VideoCodec::Vp9)).expect("a sample");
        let key = read_key_frame(VideoCodec::Vp9, sample).expect("a key frame");
        assert!(repack(&key, false, sample).head.is_empty());
        assert_eq!(repack(&key, true, sample).head[0].len(), 12);
    }

    #[test]
    fn an_av1_record_holds_the_sequence_header() {
        let Packed { head, data } = packed(VideoCodec::Av1);
        let record = &head[0];
        assert_eq!(
            (record[0], record[1] >> 5, record[2] & 0x7f),
            (0x81, 0, 0x0c)
        );
        assert_eq!(av1_units(&record[4..]).next().unwrap().kind, 1);
        assert!(av1_units(&data).all(|unit| unit.kind != Obu::TEMPORAL_DELIMITER));
    }
}
