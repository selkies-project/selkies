/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A most-significant-bit-first writer for the headers a VA-API session packs itself: the
//! fixed-width and Exp-Golomb fields of H.264, HEVC, and AV1 syntax, the RBSP trailing bits,
//! and the emulation prevention an H.26x NAL unit needs on its way out; and the split of an
//! Annex-B stream into NAL units or an IVF frame into OBUs on the way in. Nothing here reaches
//! outside the module, so a fuzz build (`fuzz/`) compiles it on its own.

/// Bits appended most significant first.
#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of bits written so far.
    pub fn len(&self) -> usize {
        self.bits
    }

    pub fn is_empty(&self) -> bool {
        self.bits == 0
    }

    /// Whether the writer stands on a byte boundary.
    pub fn aligned(&self) -> bool {
        self.bits.is_multiple_of(8)
    }

    /// The low `count` bits of `value`, most significant first.
    pub fn u(&mut self, count: u32, value: u64) {
        for shift in (0..count).rev() {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if (value >> shift) & 1 != 0 {
                let index = self.bits >> 3;
                self.bytes[index] |= 1 << (7 - (self.bits & 7));
            }
            self.bits += 1;
        }
    }

    /// One flag bit.
    pub fn flag(&mut self, value: bool) {
        self.u(1, u64::from(value));
    }

    /// An unsigned Exp-Golomb code.
    pub fn ue(&mut self, value: u32) {
        let v = u64::from(value) + 1;
        let zeros = 63 - v.leading_zeros();
        self.u(zeros, 0);
        self.u(zeros + 1, v);
    }

    /// A signed Exp-Golomb code.
    pub fn se(&mut self, value: i32) {
        let mapped = if value > 0 {
            2 * value as u32 - 1
        } else {
            (-2 * value) as u32
        };
        self.ue(mapped);
    }

    /// The RBSP stop bit and the zero bits that align what follows.
    pub fn trailing_bits(&mut self) {
        self.flag(true);
        self.align();
    }

    /// Zero bits up to the next byte boundary.
    pub fn align(&mut self) {
        while !self.bits.is_multiple_of(8) {
            self.flag(false);
        }
    }

    /// Whole bytes appended at a byte boundary.
    pub fn bytes(&mut self, bytes: &[u8]) {
        debug_assert!(self.aligned());
        self.bytes.extend_from_slice(bytes);
        self.bits += 8 * bytes.len();
    }

    /// The bytes written; the last one is padded with zero bits.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// An RBSP as a NAL unit payload: an emulation prevention byte ahead of every byte of three
/// or less that follows two zeros.
pub fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 4);
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// The `num_units_in_tick` and `time_scale` a packed H.264 or HEVC header writes for a rate of
/// `scale / units` ticks a second: both multiplied by the least factor that leaves them as
/// Mesa's VA frontend can read them back.
///
/// Mesa (radeonsi's frontend among others) reads a packed header again, and each time its reader
/// refills it looks for the emulation prevention byte (`00 00 03`) from the bit it stands at,
/// not from a byte boundary, over windows of 8, 16, then 24 bits: a field that starts with six
/// or more zero bits and then two set ones, or 22 zero bits and two set ones anywhere, reads as
/// one, the reader drops a byte of the field, and the parse runs past the header's end into an
/// Exp-Golomb read that never ends, the encoder's thread spinning in `vaRenderPicture`. Mesa
/// 25.0 does it for an H.264 `time_scale` from 0xC000 to 0xFFFF after a `num_units_in_tick`
/// under 1024, 25559/920 fps for one. So each field either starts with fewer than six zero bits
/// or has `10` for its highest two, and no 22 zero bits stand in a row among them, between the
/// set flag before them and as many as eight zero bits after. The rate the fields name is the
/// same whatever the factor.
pub fn timing_fields(units: u32, scale: u64) -> (u32, u32) {
    let field = |value: u64| {
        let zeros = 32 - (64 - value.leading_zeros());
        value != 0 && (zeros < 6 || (zeros <= 30 && value >> (30 - zeros) & 1 == 0))
    };
    let runs = |units: u64, scale: u64| {
        // The flag, the two fields, and eight bits after them that may all be zero.
        let bits = (1u128 << 72) | (u128::from(units) << 40) | (u128::from(scale) << 8);
        let mut run = 0;
        for at in (0..73).rev() {
            if bits >> at & 1 == 0 {
                run += 1;
                if run >= 22 {
                    return false;
                }
            } else {
                run = 0;
            }
        }
        true
    };
    let limit = u64::from(u32::MAX);
    let mut factor = 1u64;
    while u64::from(units) * factor <= limit && scale * factor <= limit {
        let (u, s) = (u64::from(units) * factor, scale * factor);
        if field(u) && field(s) && runs(u, s) {
            return (u as u32, s as u32);
        }
        factor += 1;
    }
    (units, scale.min(limit) as u32)
}

/// One Annex-B NAL unit: a four-byte start code, the header bytes, and the escaped payload.
pub fn nal_unit(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(header);
    out.extend(escape(rbsp));
    out
}

