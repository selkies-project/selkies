/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a stream of a device's own making needs before it goes out: the parameter sets ahead of
//! every key frame, and the color its pictures were converted with.
//!
//! An encoder of Media Foundation writes its own headers. Most repeat the parameter sets with each
//! key frame, but none has to, and a client that joins on a key frame without them shows nothing.
//! Few write the color they were told into the stream, and a decoder that finds none guesses by
//! the size of the picture. H.264 is corrected here ([`DeviceSets`]); H.265 and AV1 go out with
//! what the encoder declares.

use crate::encoders::codec::{Codec, FRAME_KEY, annexb_nals, av1_units, unit_frame_type};
use crate::encoders::sps::{ColorSignal, DeviceSets};

/// The headers of one stream.
pub(super) struct Headers {
    codec: Codec,
    sets: DeviceSets,
    /// The parameter sets, or AV1's sequence header, a key frame last came with.
    known: Vec<u8>,
}

/// Whether a NAL unit of `codec` is a parameter set: SPS and PPS, and in H.265 VPS too.
fn parameter_set(codec: Codec, nal: &[u8]) -> bool {
    let Some(&first) = nal.first() else {
        return false;
    };
    match codec {
        Codec::H265 => matches!((first >> 1) & 0x3f, 32..=34),
        _ => matches!(first & 0x1f, 7 | 8),
    }
}

/// The headers `unit` carries, as a unit of their own; empty where it has none.
fn headers_of(codec: Codec, unit: &[u8]) -> Vec<u8> {
    if codec == Codec::Av1 {
        return av1_units(unit)
            .filter(|obu| obu.kind == 1)
            .flat_map(|obu| obu.whole.iter().copied())
            .collect();
    }
    annexb_nals(unit)
        .filter(|nal| parameter_set(codec, nal))
        .flat_map(|nal| [&[0, 0, 0, 1], nal].concat())
        .collect()
}

impl Headers {
    /// For a stream of `codec` whose pictures are BT.709 at limited range, as the crate converts
    /// 4:2:0.
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            sets: DeviceSets::converted("The Media Foundation encoder", ColorSignal::BT709_LIMITED),
            known: Vec::new(),
        }
    }

    /// Take the headers the encoder tells beside its stream, for one that leaves them out of it.
    pub fn learn(&mut self, told: &[u8]) {
        let headers = headers_of(self.codec, told);
        if !headers.is_empty() {
            self.known = headers;
        }
    }

    /// `unit` as it goes out, and its frame kind.
    ///
    /// # Errors
    /// A unit no client could read: of no known framing, or a key frame whose headers nobody told.
    pub fn complete(&mut self, unit: Vec<u8>) -> Result<(Vec<u8>, u8), String> {
        if self.codec != Codec::Av1
            && !unit.starts_with(&[0, 0, 1])
            && !unit.starts_with(&[0, 0, 0, 1])
        {
            return Err("a frame came without start codes".into());
        }
        let kind = unit_frame_type(self.codec, &unit);
        if kind != FRAME_KEY {
            return Ok((unit, kind));
        }
        let headers = headers_of(self.codec, &unit);
        let unit = if !headers.is_empty() {
            self.known = headers;
            unit
        } else if self.known.is_empty() {
            return Err("a key frame came without its parameter sets".into());
        } else {
            [&self.known[..], &unit].concat()
        };
        let tagged = (self.codec == Codec::H264)
            .then(|| self.sets.apply(&unit))
            .flatten();
        Ok((tagged.unwrap_or(unit), kind))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoders::codec::FRAME_DELTA;
    use crate::encoders::sps::fixtures::{PI4_SPS, VCE_SPS, reorder_of};
    use crate::encoders::sps::{read_color, sequence_parameter_sets};

    const PPS: &[u8] = &[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80];
    const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x21];

    fn sets(sps: &[u8]) -> Vec<u8> {
        [&[0, 0, 0, 1], sps, PPS].concat()
    }

    fn color(unit: &[u8]) -> Option<ColorSignal> {
        let (start, end) = sequence_parameter_sets(unit)[0];
        read_color(&unit[start..end])
    }

    /// A key frame declares the color its picture was converted with, whether the encoder said
    /// another, or nothing, and bounds its reordering.
    #[test]
    fn a_key_frame_says_its_color() {
        for sps in [VCE_SPS, PI4_SPS] {
            let mut headers = Headers::new(Codec::H264);
            let (unit, kind) = headers
                .complete([sets(sps), IDR.to_vec()].concat())
                .unwrap();
            assert_eq!(kind, FRAME_KEY);
            assert_eq!(color(&unit), Some(ColorSignal::BT709_LIMITED));
            let (start, end) = sequence_parameter_sets(&unit)[0];
            assert_eq!(reorder_of(&unit[start..end]).unwrap().0, 0);
            assert!(unit.ends_with(&[PPS, IDR].concat()));
        }
    }

    /// A key frame without its sets gets the ones an earlier one had, or the ones the encoder
    /// told, and with neither is refused; a delta goes out as it came.
    #[test]
    fn a_key_frame_has_its_sets() {
        let whole = [sets(VCE_SPS), IDR.to_vec()].concat();
        let mut headers = Headers::new(Codec::H264);
        assert!(headers.complete(IDR.to_vec()).is_err());
        let first = headers.complete(whole).unwrap();
        assert_eq!(headers.complete(IDR.to_vec()).unwrap(), first);
        let delta = vec![0, 0, 0, 1, 0x41, 0x9a, 0x02];
        assert_eq!(
            headers.complete(delta.clone()).unwrap(),
            (delta, FRAME_DELTA)
        );
        let mut told = Headers::new(Codec::H264);
        told.learn(&sets(VCE_SPS));
        assert_eq!(told.complete(IDR.to_vec()).unwrap(), first);
        assert!(told.complete(vec![0, 0, 0, 5, 0x65, 1, 2, 3, 4]).is_err());
    }

    /// The same for the three sets of H.265 and the sequence header of AV1.
    #[test]
    fn the_other_codecs_have_theirs() {
        let sets = [
            &[0, 0, 0, 1, 0x40, 0x01, 0x0c][..],
            &[0, 0, 0, 1, 0x42, 0x01, 0x01],
            &[0, 0, 0, 1, 0x44, 0x01, 0xc1],
        ]
        .concat();
        let idr = vec![0, 0, 0, 1, 0x26, 0x01, 0xaf, 0x10];
        let mut headers = Headers::new(Codec::H265);
        let whole = [&sets[..], &idr].concat();
        assert_eq!(headers.complete(whole.clone()).unwrap().0, whole);
        assert_eq!(headers.complete(idr).unwrap(), (whole, FRAME_KEY));

        let (delimiter, sequence, frame) =
            ([0x12, 0x00], [0x0a, 0x02, 0x00, 0x01], [0x32, 0x01, 0x10]);
        let mut headers = Headers::new(Codec::Av1);
        assert!(headers.complete([&delimiter[..], &frame].concat()).is_err());
        let whole = [&delimiter[..], &sequence, &frame].concat();
        assert_eq!(headers.complete(whole.clone()).unwrap(), (whole, FRAME_KEY));
        assert_eq!(
            headers.complete(frame.to_vec()).unwrap().0,
            [&sequence[..], &frame].concat()
        );
    }
}
