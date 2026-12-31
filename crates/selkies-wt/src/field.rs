/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The arithmetic of the parity: GF(2^8), exclusive-or for addition and multiplication modulo
//! x^8+x^4+x^3+x^2+1 (0x11D).
//!
//! Nearly all of its time goes into one thing, a multiple of a shard added to another
//! ([`add_multiple`]). A product is the sum of what the byte's two halves give, each one of sixteen
//! values, and a vector shuffle looks up sixteen of those at once: AVX2 or SSSE3 where the CPU is
//! found to have it, NEON, which every 64-bit ARM has, and a table of all 256 elsewhere. All give
//! the same bytes.

#![deny(clippy::undocumented_unsafe_blocks)]

/// Powers and logarithms.
struct Field {
    exp: [u8; 512],
    log: [u8; 256],
}

const FIELD: Field = {
    let mut exp = [0; 512];
    let mut log = [0; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    Field { exp, log }
};

pub(crate) fn inverse(a: u8) -> u8 {
    FIELD.exp[255 - usize::from(FIELD.log[usize::from(a)])]
}

/// The multiples of a factor by the low half of a byte and by its high half.
#[derive(Clone, Copy)]
struct Halves {
    low: [u8; 16],
    high: [u8; 16],
}

/// Those of every factor.
static HALVES: [Halves; 256] = {
    let mut all = [Halves::of(0); 256];
    let mut factor = 1;
    while factor < 256 {
        all[factor] = Halves::of(factor as u8);
        factor += 1;
    }
    all
};

impl Halves {
    const fn of(factor: u8) -> Halves {
        let (mut low, mut high) = ([0; 16], [0; 16]);
        let mut byte = 1;
        while byte < 16 {
            low[byte] = product(byte as u8, factor);
            high[byte] = product((byte << 4) as u8, factor);
            byte += 1;
        }
        Halves { low, high }
    }

    fn times(&self, byte: u8) -> u8 {
        self.low[usize::from(byte & 15)] ^ self.high[usize::from(byte >> 4)]
    }
}

const fn product(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    FIELD.exp[FIELD.log[a as usize] as usize + FIELD.log[b as usize] as usize]
}

/// Add `factor` times `from` to `to`; the shorter of the two ends it, as if zeros followed.
pub(crate) fn add_multiple(to: &mut [u8], from: &[u8], factor: u8) {
    if factor == 0 {
        return;
    }
    let by = &HALVES[usize::from(factor)];
    let len = to.len().min(from.len());
    let (to, from) = (&mut to[..len], &from[..len]);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has AVX2, as was just asked.
            return unsafe { avx2(to, from, by) };
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: the CPU has SSSE3, as was just asked.
            return unsafe { ssse3(to, from, by) };
        }
        table(to, from, by);
    }
    #[cfg(target_arch = "aarch64")]
    neon(to, from, by);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    table(to, from, by);
}

/// Multiply every byte by `factor`.
pub(crate) fn scale(bytes: &mut [u8], factor: u8) {
    // a·f is a + a·(f + 1).
    let from = bytes.to_vec();
    add_multiple(bytes, &from, factor ^ 1);
}

/// [`add_multiple`] a byte at a time.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
fn table(to: &mut [u8], from: &[u8], by: &Halves) {
    let mut all = [0; 256];
    for (byte, product) in (0..=255).zip(&mut all) {
        *product = by.times(byte);
    }
    for (to, from) in to.iter_mut().zip(from) {
        *to ^= all[usize::from(*from)];
    }
}

/// What is left of a shard after its whole vectors.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn rest(to: &mut [u8], from: &[u8], by: &Halves) {
    for (to, from) in to.iter_mut().zip(from) {
        *to ^= by.times(*from);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn avx2(to: &mut [u8], from: &[u8], by: &Halves) {
    use std::arch::x86_64::*;
    let twice = |half: &[u8; 16]| {
        // SAFETY: a load without alignment of the array's 16 bytes.
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(half.as_ptr().cast()) })
    };
    let (low, high, mask) = (twice(&by.low), twice(&by.high), _mm256_set1_epi8(15));
    let (to, to_rest) = to.as_chunks_mut::<32>();
    let (from, from_rest) = from.as_chunks::<32>();
    for (to, from) in to.iter_mut().zip(from) {
        // SAFETY: loads without alignment of 32 bytes each, which the arrays have.
        let (sum, x) = unsafe {
            let sum = _mm256_loadu_si256(to.as_ptr().cast());
            (sum, _mm256_loadu_si256(from.as_ptr().cast()))
        };
        let a = _mm256_shuffle_epi8(low, _mm256_and_si256(x, mask));
        let b = _mm256_shuffle_epi8(high, _mm256_and_si256(_mm256_srli_epi64::<4>(x), mask));
        let sum = _mm256_xor_si256(sum, _mm256_xor_si256(a, b));
        // SAFETY: a store without alignment to the array's 32 bytes.
        unsafe { _mm256_storeu_si256(to.as_mut_ptr().cast(), sum) };
    }
    rest(to_rest, from_rest, by);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