/// The NAL units of an Annex-B stream, each without its start code and never empty.
pub(crate) fn annexb_nals(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 2 < au.len() {
        // A code ends in a one behind two zeros, so none reaches past any other byte.
        match au[i + 2] {
            0 => i += 1,
            byte => {
                if byte == 1 && au[i] == 0 && au[i + 1] == 0 {
                    starts.push(i + 3);
                }
                i += 3;
            }
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(au.len(), |&next| next - 3);
        while end > start && au[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(&au[start..end]);
        }
    }
    nals.into_iter()
}

/// Expose the AV1 OBUs in one capture buffer. The IVF file header identifies streams whose
/// buffers carry a 12-byte frame header. Raw OBU streams pass through unchanged.
pub(crate) fn av1_obus<'a>(unit: &'a [u8], ivf: &mut bool) -> Option<&'a [u8]> {
    let unit = if unit.starts_with(b"DKIF") {
        let (header, frame) = unit.split_first_chunk::<32>()?;
        if !header.starts_with(b"DKIF\0\0\x20\0AV01") {
            return None;
        }
        *ivf = true;
        frame
    } else {
        unit
    };
    if !*ivf {
        return Some(unit);
    }
    let (header, obus) = unit.split_first_chunk::<12>()?;
    let size = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    (size != 0 && size == u32::try_from(obus.len()).ok()?).then_some(obus)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scan steps over what no start code can begin in, and finds each all the same.
    #[test]
    fn every_start_code_is_found() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Zeros, ones, and twos, up to 24 of them.
            let len = (state >> 58) as usize % 25;
            let au: Vec<u8> = (0..len).map(|i| (state >> (2 * i)) as u8 & 3).collect();
            let au: Vec<u8> = au.iter().map(|b| if *b == 3 { 0 } else { *b }).collect();
            let codes: Vec<usize> = (2..au.len().max(2))
                .filter(|&i| au[i - 2..=i] == [0, 0, 1])
                .map(|i| i + 1)
                .collect();
            let ends = codes.iter().skip(1).map(|next| next - 3);
            let ends = ends.chain([au.len()]);
            let trim = |unit: &[u8]| {
                let len = unit
                    .iter()
                    .rposition(|b| *b != 0)
                    .map_or(0, |last| last + 1);
                unit[..len].to_vec()
            };
            let want: Vec<Vec<u8>> = codes
                .iter()
                .zip(ends)
                .map(|(start, end)| trim(&au[*start..end]))
                .filter(|unit| !unit.is_empty())
                .collect();
            let got: Vec<Vec<u8>> = annexb_nals(&au).map(<[u8]>::to_vec).collect();
            assert_eq!(got, want, "{au:?}");
        }
    }

    #[test]
    fn av1_ivf_headers_leave_only_the_obus() {
        let obus = b"\x12\x00\x32\x01\x10";
        let mut ivf = false;
        assert_eq!(av1_obus(obus, &mut ivf), Some(&obus[..]));
        assert!(!ivf);

        let mut frame = [0; 17];
        frame[0] = 5;
        frame[12..].copy_from_slice(obus);
        let mut first = [0; 49];
        first[..12].copy_from_slice(b"DKIF\0\0\x20\0AV01");
        first[32..].copy_from_slice(&frame);
        assert_eq!(av1_obus(&first, &mut ivf), Some(&obus[..]));
        assert!(ivf);
        assert_eq!(av1_obus(&frame, &mut ivf), Some(&obus[..]));
        assert_eq!(av1_obus(&frame[..16], &mut ivf), None);
    }

    #[test]
    fn exp_golomb_and_fixed_fields_pack_as_the_standards_read_them() {
        let mut w = BitWriter::new();
        w.ue(0);
        w.ue(1);
        w.ue(2);
        w.ue(3);
        w.se(1);
        w.se(-1);
        w.u(3, 0b101);
        w.trailing_bits();
        assert_eq!(w.as_bytes(), &[0b1010_0110, 0b0100_0100, 0b1110_1100]);
        assert_eq!(w.len(), 24);
    }

    #[test]
    fn emulation_prevention_guards_every_start_code() {
        assert_eq!(
            escape(&[0, 0, 1, 0, 0, 0, 5, 0, 0, 3]),
            vec![0, 0, 3, 1, 0, 0, 3, 0, 5, 0, 0, 3, 3]
        );
        assert_eq!(
            nal_unit(&[0x67], &[0, 0, 2]),
            vec![0, 0, 0, 1, 0x67, 0, 0, 3, 2]
        );
    }

    /// The rates whose H.264 timing left Mesa's reader spinning (selkies#574) are written as
    /// the same rate in fields it reads back, and a rate it read already is left as it was.
    #[test]
    fn timing_fields_name_the_same_rate_in_a_form_mesa_reads() {
        for (units, scale) in [
            (920u32, 51118u64),
            (994, 52002),
            (992, 56250),
            (875, 50354),
            (963, 55420),
        ] {
            let (u, s) = timing_fields(units, scale);
            assert_ne!(
                (u, s),
                (units, scale as u32),
                "{scale}/{units} is rewritten"
            );
            assert_eq!(
                u64::from(s) * u64::from(units),
                scale * u64::from(u),
                "{scale}/{units}"
            );
        }
        for (units, scale) in [
            (1u32, 60u64),
            (1001, 60000),
            (1001, 120000),
            (1, 288),
            (1, 2),
        ] {
            let (u, s) = timing_fields(units, scale);
            assert_eq!(
                u64::from(s) * u64::from(units),
                scale * u64::from(u),
                "{scale}/{units}"
            );
            for field in [u, s] {
                let zeros = field.leading_zeros();
                assert!(
                    zeros < 6 || (zeros <= 30 && field >> (30 - zeros) & 1 == 0),
                    "{scale}/{units}: {field:#x}"
                );
            }
        }
        assert_eq!(
            timing_fields(1 << 26, 1 << 27),
            (1 << 26, 1 << 27),
            "no factor where none is needed"
        );
    }
}
