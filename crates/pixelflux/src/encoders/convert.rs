/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The color conversions the software sessions run on a frame: packed B,G,R,A or R,G,B,A rows
//! into 8-bit I420, I444, and NV12 through the `yuv` crate, and into 10-bit planes by the
//! fixed-point BT.709 arithmetic of [`Yuv10`], each split into horizontal bands converted on a
//! pool of as many threads ([`on_band_pool`]).
//!
//! **Bands.** Color conversion is a non-trivial slice of per-frame CPU, and one thread
//! converting a 4K frame stalls the frame there. The cut is horizontal because the planes are
//! row-major, so a band is a contiguous, non-overlapping sub-slice of every plane with no
//! per-row seam bookkeeping. [`band_heights`] keeps every band but the last an even number of
//! rows, so a 4:2:0 chroma pair never straddles a seam, and [`split_bands`] carves the source
//! and the planes along them.
//!
//! **SIMD.** The `yuv` crate picks its vector code (AVX2, SSE4.1, NEON) at run time itself.
//! The 10-bit kernel is one safe body, [`Yuv10::band`], compiled again for AVX-512BW and for AVX2
//! with `#[target_feature]` and chosen once by the CPU's features ([`yuv10_kernel`]): every
//! variant computes the same integers, so the picture is bit-exact whichever one runs, and the
//! module's only unsafe is the call into the variant the CPU was found to support. NEON is the
//! aarch64 baseline, so the body is vectorized for it as built.

#![deny(
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block,
    unsafe_op_in_unsafe_fn
)]

use rayon::prelude::*;
use yuv::{
    BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvError, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix,
};

/// Convert a packed buffer, B,G,R,A or with `rgba_input` R,G,B,A, to planar 8-bit YUV, 4:4:4
/// where `i444` or else 4:2:0, across up to `bands` threads.
///
/// `strides` gives the Y and chroma row pitches of the output planes (tightly packed for a
/// session's own buffers, padded for a library's); the chroma planes are `width` wide for 4:4:4
/// or `width / 2` for 4:2:0. `full_range` selects the signal range, **Full** for the 4:4:4
/// stream x264 and x265 declare and **Limited** for everything else. The matrix is **BT.709**,
/// whose primaries and transfer the sRGB desktop source already carries, unless `bt601` marks a
/// codec whose bitstream can name no other matrix (VP8). Every encoder declares the matrix it
/// was fed. The `yuv` crate converts in its **Fast** mode.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_to_yuv_mt(
    src: &[u8],
    src_stride: u32,
    width: usize,
    height: usize,
    rgba_input: bool,
    i444: bool,
    full_range: bool,
    bt601: bool,
    y_buf: &mut [u8],
    u_buf: &mut [u8],
    v_buf: &mut [u8],
    strides: (usize, usize),
    bands: usize,
) -> Result<(), YuvError> {
    let (y_stride, uv_stride) = strides;
    let range = if full_range {
        YuvRange::Full
    } else {
        YuvRange::Limited
    };
    let matrix = if bt601 {
        YuvStandardMatrix::Bt601
    } else {
        YuvStandardMatrix::Bt709
    };
    let convert = match (i444, rgba_input) {
        (true, true) => yuv::rgba_to_yuv444,
        (true, false) => yuv::bgra_to_yuv444,
        (false, true) => yuv::rgba_to_yuv420,
        (false, false) => yuv::bgra_to_yuv420,
    };
    let jobs = split_bands(
        &band_heights(height, bands),
        src,
        src_stride as usize,
        [y_buf, u_buf, v_buf],
        [y_stride, uv_stride, uv_stride],
        [false, !i444, !i444],
    );
    run_bands(bands, jobs, |(src, [y, u, v], h)| {
        let mut img = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y),
            y_stride: y_stride as u32,
            u_plane: BufferStoreMut::Borrowed(u),
            u_stride: uv_stride as u32,
            v_plane: BufferStoreMut::Borrowed(v),
            v_stride: uv_stride as u32,
            width: width as u32,
            height: h as u32,
        };
        convert(
            &mut img,
            src,
            src_stride,
            range,
            matrix,
            YuvConversionMode::Fast,
        )
    })
}

