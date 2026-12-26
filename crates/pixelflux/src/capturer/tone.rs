/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An HDR picture shown at 8 bits.
//!
//! The desktop of an HDR monitor is composed in linear scRGB, 1.0 at 80 nits, with SDR white at
//! the luminance the user set. A capture asked for 8 bits clips it at 1.0: everything brighter
//! than 80 nits, the white of every window among it, burns out. The picture is taken in floats
//! instead and mapped here: what is no brighter than SDR white comes out as an SDR monitor
//! shows it, to the bit, and a highlight above keeps its hue and turns toward white the brighter
//! it is. The shader of a capture ([`HLSL`]) and [`map`] are the same function, which a test on
//! the capture's system holds them to.

/// The share of the way to white a highlight `peak` times SDR white goes.
fn whitening(peak: f32) -> f32 {
    let over = 1.0 - 1.0 / peak;
    over * over
}

/// The sRGB transfer function.
fn encode(v: f32) -> f32 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// The 8-bit sRGB color of the linear scRGB `rgb` on a desktop whose SDR white is `white` times
/// scRGB's.
pub fn map(rgb: [f32; 3], white: f32) -> [u8; 3] {
    let rgb = rgb.map(|v| (v / white.max(1.0e-3)).max(0.0));
    let peak = rgb.into_iter().fold(1.0, f32::max);
    let toward = whitening(peak);
    rgb.map(|v| {
        let v = v / peak;
        (encode(v + (1.0 - v) * toward) * 255.0).round() as u8
    })
}

/// [`map`] as the shader's `float3 tone(float3 rgb)`, with `white` a constant it declares.
pub const HLSL: &str = "
float3 tone(float3 rgb) {
    rgb = max(rgb / max(white, 1.0e-3), 0.0);
    float peak = max(max(max(rgb.r, rgb.g), rgb.b), 1.0);
    float over = 1.0 - 1.0 / peak;
    rgb = lerp(rgb / peak, 1.0, over * over);
    return rgb <= 0.0031308 ? rgb * 12.92 : 1.055 * pow(rgb, 1.0 / 2.4) - 0.055;
}
";

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(v: u8) -> f32 {
        let v = f32::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    /// Every SDR gray and primary comes out as it went in, whatever SDR white the user set.
    #[test]
    fn sdr_content_is_unchanged() {
        for white in [1.0, 2.5, 6.0] {
            for v in 0..=255u8 {
                for keep in [[1.0, 1.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 1.0]] {
                    let rgb = keep.map(|k| linear(v) * k * white);
                    let want = keep.map(|k| (encode(linear(v) * k) * 255.0).round() as u8);
                    assert_eq!(map(rgb, white), want, "{v} at white {white}");
                }
            }
        }
    }

    /// A highlight never falls below the white it is brighter than, keeps the order of its
    /// channels, and turns toward white as it brightens.
    #[test]
    fn highlights_brighten_toward_white() {
        let mut before = 0;
        for step in 0..60 {
            let peak = 1.0 + step as f32 * 0.5;
            assert_eq!(map([peak; 3], 1.0), [255; 3]);
            let [r, g, b] = map([peak, peak * 0.25, 0.0], 1.0);
            assert_eq!(r, 255);
            assert!(r >= g && g >= b && b >= before, "{r} {g} {b} at {peak}");
            before = b;
        }
        assert!(before > 200, "the brightest is nearly white");
    }

    /// A color outside sRGB, negative in a channel, and a white never set are still colors.
    #[test]
    fn odd_values_stay_in_range() {
        assert_eq!(map([-0.5, 0.0, 1.0], 1.0), [0, 0, 255]);
        assert_eq!(map([0.0; 3], 0.0), [0; 3]);
    }
}
