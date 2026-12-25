/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The pointer's picture: what a cursor sink is handed (`sink::CursorImage`) from what a system
//! has of it.

/// A pointer's `size` picture of premultiplied ARGB with its hotspot at `hot` as the payload a
/// cursor sink takes: cropped to the visible bounding box (hotspot
/// re-based to it), downscaled so the longest edge fits `cap`, un-premultiplied, and
/// PNG-encoded. Scaling runs in premultiplied space — per-channel filtering is only linear
/// there, and fully transparent texels cannot bleed dark fringes into edges — and straight
/// alpha is produced last, since that is what PNG carries. A fully transparent image is an
/// intentional pointer hide.
pub fn to_png(
    argb: &[u32],
    (w, h): (usize, usize),
    hot: (i32, i32),
    cap: i32,
) -> (&'static str, Vec<u8>, i32, i32) {
    if w == 0 || h == 0 || argb.len() < w * h {
        return ("hide", Vec::new(), 0, 0);
    }
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if argb[y * w + x] != 0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x0 > x1 || y0 > y1 {
        return ("hide", Vec::new(), 0, 0);
    }
    let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let p = argb[y * w + x];
            rgba.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
        }
    }
    let mut hot_x = hot.0 - x0 as i32;
    let mut hot_y = hot.1 - y0 as i32;
    let mut image = match image::RgbaImage::from_raw(cw as u32, ch as u32, rgba) {
        Some(i) => i,
        None => return ("error", Vec::new(), 0, 0),
    };
    if cap > 0 && (cw > cap as usize || ch > cap as usize) {
        let scale = cap as f32 / cw.max(ch) as f32;
        let nw = ((cw as f32 * scale) as u32).max(1);
        let nh = ((ch as f32 * scale) as u32).max(1);
        image = image::imageops::resize(&image, nw, nh, image::imageops::FilterType::Lanczos3);
        hot_x = (hot_x as f32 * scale) as i32;
        hot_y = (hot_y as f32 * scale) as i32;
    }
    crate::unpremultiply_rgba(&mut image);
    // A hotspot can lie outside the visible bbox (its neighborhood was cropped as
    // fully transparent). Consumers treat the hotspot as an offset INTO the
    // bitmap, so clamp to the cropped bounds instead of emitting off-image
    // coordinates.
    let hot_x = hot_x.clamp(0, image.width() as i32 - 1);
    let hot_y = hot_y.clamp(0, image.height() as i32 - 1);
    let mut png = Vec::new();
    match image.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png) {
        Ok(()) => ("png", png, hot_x, hot_y),
        Err(_) => ("error", Vec::new(), 0, 0),
    }
}

/// The premultiplied ARGB of a pointer the system keeps as a color picture of B,G,R,A rows beside
/// a mask, each row of `mask` one value a pixel, whose set ones show the screen.
///
/// Where no pixel has any alpha, the picture is of the kind that has none, and the mask alone
/// says what shows. A masked pixel with a color inverts the screen by it, which a picture laid
/// over a video cannot, and is drawn as [`inverted`] does.
pub fn from_color(bgra: &[[u8; 4]], mask: &[bool], width: usize) -> Vec<u32> {
    let alpha = bgra.iter().any(|p| p[3] != 0);
    if alpha {
        return bgra
            .iter()
            .map(|p| {
                let a = u32::from(p[3]);
                let of = |c: u8| (u32::from(c) * a + 127) / 255;
                a << 24 | of(p[2]) << 16 | of(p[1]) << 8 | of(p[0])
            })
            .collect();
    }
    let inverts: Vec<bool> = bgra
        .iter()
        .zip(mask)
        .map(|(p, &masked)| masked && p[..3] != [0; 3])
        .collect();
    let shown = bgra
        .iter()
        .zip(mask)
        .map(|(p, &masked)| {
            let color = u32::from(p[2]) << 16 | u32::from(p[1]) << 8 | u32::from(p[0]);
            if masked { 0 } else { 0xff00_0000 | color }
        })
        .collect();
    inverted(shown, &inverts, width)
}

/// The premultiplied ARGB of a black and white pointer: a pixel shows the screen where `and` is
/// set, inverted where `xor` is set too, and else is white where `xor` is set and black where not.
pub fn from_masks(and: &[bool], xor: &[bool], width: usize) -> Vec<u32> {
    let inverts: Vec<bool> = and.iter().zip(xor).map(|(&a, &x)| a && x).collect();
    let shown = and
        .iter()
        .zip(xor)
        .map(|(&a, &x)| match (a, x) {
            (true, _) => 0,
            (false, true) => 0xffff_ffff,
            (false, false) => 0xff00_0000,
        })
        .collect();
    inverted(shown, &inverts, width)
}

/// Draw the pixels that invert the screen black, with white around them wherever nothing else
/// shows: legible over any video, as the inverting ones are, the text beam's among them.
fn inverted(mut shown: Vec<u32>, inverts: &[bool], width: usize) -> Vec<u32> {
    if width == 0 {
        return shown;
    }
    let height = shown.len() / width;
    for at in (0..shown.len()).filter(|&at| inverts[at]) {
        shown[at] = 0xff00_0000;
        let (x, y) = (at % width, at / width);
        for v in y.saturating_sub(1)..(y + 2).min(height) {
            for u in x.saturating_sub(1)..(x + 2).min(width) {
                let beside = v * width + u;
                if shown[beside] == 0 && !inverts[beside] {
                    shown[beside] = 0xffff_ffff;
                }
            }
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with alpha is premultiplied, whatever its mask says.
    #[test]
    fn a_color_pointer_keeps_its_alpha() {
        let bgra = [[10, 20, 30, 255], [255, 255, 255, 128], [9, 9, 9, 0]];
        assert_eq!(
            from_color(&bgra, &[true; 3], 3),
            [0xff1e_140a, 0x8080_8080, 0]
        );
    }

    /// A picture without any alpha shows where its mask does not hide it, and is opaque there.
    #[test]
    fn a_pointer_without_alpha_is_cut_by_its_mask() {
        let bgra = [[1, 2, 3, 0], [0; 4]];
        assert_eq!(from_color(&bgra, &[false, true], 2), [0xff03_0201, 0]);
    }

    /// The text beam inverts the screen: it comes out black with a white edge, inside its picture.
    #[test]
    fn an_inverting_pointer_is_black_with_a_white_edge() {
        let mut xor = [false; 25];
        for y in 0..5 {
            xor[y * 5 + 2] = true;
        }
        let drawn = from_masks(&[true; 25], &xor, 5);
        for row in drawn.as_chunks::<5>().0 {
            assert_eq!(*row, [0, 0xffff_ffff, 0xff00_0000, 0xffff_ffff, 0]);
        }
        let color = xor.map(|x| if x { [255, 255, 255, 0] } else { [0; 4] });
        assert_eq!(from_color(&color, &[true; 25], 5), drawn);
    }

    /// The plain colors of a black and white pointer.
    #[test]
    fn a_black_and_white_pointer_shows_both() {
        assert_eq!(
            from_masks(&[false, false, true], &[false, true, false], 3),
            [0xff00_0000, 0xffff_ffff, 0]
        );
    }
}