/// Convert a packed buffer, B,G,R,A or with `rgba_input` R,G,B,A, to 8-bit 4:2:0 BT.709 limited
/// range as NV12, a luma plane and an interleaved chroma one `strides` bytes a row, the picture
/// x264 encodes in place (`Nv12Planes`), in the bands [`convert_to_yuv_mt`] splits it into. Its
/// samples are the ones [`convert_to_yuv_mt`] writes to I420, the chroma interleaved.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_to_nv12_mt(
    src: &[u8],
    src_stride: u32,
    width: usize,
    height: usize,
    rgba_input: bool,
    y_buf: &mut [u8],
    uv_buf: &mut [u8],
    strides: (usize, usize),
    bands: usize,
) -> Result<(), YuvError> {
    let (y_stride, uv_stride) = strides;
    let convert = if rgba_input {
        yuv::rgba_to_yuv_nv12
    } else {
        yuv::bgra_to_yuv_nv12
    };
    let jobs = split_bands(
        &band_heights(height, bands),
        src,
        src_stride as usize,
        [y_buf, uv_buf],
        [y_stride, uv_stride],
        [false, true],
    );
    run_bands(bands, jobs, |(src, [y, uv], h)| {
        let mut img = YuvBiPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y),
            y_stride: y_stride as u32,
            uv_plane: BufferStoreMut::Borrowed(uv),
            uv_stride: uv_stride as u32,
            width: width as u32,
            height: h as u32,
        };
        convert(
            &mut img,
            src,
            src_stride,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Fast,
        )
    })
}

/// Convert a packed BGRA/RGBA buffer to planar 10-bit YUV (4:2:0 or 4:4:4) in 16-bit samples,
/// for the software encoders' 10-bit sessions, across up to `bands` threads as
/// [`convert_to_yuv_mt`] splits them.
///
/// The 10-bit samples are computed from the 8-bit source directly rather than widened from an
/// 8-bit conversion, so the two bits the encoder gains carry the precision an 8-bit Y, Cb, Cr
/// rounds away. The matrix is BT.709 at `full_range` or limited range, and a 4:2:0 chroma
/// sample is the conversion of the mean of its 2x2 block, which sites it at the block's
/// center as the 8-bit conversion does. `strides` are in samples.
#[allow(clippy::too_many_arguments)]
pub(crate) fn convert_to_yuv10_mt(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    rgba_input: bool,
    i444: bool,
    full_range: bool,
    y_buf: &mut [u16],
    u_buf: &mut [u16],
    v_buf: &mut [u16],
    strides: (usize, usize),
    bands: usize,
) {
    let yuv10 = Yuv10::new(width, src_stride, strides, rgba_input, i444, full_range);
    let kernel = yuv10_kernel();
    let jobs = split_bands(
        &band_heights(height, bands),
        src,
        src_stride,
        [y_buf, u_buf, v_buf],
        [strides.0, strides.1, strides.1],
        [false, !i444, !i444],
    );
    run_bands(bands, jobs, |(src, [y, u, v], h)| {
        // SAFETY: `yuv10_kernel` gives a variant only on a CPU with the features it was
        // compiled for.
        unsafe { kernel(&yuv10, src, y, u, v, h) };
        Ok(())
    })
    .unwrap_or_else(|never: std::convert::Infallible| match never {});
}

/// The fixed-point scale of the 10-bit conversion's coefficients.
const YUV10_SHIFT: u32 = 14;

/// The BT.709 coefficients that take 8-bit R, G, B to 10-bit Y, Cb, Cr at `full_range` or
/// limited range, scaled by `1 << YUV10_SHIFT`: a row each for Y, Cb, and Cr, then the luma
/// offset. The chroma offset is the 10-bit midpoint at either range.
fn yuv10_coefficients(full_range: bool) -> ([[i32; 3]; 3], i32) {
    const KR: f64 = 0.2126;
    const KB: f64 = 0.0722;
    const KG: f64 = 1.0 - KR - KB;
    let (luma, chroma, offset) = if full_range {
        (1023.0 / 255.0, 1023.0 / 255.0, 0)
    } else {
        (876.0 / 255.0, 896.0 / 255.0, 64)
    };
    let fixed = |k: f64| (k * f64::from(1 << YUV10_SHIFT)).round() as i32;
    let (cb, cr) = (chroma / (2.0 * (1.0 - KB)), chroma / (2.0 * (1.0 - KR)));
    (
        [
            [fixed(luma * KR), fixed(luma * KG), fixed(luma * KB)],
            [fixed(-cb * KR), fixed(-cb * KG), fixed(cb * (1.0 - KB))],
            [fixed(cr * (1.0 - KR)), fixed(-cr * KG), fixed(-cr * KB)],
        ],
        offset,
    )
}