fn ssse3(to: &mut [u8], from: &[u8], by: &Halves) {
    use std::arch::x86_64::*;
    // SAFETY: a load without alignment of the array's 16 bytes.
    let load = |bytes: &[u8; 16]| unsafe { _mm_loadu_si128(bytes.as_ptr().cast()) };
    let (low, high, mask) = (load(&by.low), load(&by.high), _mm_set1_epi8(15));
    let (to, to_rest) = to.as_chunks_mut::<16>();
    let (from, from_rest) = from.as_chunks::<16>();
    for (to, from) in to.iter_mut().zip(from) {
        let (sum, x) = (load(to), load(from));
        let a = _mm_shuffle_epi8(low, _mm_and_si128(x, mask));
        let b = _mm_shuffle_epi8(high, _mm_and_si128(_mm_srli_epi64::<4>(x), mask));
        let sum = _mm_xor_si128(sum, _mm_xor_si128(a, b));
        // SAFETY: a store without alignment to the array's 16 bytes.
        unsafe { _mm_storeu_si128(to.as_mut_ptr().cast(), sum) };
    }
    rest(to_rest, from_rest, by);
}

#[cfg(target_arch = "aarch64")]
fn neon(to: &mut [u8], from: &[u8], by: &Halves) {
    use std::arch::aarch64::*;
    let (to, to_rest) = to.as_chunks_mut::<16>();
    let (from, from_rest) = from.as_chunks::<16>();
    // SAFETY: NEON is in every aarch64 target this is built for, and each load and store is of an
    // array's 16 bytes.
    unsafe {
        let (low, high) = (vld1q_u8(by.low.as_ptr()), vld1q_u8(by.high.as_ptr()));
        for (to, from) in to.iter_mut().zip(from) {
            let x = vld1q_u8(from.as_ptr());
            let a = vqtbl1q_u8(low, vandq_u8(x, vdupq_n_u8(15)));
            let b = vqtbl1q_u8(high, vshrq_n_u8::<4>(x));
            let sum = veorq_u8(vld1q_u8(to.as_ptr()), veorq_u8(a, b));
            vst1q_u8(to.as_mut_ptr(), sum);
        }
    }
    rest(to_rest, from_rest, by);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Long multiplication, a bit at a time.
    fn long(a: u8, b: u8) -> u8 {
        let (mut a, mut out) = (u16::from(a), 0);
        for bit in 0..8 {
            if b >> bit & 1 == 1 {
                out ^= a;
            }
            a <<= 1;
            if a & 0x100 != 0 {
                a ^= 0x11D;
            }
        }
        out as u8
    }

    type Variant = fn(&mut [u8], &[u8], &Halves);

    /// Every variant this CPU runs.
    fn variants() -> Vec<(&'static str, Variant)> {
        let mut all: Vec<(&'static str, Variant)> = vec![("table", table)];
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: the CPU has AVX2.
                all.push(("avx2", |to, from, by| unsafe { avx2(to, from, by) }));
            }
            if std::arch::is_x86_feature_detected!("ssse3") {
                // SAFETY: the CPU has SSSE3.
                all.push(("ssse3", |to, from, by| unsafe { ssse3(to, from, by) }));
            }
        }
        #[cfg(target_arch = "aarch64")]
        all.push(("neon", neon));
        all
    }

    #[test]
    fn every_product_is_the_fields() {
        let bytes: Vec<u8> = (0..=255).collect();
        for (name, variant) in variants() {
            for factor in 0..=255 {
                let mut to = vec![0x5A; 256];
                variant(&mut to, &bytes, &Halves::of(factor));
                for (byte, to) in (0..=255).zip(to) {
                    assert_eq!(to, 0x5A ^ long(byte, factor), "{name} {byte} {factor}");
                }
            }
        }
        assert!((1..=255).all(|a| long(a, inverse(a)) == 1));
    }

    /// Whatever the length and wherever the shard begins in its datagram.
    #[test]
    fn no_length_or_place_changes_the_bytes() {
        let from: Vec<u8> = (0..200u8).map(|i| i.wrapping_mul(73) ^ 0xA5).collect();
        for (name, variant) in variants() {
            for start in 0..34 {
                for len in 0..100 {
                    let mut to: Vec<u8> = (0..200u8).rev().collect();
                    let mut want = to.clone();
                    for i in 0..len {
                        want[start / 2 + i] ^= product(from[start + i], 0x8E);
                    }
                    let at = start / 2;
                    variant(
                        &mut to[at..at + len],
                        &from[start..start + len],
                        &Halves::of(0x8E),
                    );
                    assert_eq!(to, want, "{name} {start} {len}");
                }
            }
        }
    }

    #[test]
    fn the_shorter_ends_it() {
        let mut to = [1; 40];
        add_multiple(&mut to, &[1; 33], 3);
        assert_eq!((to[32], to[33]), (2, 1));
        add_multiple(&mut to[..2], &[1; 33], 3);
        assert_eq!((to[1], to[2]), (1, 2));
        scale(&mut to, 7);
        assert_eq!((to[0], to[2], to[33]), (7, 14, 7));
        scale(&mut to, 0);
        assert_eq!(to, [0; 40]);
    }
}