/// The layout and coefficients of a 10-bit conversion, which [`Self::band`] applies to each
/// band.
#[derive(Clone, Copy)]
struct Yuv10 {
    width: usize,
    src_stride: usize,
    /// The luma and chroma row pitches, in samples.
    strides: (usize, usize),
    /// The byte of a pixel holding red, and the one holding blue.
    ri: usize,
    bi: usize,
    i444: bool,
    /// [`yuv10_coefficients`]: a row each for Y, Cb, and Cr.
    k: [[i32; 3]; 3],
    y_offset: i32,
}

/// A variant of [`Yuv10::band`], unsafe to call on a CPU without the features it was compiled
/// for.
type Yuv10Kernel = unsafe fn(&Yuv10, &[u8], &mut [u16], &mut [u16], &mut [u16], usize);

impl Yuv10 {
    fn new(
        width: usize,
        src_stride: usize,
        strides: (usize, usize),
        rgba_input: bool,
        i444: bool,
        full_range: bool,
    ) -> Self {
        let (k, y_offset) = yuv10_coefficients(full_range);
        let (ri, bi) = if rgba_input { (0, 2) } else { (2, 0) };
        Self {
            width,
            src_stride,
            strides,
            ri,
            bi,
            i444,
            k,
            y_offset,
        }
    }

    /// Convert `h` rows of `src` into the band's planes: the body every variant compiles.
    #[inline(always)]
    fn band(&self, src: &[u8], y: &mut [u16], u: &mut [u16], v: &mut [u16], h: usize) {
        let Self {
            width,
            src_stride,
            strides: (y_stride, uv_stride),
            ri,
            bi,
            i444,
            k,
            y_offset,
        } = *self;
        let half = 1 << (YUV10_SHIFT - 1);
        let luma = |r: i32, g: i32, b: i32| {
            ((k[0][0] * r + k[0][1] * g + k[0][2] * b + half) >> YUV10_SHIFT) + y_offset
        };
        let chroma = |row: &[i32; 3], r: i32, g: i32, b: i32, shift: u32| {
            (((row[0] * r + row[1] * g + row[2] * b + (1 << (shift - 1))) >> shift) + 512)
                .clamp(0, 1023) as u16
        };
        for row in 0..h {
            let line = &src[row * src_stride..row * src_stride + width * 4];
            let out = &mut y[row * y_stride..row * y_stride + width];
            for (px, y) in line.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
                *y = luma(i32::from(px[ri]), i32::from(px[1]), i32::from(px[bi])) as u16;
            }
        }
        if i444 {
            for row in 0..h {
                let line = &src[row * src_stride..row * src_stride + width * 4];
                let cb = &mut u[row * uv_stride..row * uv_stride + width];
                let cr = &mut v[row * uv_stride..row * uv_stride + width];
                for ((px, cb), cr) in line
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(cb.iter_mut())
                    .zip(cr.iter_mut())
                {
                    let (r, g, b) = (i32::from(px[ri]), i32::from(px[1]), i32::from(px[bi]));
                    *cb = chroma(&k[1], r, g, b, YUV10_SHIFT);
                    *cr = chroma(&k[2], r, g, b, YUV10_SHIFT);
                }
            }
            return;
        }
        let cw = width.div_ceil(2);
        for row in 0..h.div_ceil(2) {
            let top = &src[2 * row * src_stride..2 * row * src_stride + width * 4];
            let below = (2 * row + 1).min(h - 1);
            let bottom = &src[below * src_stride..below * src_stride + width * 4];
            let cb = &mut u[row * uv_stride..row * uv_stride + cw];
            let cr = &mut v[row * uv_stride..row * uv_stride + cw];
            for (col, (cb, cr)) in cb.iter_mut().zip(cr.iter_mut()).enumerate() {
                let left = 8 * col;
                let right = (left + 4).min(width * 4 - 4);
                let sum = |i: usize| {
                    i32::from(top[left + i])
                        + i32::from(top[right + i])
                        + i32::from(bottom[left + i])
                        + i32::from(bottom[right + i])
                };
                let (r, g, b) = (sum(ri), sum(1), sum(bi));
                *cb = chroma(&k[1], r, g, b, YUV10_SHIFT + 2);
                *cr = chroma(&k[2], r, g, b, YUV10_SHIFT + 2);
            }
        }
    }

    /// [`Self::band`] for the target's baseline.
    fn baseline(&self, src: &[u8], y: &mut [u16], u: &mut [u16], v: &mut [u16], h: usize) {
        self.band(src, y, u, v, h);
    }

    /// [`Self::band`] vectorized for AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn avx2(&self, src: &[u8], y: &mut [u16], u: &mut [u16], v: &mut [u16], h: usize) {
        self.band(src, y, u, v, h);
    }

    /// [`Self::band`] vectorized for AVX-512BW.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx512bw")]
    fn avx512(&self, src: &[u8], y: &mut [u16], u: &mut [u16], v: &mut [u16], h: usize) {
        self.band(src, y, u, v, h);
    }
}

/// Every variant of [`Yuv10::band`] this CPU runs, by name, the widest first and the baseline
/// last.
fn yuv10_kernels() -> Vec<(&'static str, Yuv10Kernel)> {
    #[cfg(target_arch = "x86_64")]
    let wide: [(&str, bool, Yuv10Kernel); 2] = [
        (
            "avx512bw",
            std::arch::is_x86_feature_detected!("avx512bw"),
            Yuv10::avx512,
        ),
        (
            "avx2",
            std::arch::is_x86_feature_detected!("avx2"),
            Yuv10::avx2,
        ),
    ];
    #[cfg(not(target_arch = "x86_64"))]
    let wide: [(&str, bool, Yuv10Kernel); 0] = [];
    let baseline: (&str, bool, Yuv10Kernel) = ("baseline", true, Yuv10::baseline);
    wide.into_iter()
        .chain([baseline])
        .filter_map(|(name, runs, kernel)| runs.then_some((name, kernel)))
        .collect()
}

/// The widest variant of [`Yuv10::band`] this CPU runs, chosen the first time it is asked for.
fn yuv10_kernel() -> Yuv10Kernel {
    static KERNEL: std::sync::OnceLock<Yuv10Kernel> = std::sync::OnceLock::new();
    *KERNEL.get_or_init(|| yuv10_kernels()[0].1)
}

/// The bytes of `samples` in memory order, as a library reading 16-bit planes takes them.
#[cfg(feature = "gpl")]
pub(crate) fn sample_bytes(samples: &[u16]) -> &[u8] {
    // SAFETY: a `u16` slice's bytes are initialized, every byte is a valid `u8` at any
    // alignment, and the length spans exactly the samples' bytes.
    unsafe { std::slice::from_raw_parts(samples.as_ptr().cast(), size_of_val(samples)) }
}

/// The bytes of a picture buffer kept in 64-bit words, so that its planes can start aligned,
/// in memory order.
#[cfg(feature = "gpl")]
pub(crate) fn word_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as `sample_bytes`; and any bytes written to them leave valid `u64`s.
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), size_of_val(words)) }
}

/// `bytes` as the 16-bit samples they hold, a trailing odd byte left out. Panics where they do
/// not start on a sample's alignment.
#[cfg(feature = "gpl")]
pub(crate) fn samples_mut(bytes: &mut [u8]) -> &mut [u16] {
    assert!(
        bytes.as_ptr().cast::<u16>().is_aligned(),
        "samples start aligned"
    );
    // SAFETY: aligned as asserted, within `bytes`, whose borrow it takes over, and every pair
    // of bytes is a valid `u16`.
    unsafe { std::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast(), bytes.len() / 2) }
}

/// The rows of each band a conversion of `height` rows splits into for up to `bands` threads:
/// `height / bands` floored to an even number and at least 2 (a band under 2 rows is not worth
/// a task), the last band taking the rest wherever fewer than a band and 2 rows would be left
/// after it. One band where `bands <= 1` or the image fits one.
pub(crate) fn band_heights(height: usize, bands: usize) -> Vec<usize> {
    let band_h = ((height / bands.max(1)) & !1).max(2);
    if bands <= 1 || height <= band_h {
        return vec![height];
    }
    let mut heights = Vec::with_capacity(bands + 1);
    let mut row = 0;
    while row < height {
        let h = if height - row < band_h + 2 {
            height - row
        } else {
            band_h
        };
        heights.push(h);
        row += h;
    }
    heights
}

/// A band's source rows, its rows of each plane, and its height.
type Band<'a, S, const N: usize> = (&'a [u8], [&'a mut [S]; N], usize);

/// Carve `src` (`src_stride` bytes a row) and `planes` (`strides` samples a row, those
/// `halved` holding a row for every two of the picture's) into bands of `heights` rows.
///
/// Each band's planes end with its rows, or with the plane where its last row is short of a
/// stride: the `yuv` crate writes every row of the planes it is handed. The last band reads
/// whatever of `src` is left, which may end short of a stride too.
fn split_bands<'a, S, const N: usize>(
    heights: &[usize],
    mut src: &'a [u8],
    src_stride: usize,
    mut planes: [&'a mut [S]; N],
    strides: [usize; N],
    halved: [bool; N],
) -> Vec<Band<'a, S, N>> {
    let mut bands = Vec::with_capacity(heights.len());
    for (i, &h) in heights.iter().enumerate() {
        let band = if i + 1 == heights.len() {
            std::mem::take(&mut src)
        } else {
            let (band, rest) = src.split_at(h * src_stride);
            src = rest;
            band
        };
        let band_planes = std::array::from_fn(|p| {
            let rows = if halved[p] { h.div_ceil(2) } else { h };
            let plane = std::mem::take(&mut planes[p]);
            let (band, rest) = plane.split_at_mut((rows * strides[p]).min(plane.len()));
            planes[p] = rest;
            band
        });
        bands.push((band, band_planes, h));
    }
    bands
}

/// Convert each of `jobs` with `convert`: on the calling thread where there is one, else on the
/// pool of `bands` threads ([`on_band_pool`]), the first error found winning.
fn run_bands<B: Send, E: Send>(
    bands: usize,
    jobs: Vec<B>,
    convert: impl Fn(B) -> Result<(), E> + Send + Sync,
) -> Result<(), E> {
    if jobs.len() <= 1 {
        return jobs.into_iter().try_for_each(convert);
    }
    on_band_pool(bands, || jobs.into_par_iter().try_for_each(convert))
}

/// The most bands a conversion keeps a pool for ([`on_band_pool`]); more run on rayon's global
/// pool. A session converts in as many bands as its encode threads, eight at most
/// (`session::threads_up_to`).
const MAX_POOLED_BANDS: usize = 16;

/// Run `convert`, a conversion's parallel bands, on a pool of `bands` threads: one a band
/// count, built the first time a conversion asks for it and kept for the process.
///
/// rayon's global pool has a thread per CPU. Handed a frame's bands, it also wakes the threads
/// it has no band for, and those spin before they sleep again, a cost that grows with the CPUs
/// rather than the bands. On a pool of as many threads as bands, each thread takes a band.
/// Where the pool cannot be built, or `bands` is over `MAX_POOLED_BANDS`, the bands run on the
/// global pool.
///
/// A conversion called on a rayon pool's thread keeps to that pool: the forked child that
/// `encodes_in_child` probes an encoder in installs one, since a pool built before the fork
/// has no threads in the child.
pub(crate) fn on_band_pool<R: Send>(bands: usize, convert: impl FnOnce() -> R + Send) -> R {
    if rayon::current_thread_index().is_some() {
        return convert();
    }
    static POOLS: [std::sync::OnceLock<Option<rayon::ThreadPool>>; MAX_POOLED_BANDS + 1] =
        [const { std::sync::OnceLock::new() }; MAX_POOLED_BANDS + 1];
    let pool = POOLS.get(bands).and_then(|pool| {
        pool.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(bands)
                .thread_name(|_| "pixelflux-csc".into())
                .build()
                .map_err(|e| eprintln!("[software] no {bands}-thread conversion pool: {e}"))
                .ok()
        })
        .as_ref()
    });
    match pool {
        Some(pool) => pool.install(convert),
        None => convert(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A conversion's bands run on a pool of as many threads; a count past the pooled ones runs
    /// on the global pool, and a conversion already on a pool, such as the forked encoder
    /// probe's, stays on it.
    #[test]
    fn bands_convert_on_a_pool_of_as_many_threads() {
        let on_pool = || {
            (
                rayon::current_num_threads(),
                rayon::current_thread_index().is_some(),
            )
        };
        for bands in [2usize, 4, 7] {
            assert_eq!(on_band_pool(bands, on_pool), (bands, true), "{bands} bands");
            let named = on_band_pool(bands, || std::thread::current().name().map(str::to_owned));
            assert_eq!(named.as_deref(), Some("pixelflux-csc"));
        }
        let past = MAX_POOLED_BANDS + 1;
        assert_eq!(
            on_band_pool(past, on_pool),
            (rayon::current_num_threads(), false),
            "{past} bands run where they are called"
        );
        let own = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("pool");
        assert_eq!(
            own.install(|| on_band_pool(4, on_pool)),
            (1, true),
            "a conversion on a pool keeps to it"
        );
    }

    /// The host convert sites chroma at the center of the block on both its paths, the
    /// single-threaded one and the banded one, and a band boundary never splits a chroma pair.
    #[test]
    fn the_host_convert_sites_chroma_at_the_block_center() {
        let (w, h) = (64usize, 64usize);
        let bgra = crate::encoders::chroma_siting::bgra(w, h);
        for bands in [1usize, 4, 7] {
            let (mut yp, mut up, mut vp) =
                (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
            convert_to_yuv_mt(
                &bgra,
                (w * 4) as u32,
                w,
                h,
                false,
                false,
                false,
                false,
                &mut yp,
                &mut up,
                &mut vp,
                (w, w / 2),
                bands,
            )
            .expect("convert");
            let worst = up
                .iter()
                .zip(&vp)
                .map(|(&u, &v)| (f64::from(u) - 128.0).hypot(f64::from(v) - 128.0))
                .fold(0.0f64, f64::max);
            assert!(
                worst <= 2.0,
                "{bands} bands: chroma sits {worst:.1} off neutral"
            );
        }
    }

    /// The 10-bit conversion against the BT.709 arithmetic it implements, at both ranges and
    /// both chroma formats: every sample within one code value, a 4:2:0 chroma sample being
    /// the conversion of its block's mean, and the same picture whatever the band count.
    #[test]
    fn ten_bit_conversion_matches_bt709() {
        let (w, h) = (34usize, 18usize);
        let mut bgra = vec![0u8; w * h * 4];
        let mut seed = 0x2545_f491u32;
        for px in bgra.as_chunks_mut::<4>().0 {
            for c in px.iter_mut().take(3) {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *c = (seed >> 11) as u8;
            }
            px[3] = 255;
        }
        let reference = |r: f64, g: f64, b: f64, full: bool| {
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let (cb, cr) = ((b - y) / 1.8556, (r - y) / 1.5748);
            if full {
                (
                    y * 1023.0 / 255.0,
                    512.0 + cb * 1023.0 / 255.0,
                    512.0 + cr * 1023.0 / 255.0,
                )
            } else {
                (
                    64.0 + y * 876.0 / 255.0,
                    512.0 + cb * 896.0 / 255.0,
                    512.0 + cr * 896.0 / 255.0,
                )
            }
        };
        let rgb = |x: usize, y: usize| {
            let p = &bgra[(y * w + x) * 4..];
            (f64::from(p[2]), f64::from(p[1]), f64::from(p[0]))
        };
        for full in [false, true] {
            for i444 in [false, true] {
                let (cw, ch) = if i444 { (w, h) } else { (w / 2, h / 2) };
                let convert = |bands: usize| {
                    let (mut y, mut u, mut v) =
                        (vec![0u16; w * h], vec![0u16; cw * ch], vec![0u16; cw * ch]);
                    convert_to_yuv10_mt(
                        &bgra,
                        w * 4,
                        w,
                        h,
                        false,
                        i444,
                        full,
                        &mut y,
                        &mut u,
                        &mut v,
                        (w, cw),
                        bands,
                    );
                    (y, u, v)
                };
                let (y, u, v) = convert(1);
                assert_eq!(
                    (y.clone(), u.clone(), v.clone()),
                    convert(4),
                    "bands change nothing"
                );
                for row in 0..h {
                    for col in 0..w {
                        let (r, g, b) = rgb(col, row);
                        let want = reference(r, g, b, full).0;
                        assert!((f64::from(y[row * w + col]) - want).abs() <= 1.0, "luma");
                    }
                }
                for row in 0..ch {
                    for col in 0..cw {
                        let (r, g, b) = if i444 {
                            rgb(col, row)
                        } else {
                            let mut sum = (0.0, 0.0, 0.0);
                            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                                let p = rgb(2 * col + dx, 2 * row + dy);
                                sum = (sum.0 + p.0 / 4.0, sum.1 + p.1 / 4.0, sum.2 + p.2 / 4.0);
                            }
                            sum
                        };
                        let (_, cb, cr) = reference(r, g, b, full);
                        assert!((f64::from(u[row * cw + col]) - cb).abs() <= 1.0, "cb");
                        assert!((f64::from(v[row * cw + col]) - cr).abs() <= 1.0, "cr");
                    }
                }
            }
        }
    }

    /// The NV12 conversion x264 encodes in place writes the samples the I420 one does, its
    /// chroma interleaved, from either byte order, at any band count and into padded rows.
    #[test]
    fn the_nv12_convert_writes_the_i420_samples_interleaved() {
        use crate::encoders::software::Nv12Planes;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for (w, h) in [(64usize, 64usize), (130, 66), (1920, 1080)] {
            if cfg!(miri) && w > 256 {
                continue;
            }
            let pixels: Vec<u8> = (0..w * h * 4)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for rgba in [false, true] {
                let (mut yp, mut up, mut vp) =
                    (vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]);
                convert_to_yuv_mt(
                    &pixels,
                    (w * 4) as u32,
                    w,
                    h,
                    rgba,
                    false,
                    false,
                    false,
                    &mut yp,
                    &mut up,
                    &mut vp,
                    (w, w / 2),
                    1,
                )
                .expect("I420");
                for bands in [1usize, 4, 7] {
                    let mut nv12 = Nv12Planes::new(w, h);
                    let strides = (nv12.stride[0], nv12.stride[1]);
                    let (y, uv) = nv12.planes_mut();
                    convert_to_nv12_mt(&pixels, (w * 4) as u32, w, h, rgba, y, uv, strides, bands)
                        .expect("NV12");
                    let (y, uv) = nv12.planes();
                    for row in 0..h {
                        assert_eq!(
                            &y[row * strides.0..][..w],
                            &yp[row * w..][..w],
                            "{w}x{h} rgba {rgba}: luma row {row}"
                        );
                    }
                    for row in 0..h / 2 {
                        let line = &uv[row * strides.1..][..w];
                        let (u, v) = (&up[row * w / 2..][..w / 2], &vp[row * w / 2..][..w / 2]);
                        assert!(
                            line.chunks(2)
                                .zip(u.iter().zip(v))
                                .all(|(c, (u, v))| c == [*u, *v]),
                            "{w}x{h} rgba {rgba}, {bands} bands: chroma row {row}"
                        );
                    }
                }
            }
        }
    }

    /// A `width` x `height` picture of noise from `seed`, `stride` bytes a row, starting
    /// `offset` bytes into the buffer and its last row ending the buffer, short of a stride.
    fn noise(width: usize, height: usize, stride: usize, offset: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        let len = offset + stride * (height - 1) + width * 4;
        std::iter::repeat_with(|| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .take(len)
        .collect()
    }

    /// A plane of `width` x `height` samples and two rows past them, which no conversion may
    /// touch, all 7.
    fn margined<T: Clone + From<u8>>(width: usize, height: usize) -> Vec<T> {
        vec![T::from(7); width * (height + 2)]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: if cfg!(miri) { 4 } else { 256 },
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// Every 10-bit variant this CPU runs writes the samples the baseline does, bit for
        /// bit, over odd sizes, padded rows, and unaligned starts.
        #[test]
        fn every_ten_bit_variant_writes_the_baselines_samples(
            width in 1usize..72,
            height in 1usize..20,
            pad in 0usize..9,
            offset in 0usize..4,
            rgba: bool,
            i444: bool,
            full: bool,
            seed: u64,
        ) {
            let stride = width * 4 + pad;
            let buf = noise(width, height, stride, offset, seed);
            let (cw, ch) = if i444 {
                (width, height)
            } else {
                (width.div_ceil(2), height.div_ceil(2))
            };
            let yuv10 = Yuv10::new(width, stride, (width, cw), rgba, i444, full);
            let kernels = yuv10_kernels();
            let convert = |kernel: Yuv10Kernel| {
                let mut planes = [vec![0u16; width * height], vec![0; cw * ch], vec![0; cw * ch]];
                let [y, u, v] = planes.each_mut();
                // SAFETY: `yuv10_kernels` lists the variants this CPU has the features of.
                unsafe { kernel(&yuv10, &buf[offset..], y, u, v, height) };
                planes
            };
            let baseline = convert(kernels[kernels.len() - 1].1);
            for (name, kernel) in kernels {
                prop_assert_eq!(&convert(kernel), &baseline, "{}", name);
            }
        }

        /// A conversion split into bands writes the samples one band does, at 8 bits into
        /// I420, I444, and NV12 and at 10 bits, from either byte order, over odd sizes and
        /// unaligned starts, and writes no row of its planes past the picture's.
        #[test]
        fn bands_write_the_samples_one_band_does(
            width in 1usize..80,
            height in 1usize..48,
            pad in 0usize..9,
            offset in 0usize..4,
            bands in 2usize..6,
            rgba: bool,
            i444: bool,
            full: bool,
            seed: u64,
        ) {
            let stride = width * 4 + pad;
            let buf = noise(width, height, stride, offset, seed);
            let src = &buf[offset..];
            let (cw, ch) = if i444 {
                (width, height)
            } else {
                (width.div_ceil(2), height.div_ceil(2))
            };
            let eight = |bands: usize| {
                let mut planes = [margined(width, height), margined(cw, ch), margined(cw, ch)];
                let [y, u, v] = planes.each_mut();
                let converted = convert_to_yuv_mt(
                    src, stride as u32, width, height, rgba, i444, full, false, y, u, v,
                    (width, cw), bands,
                );
                (converted.is_ok(), planes)
            };
            let one = eight(1);
            prop_assert!(one.0);
            prop_assert!(one.1[0][width * height..].iter().all(|&s| s == 7));
            prop_assert!(one.1[1][cw * ch..].iter().all(|&s| s == 7));
            prop_assert_eq!(eight(bands), one);
            let uv = 2 * width.div_ceil(2);
            let nv12 = |bands: usize| {
                let mut planes = [margined(width, height), margined(uv, height.div_ceil(2))];
                let [y, uv_plane] = planes.each_mut();
                let converted = convert_to_nv12_mt(
                    src, stride as u32, width, height, rgba, y, uv_plane, (width, uv), bands,
                );
                (converted.is_ok(), planes)
            };
            let one = nv12(1);
            prop_assert!(one.0);
            prop_assert!(one.1[1][uv * height.div_ceil(2)..].iter().all(|&s| s == 7));
            prop_assert_eq!(nv12(bands), one);
            let ten = |bands: usize| {
                let mut planes = [margined(width, height), margined(cw, ch), margined(cw, ch)];
                let [y, u, v] = planes.each_mut();
                convert_to_yuv10_mt(
                    src, stride, width, height, rgba, i444, full, y, u, v, (width, cw), bands,
                );
                planes
            };
            let one = ten(1);
            prop_assert!(one[2][cw * ch..].iter().all(|&s| s == 7u16));
            prop_assert_eq!(ten(bands), one);
        }
    }

    /// The byte views of samples and of a picture's words are their memory, in order, and a
    /// sample view of bytes takes their whole samples.
    #[cfg(feature = "gpl")]
    #[test]
    fn byte_views_are_the_values_in_memory_order() {
        let samples = [0x0102u16, 0x0304, 0xfffe];
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
        assert_eq!(sample_bytes(&samples), bytes.as_slice());
        assert!(sample_bytes(&[]).is_empty());
        let mut words = [0u64; 2];
        word_bytes_mut(&mut words)[2..8].copy_from_slice(&bytes);
        let view = samples_mut(&mut word_bytes_mut(&mut words)[2..9]);
        assert_eq!(view, &samples);
        view[0] = 7;
        assert_eq!(words[0].to_ne_bytes()[2..4], 7u16.to_ne_bytes());
    }
}
