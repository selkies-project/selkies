/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The formats of the Windows clipboard, as bytes: Unicode text, device-independent bitmaps, HTML
//! Format, and the marks a password manager leaves.
//!
//! Every program of the session writes these, so each is read as untrusted: an offset or a length
//! is checked against the bytes there are before it is followed. Nothing here calls Windows, so
//! all of it is tested on every platform.

use std::io::Cursor;
use std::ops::Range;

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder};

use super::{Entry, Payload, SECRET_HINTS, flavors, png, secret_hint};

/// The most a text or a markup copy may hold, the X11 monitor's bound on a read.
pub const MAX_TEXT: usize = 64 << 20;
/// The most pixels of a picture, one of 8192 by 8192.
const MAX_PIXELS: u64 = 64 << 20;
/// The longest side of a picture.
const MAX_SIDE: u32 = 1 << 15;

/// The registered formats the clipboard is read and written under: no other is ever registered,
/// since a name lives as long as the session and there are 16384 of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registered {
    Png,
    Jpeg,
    Svg,
    Html,
    /// Keep the copy out of the clipboard's history and of what watches it; the data is not read.
    ExcludeFromMonitors,
    /// The mark password managers left before Windows had one.
    ViewerIgnore,
    /// A number, zero to keep the copy out of the clipboard's history.
    IncludeInHistory,
    /// A number, zero to keep the copy off the user's other devices.
    UploadToCloud,
    /// A number, what a paste of files does with the ones pasted from.
    DropEffect,
}

impl Registered {
    pub const ALL: [Registered; 9] = [
        Registered::Png,
        Registered::Jpeg,
        Registered::Svg,
        Registered::Html,
        Registered::ExcludeFromMonitors,
        Registered::ViewerIgnore,
        Registered::IncludeInHistory,
        Registered::UploadToCloud,
        Registered::DropEffect,
    ];

    /// The name the format is registered under.
    pub fn name(self) -> &'static str {
        match self {
            Registered::Png => "PNG",
            Registered::Jpeg => "JFIF",
            Registered::Svg => "image/svg+xml",
            Registered::Html => "HTML Format",
            Registered::ExcludeFromMonitors => "ExcludeClipboardContentFromMonitorProcessing",
            Registered::ViewerIgnore => "Clipboard Viewer Ignore",
            Registered::IncludeInHistory => "CanIncludeInClipboardHistory",
            Registered::UploadToCloud => "CanUploadToCloudClipboard",
            Registered::DropEffect => "Preferred DropEffect",
        }
    }
}

/// A format this server puts on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// `CF_UNICODETEXT`.
    Text,
    /// `CF_DIBV5`.
    Bitmap,
    Registered(Registered),
}

/// The flavors of a copy, wherever it is held.
pub trait Copied {
    /// Whether its owner marked it secret.
    fn secret(&self) -> bool;
    fn text(&self) -> Option<String>;
    fn html(&self) -> Option<String>;
    /// Its picture, with its mime.
    fn picture(&self) -> Option<(String, Vec<u8>)>;
}

/// What a client offered.
impl Copied for [Entry] {
    fn secret(&self) -> bool {
        self.iter()
            .any(|(mime, data)| SECRET_HINTS.contains(&mime.as_str()) && secret_hint(data))
    }

    fn text(&self) -> Option<String> {
        self.iter()
            .find(|(mime, _)| mime == "text/plain")
            .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
    }

    fn html(&self) -> Option<String> {
        self.iter()
            .find(|(mime, _)| mime == "text/html")
            .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
    }

    fn picture(&self) -> Option<(String, Vec<u8>)> {
        self.iter()
            .find(|(mime, _)| mime.starts_with("image/"))
            .cloned()
    }
}

/// A copy as one payload, by the rule the X11 monitor reads a selection by
/// (`x11::read_selection`): a picture where pictures are taken unless its markup carries text, the
/// markup with the text beneath it, and else the text; a secret where its owner marked it.
pub fn payload<C: Copied + ?Sized>(copied: &C, use_binary: bool) -> Option<Payload> {
    let secret = copied.secret();
    let html = copied.html().filter(|html| !html.is_empty());
    if use_binary
        && !html
            .as_ref()
            .is_some_and(|html| flavors::markup_has_text(html.as_bytes()))
        && let Some((mime, picture)) = copied.picture()
    {
        return Some(Payload::binary(mime, picture).marked(secret));
    }
    let text = copied.text();
    let Some(html) = html else {
        let text = text.or_else(|| (secret && copied.picture().is_none()).then(String::new));
        return text.map(|text| Payload::text(text).marked(secret));
    };
    let mut entries = vec![("text/html".to_string(), html.into_bytes())];
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        entries.push(("text/plain".to_string(), text.into_bytes()));
    }
    Some(Payload::envelope(&entries).marked(secret))
}

/// The formats that carry `entries`, in the order a program should prefer them, and the marks of a
/// secret after them; an entry of a type no format stands for is left out, as is a picture of a
/// kind few programs take until its PNG comes beside it (`Clipboard::add_png_beside`).
pub fn offers(entries: &[Entry]) -> Vec<(Target, Vec<u8>)> {
    let mut out = Vec::new();
    for (mime, data) in entries.iter().filter(|(_, data)| !data.is_empty()) {
        let text = || String::from_utf8_lossy(data);
        match mime.as_str() {
            "text/plain" => out.push((Target::Text, text_to_windows(&text()))),
            "text/html" => out.push((
                Target::Registered(Registered::Html),
                html_to_windows(&text()),
            )),
            "image/png" => {
                out.push((Target::Registered(Registered::Png), data.clone()));
                out.extend(picture_to_dib(data).map(|dib| (Target::Bitmap, dib)));
            }
            "image/jpeg" => out.push((Target::Registered(Registered::Jpeg), data.clone())),
            "image/svg+xml" | "image/svg" => {
                out.push((Target::Registered(Registered::Svg), data.clone()));
            }
            _ => {}
        }
    }
    if entries.secret() {
        if out.is_empty() {
            out.push((Target::Text, text_to_windows("")));
        }
        out.extend(SECRET_MARKS.map(|(mark, data)| (Target::Registered(mark), data.to_vec())));
    }
    out
}

/// The size of the `DROPFILES` that begins a `CF_HDROP` copy: where its names begin, a point, whether
/// that is outside a window's client area, and whether the names are UTF-16.
const DROP_HEADER: usize = 20;
/// The most files read of one copy.
const MAX_FILES: usize = 10_000;
/// `DROPEFFECT_COPY`: a paste leaves the files where they are.
pub const COPY_FILES: [u8; 4] = 1u32.to_le_bytes();

/// The paths `files` as `CF_HDROP` holds them.
pub fn files_to_windows(files: &[String]) -> Vec<u8> {
    let mut out = vec![0; DROP_HEADER];
    out[0] = DROP_HEADER as u8;
    out[16] = 1;
    let names = files
        .iter()
        .flat_map(|file| file.encode_utf16().filter(|unit| *unit != 0).chain([0]));
    for unit in names.chain([0]) {
        out.extend(unit.to_le_bytes());
    }
    out
}

/// The paths of a `CF_HDROP` copy; none of one whose names are not UTF-16, as every program of
/// this century writes them, or lie outside its bytes.
pub fn files_from_windows(bytes: &[u8]) -> Vec<String> {
    let number = |at: usize| {
        let four = bytes.get(at..)?.first_chunk::<4>()?;
        Some(u32::from_le_bytes(*four))
    };
    let names = match (number(0), number(16)) {
        (Some(from), Some(wide)) if wide != 0 => bytes.get(from as usize..).unwrap_or_default(),
        _ => return Vec::new(),
    };
    let (units, _) = names.as_chunks::<2>();
    units
        .split(|unit| *unit == [0, 0])
        .take_while(|name| !name.is_empty())
        .take(MAX_FILES)
        .map(|name| {
            let units: Vec<u16> = name.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
            String::from_utf16_lossy(&units)
        })
        .collect()
}

/// The marks a secret given to Windows carries, with their data: each reader of the clipboard
/// knows one or another.
pub const SECRET_MARKS: [(Registered, [u8; 4]); 4] = [
    (Registered::ExcludeFromMonitors, [0; 4]),
    (Registered::ViewerIgnore, [0; 4]),
    (Registered::IncludeInHistory, [0; 4]),
    (Registered::UploadToCloud, [0; 4]),
];

/// Whether a copy with the mark `mark`, holding `data`, is one its owner keeps from being recorded
/// or carried elsewhere.
pub fn marks_secret(mark: Registered, data: &[u8]) -> bool {
    match mark {
        Registered::ExcludeFromMonitors | Registered::ViewerIgnore => true,
        Registered::IncludeInHistory | Registered::UploadToCloud => data
            .first_chunk::<4>()
            .is_some_and(|number| u32::from_le_bytes(*number) == 0),
        _ => false,
    }
}

/// The bytes of UTF-16 text before its first NUL, no more than [`MAX_TEXT`] and a whole number of
/// units; `None` for text longer than that. The memory a format is in may be larger than its text,
/// and what follows the NUL is another program's.
pub fn text_range(bytes: &[u8]) -> Option<Range<usize>> {
    let (units, _) = bytes.as_chunks::<2>();
    let within = &units[..units.len().min(MAX_TEXT / 2 + 1)];
    let end = within
        .iter()
        .position(|unit| *unit == [0, 0])
        .unwrap_or(within.len());
    (end <= MAX_TEXT / 2).then_some(0..end * 2)
}

/// UTF-16 text with the line ends of a browser.
pub fn text_from_windows(bytes: &[u8]) -> String {
    let (units, _) = bytes.as_chunks::<2>();
    char::decode_utf16(units.iter().map(|unit| u16::from_le_bytes(*unit)))
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect::<String>()
        .replace("\r\n", "\n")
}

/// Text as `CF_UNICODETEXT` holds it: UTF-16 with a CR before each LF and a NUL at the end. Text
/// with a NUL of its own ends there, as every reader would have it.
pub fn text_to_windows(text: &str) -> Vec<u8> {
    let text = text.split('\0').next().unwrap_or("");
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    let mut last = 0;
    for unit in text.encode_utf16().chain([0]) {
        if unit == 0x0a && last != 0x0d {
            out.extend(0x0du16.to_le_bytes());
        }
        out.extend(unit.to_le_bytes());
        last = unit;
    }
    out
}

const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

/// The markup of an HTML Format copy: its context where it has one, since the table a row was
/// copied from and the styles its classes name are there and not in the fragment, else the fragment
/// alone. `None` where the header names no bytes that are there.
pub fn html_from_windows(bytes: &[u8]) -> Option<String> {
    let header = &bytes[..bytes.len().min(1024)];
    let offset = |name: &str| -> Option<usize> {
        header
            .split(|b| matches!(*b, b'\r' | b'\n'))
            .take_while(|line| !line.starts_with(b"<"))
            .find_map(|line| {
                let value = std::str::from_utf8(line).ok()?.strip_prefix(name)?;
                value.strip_prefix(':')?.trim().parse().ok()
            })
    };
    let part = |start: &str, end: &str| {
        let part = bytes.get(offset(start)?..offset(end)?)?;
        let part = part.split(|b| *b == 0).next()?;
        (!part.is_empty()).then(|| String::from_utf8_lossy(part).into_owned())
    };
    part("StartHTML", "EndHTML")
        .or_else(|| part("StartFragment", "EndFragment"))
        .filter(|html| html.len() <= MAX_TEXT)
}

/// Markup as HTML Format holds it. The comments that bound the fragment are the ones it has, as a
/// copy from another Windows does, or go around all of it.
pub fn html_to_windows(html: &str) -> Vec<u8> {
    let html = html.replace('\0', "");
    let marked = html
        .find(START_FRAGMENT)
        .is_some_and(|start| html[start..].contains(END_FRAGMENT));
    let body = if marked {
        html
    } else {
        format!("<html>\r\n<body>\r\n{START_FRAGMENT}{html}{END_FRAGMENT}\r\n</body>\r\n</html>")
    };
    let header = |start: usize, end: usize, from: usize, to: usize| {
        format!(
            "Version:0.9\r\nStartHTML:{start:010}\r\nEndHTML:{end:010}\r\n\
             StartFragment:{from:010}\r\nEndFragment:{to:010}\r\n"
        )
    };
    let start = header(0, 0, 0, 0).len();
    let from = body.find(START_FRAGMENT).unwrap_or(0) + START_FRAGMENT.len();
    let to = body.rfind(END_FRAGMENT).unwrap_or(body.len());
    let mut out = header(
        start,
        start + body.len(),
        start + from,
        start + to.max(from),
    )
    .into_bytes();
    out.extend(body.into_bytes());
    out.push(0);
    out
}

/// `biCompression` of plain pixels, of pixels with color masks, and of ones with an alpha mask too.
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// The sizes of the headers that begin a bitmap, which name them.
const INFO_HEADER: usize = 40;
const V4_HEADER: usize = 108;
const V5_HEADER: usize = 124;

/// One channel of a pixel, by its mask.
#[derive(Clone, Copy)]
struct Channel {
    mask: u32,
}

impl Channel {
    /// The channel's value in `pixel` on a scale to 255; 0 for a channel with no mask.
    fn of(self, pixel: u32) -> u8 {
        if self.mask == 0 {
            return 0;
        }
        let shift = self.mask.trailing_zeros();
        let most = u64::from(self.mask >> shift);
        let value = u64::from((pixel & self.mask) >> shift);
        ((value * 255 + most / 2) / most) as u8
    }
}

/// The picture of a device-independent bitmap as a PNG.
///
/// The header may be an `INFO`, a `V4`, or a `V5` one, the pixels of 1, 4, or 8 bits with a color
/// table, of 24, or of 16 or 32 with masks or the standard ones, bottom up or top down. The fourth
/// byte of a 32-bit pixel means nothing where no mask says it is the alpha, yet programs keep one
/// there, and most leave it zero: it is taken for alpha unless it is zero in every pixel, which
/// would be a picture nobody could see.
///
/// Returns `None` for a bitmap of another kind, one that is not all there, and one of more than
/// 64 Mi pixels.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let (width, height, rgba) = dib_to_rgba(dib)?;
    let opaque = rgba.as_chunks::<4>().0.iter().all(|[.., a]| *a == 255);
    let mut out = Cursor::new(Vec::new());
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    if opaque {
        let (pixels, _) = rgba.as_chunks::<4>();
        let rgb: Vec<u8> = pixels
            .iter()
            .flat_map(|[r, g, b, _]| [*r, *g, *b])
            .collect();
        encoder.write_image(&rgb, width, height, ExtendedColorType::Rgb8)
    } else {
        encoder.write_image(&rgba, width, height, ExtendedColorType::Rgba8)
    }
    .ok()?;
    Some(out.into_inner())
}

/// The width, the height, and the top-down RGBA pixels of a bitmap ([`dib_to_png`]).
fn dib_to_rgba(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let number = |at: usize| Some(u32::from_le_bytes(*dib.get(at..)?.first_chunk()?));
    let header = number(0)? as usize;
    if !(INFO_HEADER..=V5_HEADER).contains(&header) || dib.len() < header {
        return None;
    }
    let width = number(4)?;
    let raw_height = number(8)? as i32;
    let height = raw_height.unsigned_abs();
    let bits = number(12)? >> 16;
    let compression = number(16)?;
    if !(1..=MAX_SIDE).contains(&width)
        || !(1..=MAX_SIDE).contains(&height)
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return None;
    }
    let masked = match (compression, bits) {
        (BI_RGB, 1 | 4 | 8 | 16 | 24 | 32) => false,
        (BI_BITFIELDS | BI_ALPHABITFIELDS, 16 | 32) => true,
        _ => return None,
    };

    // A V4 or a V5 header holds the masks, the shorter ones are followed by them.
    let masks: [u32; 4] = if masked {
        let alpha = header >= V4_HEADER || compression == BI_ALPHABITFIELDS;
        [
            number(INFO_HEADER)?,
            number(INFO_HEADER + 4)?,
            number(INFO_HEADER + 8)?,
            if alpha { number(INFO_HEADER + 12)? } else { 0 },
        ]
    } else if bits == 16 {
        [0x7c00, 0x03e0, 0x001f, 0]
    } else {
        [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000]
    };
    let mut at = header;
    if masked && header == INFO_HEADER {
        at += if compression == BI_ALPHABITFIELDS {
            16
        } else {
            12
        };
    }
    let table_len = match (bits, number(32)?) {
        (1 | 4 | 8, 0) => 1usize << bits,
        (1 | 4 | 8, used) => (used as usize).min(1 << bits),
        (_, used) => usize::try_from(used).ok().filter(|used| *used <= 256)?,
    };
    let table = dib.get(at..at + table_len * 4)?;
    at += table_len * 4;

    let stride = (width as usize * bits as usize).div_ceil(32) * 4;
    let size = stride * height as usize;
    // Some writers put the masks after a V4 or a V5 header as well as in it.
    if masked
        && header >= V4_HEADER
        && dib.len() >= at + 12 + size
        && dib.get(at..at + 12) == dib.get(INFO_HEADER..INFO_HEADER + 12)
    {
        at += 12;
    }
    let pixels = dib.get(at..at + size)?;

    let [red, green, blue, alpha] = masks.map(|mask| Channel { mask });
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height as usize {
        let row = if raw_height > 0 {
            height as usize - 1 - y
        } else {
            y
        };
        let row = &pixels[row * stride..(row + 1) * stride];
        match bits {
            1 | 4 | 8 => {
                for x in 0..width as usize {
                    let bit = x * bits as usize;
                    let shift = 8 - bits as usize - bit % 8;
                    let index = usize::from(row[bit / 8] >> shift) & ((1 << bits) - 1);
                    // An index past the table is black, as GDI draws it.
                    let [b, g, r, _] = table
                        .as_chunks::<4>()
                        .0
                        .get(index)
                        .copied()
                        .unwrap_or_default();
                    out.extend([r, g, b, 255]);
                }
            }
            24 => {
                for [b, g, r] in &row.as_chunks::<3>().0[..width as usize] {
                    out.extend([*r, *g, *b, 255]);
                }
            }
            16 => {
                for pixel in &row.as_chunks::<2>().0[..width as usize] {
                    let pixel = u32::from(u16::from_le_bytes(*pixel));
                    let a = if alpha.mask == 0 {
                        255
                    } else {
                        alpha.of(pixel)
                    };
                    out.extend([red.of(pixel), green.of(pixel), blue.of(pixel), a]);
                }
            }
            _ => {
                for pixel in row.as_chunks::<4>().0 {
                    let pixel = u32::from_le_bytes(*pixel);
                    let a = if alpha.mask == 0 {
                        255
                    } else {
                        alpha.of(pixel)
                    };
                    out.extend([red.of(pixel), green.of(pixel), blue.of(pixel), a]);
                }
            }
        }
    }
    let (rgba, _) = out.as_chunks_mut::<4>();
    if rgba.iter().all(|[.., a]| *a == 0) {
        for [.., a] in rgba {
            *a = 255;
        }
    }
    Some((width, height, out))
}

/// A picture as a `CF_DIBV5` with its alpha, from which Windows makes the older bitmap formats for
/// the programs that ask for those; `None` for a picture nothing here decodes.
pub fn picture_to_dib(picture: &[u8]) -> Option<Vec<u8>> {
    // Judged by the header, since the pixels are four bytes each once decoded, whatever they were.
    let decoder = png::decoder_of(picture).ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let decoded = DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
    let row = width as usize * 4;
    let size = row * height as usize;
    let mut dib = Vec::with_capacity(V5_HEADER + size);
    for number in [
        V5_HEADER as u32,
        width,
        height,
        1 | 32 << 16, // one plane of 32 bits
        BI_BITFIELDS,
        size as u32,
        0,
        0,
        0,
        0,
        0x00ff_0000,
        0x0000_ff00,
        0x0000_00ff,
        0xff00_0000,
        u32::from_be_bytes(*b"sRGB"), // LCS_sRGB
    ] {
        dib.extend(number.to_le_bytes());
    }
    // Endpoints and gamma, which sRGB leaves unread, then the intent: LCS_GM_IMAGES.
    dib.resize(V4_HEADER, 0);
    dib.extend(4u32.to_le_bytes());
    dib.resize(V5_HEADER, 0);
    for line in decoded.as_raw().chunks_exact(row).rev() {
        for [r, g, b, a] in line.as_chunks::<4>().0 {
            dib.extend([*b, *g, *r, *a]);
        }
    }
    Some(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bitmap: its header of `header` bytes with `masks` where they go, then `rest`.
    fn bitmap(
        header: usize,
        (width, height): (i32, i32),
        bits: u16,
        compression: u32,
        masks: &[u32],
        rest: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend((header as u32).to_le_bytes());
        out.extend(width.to_le_bytes());
        out.extend(height.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(compression.to_le_bytes());
        out.resize(INFO_HEADER, 0);
        for mask in masks {
            out.extend(mask.to_le_bytes());
        }
        out.resize(out.len().max(header), 0);
        out.extend(rest);
        out
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255; 4];
    const RGB_MASKS: [u32; 3] = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff];

    /// The pixels of a bitmap, through the PNG it becomes.
    fn pixels(dib: &[u8]) -> Vec<[u8; 4]> {
        let png = dib_to_png(dib).expect("a picture");
        let decoded = image::load_from_memory(&png).expect("a PNG").into_rgba8();
        decoded.pixels().map(|p| p.0).collect()
    }

    /// The four colors of the 2 by 2 picture every kind below holds, bottom up: blue and white
    /// under red and green.
    const PICTURE: [[u8; 4]; 4] = [RED, GREEN, BLUE, WHITE];

    fn bgr(alpha: impl Fn(usize) -> u8) -> Vec<u8> {
        [BLUE, WHITE, RED, GREEN]
            .iter()
            .enumerate()
            .flat_map(|(i, [r, g, b, _])| [*b, *g, *r, alpha(i)])
            .collect()
    }

    #[test]
    fn a_32_bit_picture_without_alpha_is_opaque() {
        let dib = bitmap(40, (2, 2), 32, BI_RGB, &[], &bgr(|_| 0));
        assert_eq!(pixels(&dib), PICTURE);
        let dib = bitmap(40, (2, 2), 32, BI_BITFIELDS, &RGB_MASKS, &bgr(|_| 0));
        assert_eq!(pixels(&dib), PICTURE);
        let dib = bitmap(40, (2, 2), 32, BI_BITFIELDS, &RGB_MASKS, &bgr(|_| 7));
        assert_eq!(
            pixels(&dib),
            PICTURE,
            "no mask says the fourth byte is alpha"
        );
    }

    #[test]
    fn alpha_a_program_put_in_a_picture_is_kept() {
        let half = PICTURE.map(|[r, g, b, _]| [r, g, b, 128]);
        let rgba = [RGB_MASKS.as_slice(), &[0xff00_0000]].concat();
        for dib in [
            bitmap(40, (2, 2), 32, BI_RGB, &[], &bgr(|_| 128)),
            bitmap(40, (2, 2), 32, BI_ALPHABITFIELDS, &rgba, &bgr(|_| 128)),
            bitmap(108, (2, 2), 32, BI_BITFIELDS, &rgba, &bgr(|_| 128)),
            bitmap(124, (2, 2), 32, BI_BITFIELDS, &rgba, &bgr(|_| 128)),
        ] {
            assert_eq!(pixels(&dib), half);
        }
    }

    #[test]
    fn the_longer_headers_place_the_pixels_by_their_size() {
        for header in [108, 124] {
            let dib = bitmap(header, (2, 2), 32, BI_RGB, &[], &bgr(|_| 0));
            assert_eq!(pixels(&dib), PICTURE, "{header}");
            let masks: Vec<u8> = RGB_MASKS.iter().flat_map(|m| m.to_le_bytes()).collect();
            let twice = [masks, bgr(|_| 0)].concat();
            let dib = bitmap(header, (2, 2), 32, BI_BITFIELDS, &RGB_MASKS, &twice);
            assert_eq!(pixels(&dib), PICTURE, "{header}, the masks after it too");
        }
    }

    #[test]
    fn masks_name_the_channels_in_any_order() {
        let rgb = [0x0000_00ff, 0x0000_ff00, 0x00ff_0000];
        let swapped: Vec<u8> = bgr(|_| 0)
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|[b, g, r, a]| [*r, *g, *b, *a])
            .collect();
        let dib = bitmap(40, (2, 2), 32, BI_BITFIELDS, &rgb, &swapped);
        assert_eq!(pixels(&dib), PICTURE);
    }

    #[test]
    fn a_24_bit_row_is_padded_to_four_bytes() {
        let rows = [
            0, 0, 255, 0, 255, 0, 9, 9, // red, green, padding
            255, 0, 0, 255, 255, 255, 9, 9, // blue, white, padding
        ];
        let dib = bitmap(40, (2, -2), 24, BI_RGB, &[], &rows);
        assert_eq!(pixels(&dib), PICTURE, "top down");
        let up = [&rows[8..], &rows[..8]].concat();
        assert_eq!(pixels(&bitmap(40, (2, 2), 24, BI_RGB, &[], &up)), PICTURE);
    }

    #[test]
    fn a_16_bit_pixel_is_scaled_to_the_full_range() {
        let row = |values: [u16; 2]| values.map(u16::to_le_bytes).concat();
        let up = [row([0x001f, 0x7fff]), row([0x7c00, 0x03e0])].concat();
        let dib = bitmap(40, (2, 2), 16, BI_RGB, &[], &up);
        assert_eq!(pixels(&dib), PICTURE);
        let up = [row([0x001f, 0xffff]), row([0xf800, 0x07e0])].concat();
        let masks = [0xf800, 0x07e0, 0x001f];
        let dib = bitmap(40, (2, 2), 16, BI_BITFIELDS, &masks, &up);
        assert_eq!(pixels(&dib), PICTURE);
    }

    #[test]
    fn a_picture_with_a_color_table_takes_its_colors_from_it() {
        let table: Vec<u8> = PICTURE
            .iter()
            .flat_map(|[r, g, b, _]| [*b, *g, *r, 0])
            .collect();
        for (bits, rows) in [
            (8u16, [[2, 3, 0, 0], [0, 1, 0, 0]].concat()),
            (4, [[0x23, 0, 0, 0], [0x01, 0, 0, 0]].concat()),
        ] {
            let mut dib = bitmap(
                40,
                (2, 2),
                bits,
                BI_RGB,
                &[],
                &[table.clone(), rows].concat(),
            );
            dib[32..36].copy_from_slice(&4u32.to_le_bytes());
            assert_eq!(pixels(&dib), PICTURE, "{bits} bits");
        }
        let table = [0, 0, 0, 0, 255, 255, 255, 0];
        let dib = bitmap(
            40,
            (2, 1),
            1,
            BI_RGB,
            &[],
            &[&table[..], &[0x40, 0, 0, 0]].concat(),
        );
        assert_eq!(pixels(&dib), [[0, 0, 0, 255], WHITE]);
    }

    #[test]
    fn a_bitmap_that_is_not_all_there_or_of_another_kind_is_no_picture() {
        let whole = bitmap(40, (2, 2), 32, BI_RGB, &[], &bgr(|_| 0));
        for len in 0..whole.len() {
            assert!(dib_to_png(&whole[..len]).is_none(), "{len} bytes");
        }
        for (size, bits, compression) in [
            ((0, 2), 32, BI_RGB),
            ((2, 0), 32, BI_RGB),
            ((-2, 2), 32, BI_RGB),
            ((2, i32::MIN), 32, BI_RGB),
            ((i32::MAX, i32::MAX), 32, BI_RGB),
            ((32768, 32768), 1, BI_RGB),
            ((2, 2), 32, 1),
            ((2, 2), 24, BI_BITFIELDS),
            ((2, 2), 7, BI_RGB),
        ] {
            let dib = bitmap(40, size, bits, compression, &RGB_MASKS, &[0; 64]);
            assert!(dib_to_png(&dib).is_none(), "{size:?} {bits} {compression}");
        }
        let mut colors = whole.clone();
        colors[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(dib_to_png(&colors).is_none());
        for header in [0u32, 12, 39, 125, u32::MAX] {
            let mut dib = whole.clone();
            dib[..4].copy_from_slice(&header.to_le_bytes());
            assert!(dib_to_png(&dib).is_none(), "a header of {header}");
        }
    }

    #[test]
    fn a_picture_comes_back_from_windows_as_it_was_given() {
        let given = image::RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([x as u8 * 80, y as u8 * 200, 7, 100 + x as u8])
        });
        let mut png = Cursor::new(Vec::new());
        given.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let dib = picture_to_dib(png.get_ref()).expect("a bitmap");
        assert_eq!(dib.len(), V5_HEADER + 3 * 2 * 4);
        let back = image::load_from_memory(&dib_to_png(&dib).unwrap()).unwrap();
        assert_eq!(back.into_rgba8(), given);
        assert!(picture_to_dib(b"no picture").is_none());
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn text_ends_at_its_first_nul() {
        let bytes = utf16("\u{e9}t\u{e9} \u{1f600}\0another program's\0");
        let range = text_range(&bytes).unwrap();
        assert_eq!(text_from_windows(&bytes[range]), "\u{e9}t\u{e9} \u{1f600}");
        let bare = [utf16("ab"), vec![7]].concat();
        assert_eq!(text_range(&bare), Some(0..4), "no NUL, and half a unit");
        assert_eq!(text_range(&[]), Some(0..0));
    }

    #[test]
    fn copied_files_are_the_names_that_are_there() {
        let names = [r"C:\a.txt", "C:\\\u{d55c}.png"].map(str::to_string);
        let copy = files_to_windows(&names);
        assert_eq!(files_from_windows(&copy), names);
        assert_eq!(files_from_windows(&files_to_windows(&[])), [""; 0]);
        assert_eq!(files_from_windows(&copy[..copy.len() - 5]).len(), 2);
        for (at, value) in [(16, 0), (0, 0xff)] {
            let mut other = copy.clone();
            other[at] = value;
            assert_eq!(files_from_windows(&other), [""; 0], "byte {at}");
        }
        for length in 0..DROP_HEADER {
            assert_eq!(files_from_windows(&copy[..length]), [""; 0]);
        }
    }

    #[test]
    fn text_past_the_bound_is_refused_and_not_scanned() {
        let mut long = vec![1u8; MAX_TEXT + 64];
        assert_eq!(text_range(&long), None);
        long[MAX_TEXT..MAX_TEXT + 2].fill(0);
        assert_eq!(text_range(&long), Some(0..MAX_TEXT));
    }

    #[test]
    fn line_ends_are_each_sides_own() {
        assert_eq!(text_from_windows(&utf16("a\r\nb\nc\rd")), "a\nb\nc\rd");
        assert_eq!(text_to_windows("a\nb\r\nc\n"), utf16("a\r\nb\r\nc\r\n\0"));
        assert_eq!(text_to_windows("a\0b"), utf16("a\0"));
        let text = "one\n\n\u{1f600}\ttwo\n";
        let windows = text_to_windows(text);
        let range = text_range(&windows).unwrap();
        assert_eq!(text_from_windows(&windows[range]), text);
    }

    #[test]
    fn markup_is_read_with_the_context_its_fragment_needs() {
        let table = "<html><body><table><!--StartFragment--><tr><td>\u{e9}</td></tr>\
                     <!--EndFragment--></table></body></html>";
        let given = html_to_windows(table);
        assert_eq!(html_from_windows(&given).as_deref(), Some(table));
        let header = String::from_utf8_lossy(&given);
        let at = |name: &str| -> usize {
            let value = header.split_once(name).unwrap().1;
            value[1..11].parse().unwrap()
        };
        assert_eq!(
            &given[at("StartFragment")..at("EndFragment")],
            "<tr><td>\u{e9}</td></tr>".as_bytes()
        );
        assert_eq!(&given[at("StartHTML")..at("EndHTML")], table.as_bytes());
    }

    #[test]
    fn markup_without_the_comments_is_given_them() {
        let given = html_to_windows("<b>bold</b>");
        let html = html_from_windows(&given).unwrap();
        assert!(html.contains("<!--StartFragment--><b>bold</b><!--EndFragment-->"));
        assert_eq!(given.last(), Some(&0));
    }

    #[test]
    fn markup_without_a_context_is_its_fragment() {
        let given = b"Version:0.9\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:0000000083\r\n\
                      EndFragment:0000000091\r\n<i>it</i>\0tail";
        let start = given.iter().position(|b| *b == b'<').unwrap();
        let text = String::from_utf8_lossy(given)
            .replace("0000000083", &format!("{start:010}"))
            .replace("0000000091", &format!("{:010}", start + 9));
        assert_eq!(
            html_from_windows(text.as_bytes()).as_deref(),
            Some("<i>it</i>")
        );
    }

    #[test]
    fn a_header_that_points_nowhere_gives_no_markup() {
        for header in [
            "",
            "<b>no header</b>",
            "StartHTML:5\r\nEndHTML:99999\r\n",
            "StartHTML:20\r\nEndHTML:10\r\n",
            "StartHTML:99999999999999999999999\r\nEndHTML:10\r\n",
            "<p>\r\nStartHTML:0\r\nEndHTML:3\r\n",
        ] {
            assert_eq!(html_from_windows(header.as_bytes()), None, "{header:?}");
        }
    }

    fn entry(mime: &str, data: &[u8]) -> Entry {
        (mime.to_string(), data.to_vec())
    }

    #[test]
    fn a_secret_is_offered_as_its_text_and_the_marks_alone() {
        let mut entries = vec![entry("text/plain", b"hunter2")];
        entries.extend(SECRET_HINTS.map(|hint| entry(hint, b"secret")));
        let offered = offers(&entries);
        assert_eq!(offered[0], (Target::Text, utf16("hunter2\0")));
        assert_eq!(offered.len(), 1 + SECRET_MARKS.len());
        for (mark, _) in SECRET_MARKS {
            assert!(offered.iter().any(|(t, _)| *t == Target::Registered(mark)));
        }
        let read = payload(&entries[..], true).unwrap();
        assert!(read.secret && read.bytes == "hunter2");
    }

    #[test]
    fn a_marked_picture_or_markup_is_offered_and_read_whole() {
        for (mime, data) in [("image/png", &b"\x89PNG"[..]), ("text/html", b"<b>x</b>")] {
            let entries = [entry(mime, data), entry(SECRET_HINTS[0], b"secret")];
            let offered = offers(&entries);
            assert!(offered.len() > SECRET_MARKS.len(), "{mime} and the marks");
            assert!(matches!(offered.last(), Some((Target::Registered(mark), _))
                if SECRET_MARKS.iter().any(|(known, _)| known == mark)));
            let read = payload(&entries[..], true).unwrap();
            assert!(read.secret && !read.may_be_password(), "{mime}");
        }
        let picture = [
            entry("image/png", b"\x89PNG"),
            entry(SECRET_HINTS[0], b"secret"),
        ];
        assert!(payload(&picture[..], false).is_none(), "pictures not taken");
    }

    #[test]
    fn only_the_types_with_a_format_are_offered() {
        let entries = [
            entry("text/html", b"<b>x</b>"),
            entry("text/plain", b"x"),
            entry("image/webp", b"RIFF"),
            entry("text/x-anything", b"never the text"),
            entry("application/x-made-up", b"nor a name of its own"),
            entry("image/jpeg", b"\xff\xd8"),
        ];
        let targets: Vec<Target> = offers(&entries).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            targets,
            [
                Target::Registered(Registered::Html),
                Target::Text,
                Target::Registered(Registered::Jpeg)
            ]
        );
    }

    #[test]
    fn a_copy_is_text_or_a_picture_as_its_markup_says() {
        let picture = entry("image/png", b"png");
        let words = [
            entry("text/html", b"<p>words</p>"),
            entry("text/plain", b"words"),
            picture.clone(),
        ];
        assert_eq!(
            payload(&words[..], true).unwrap(),
            Payload::envelope(&words[..2])
        );
        let image = [entry("text/html", b"<img src=x>"), picture];
        assert_eq!(payload(&image[..], true).unwrap().mime, "image/png");
        assert_eq!(
            payload(&image[..], false).unwrap(),
            Payload::envelope(&image[..1])
        );
        assert_eq!(payload(&[][..], true), None);
    }

    #[test]
    fn the_marks_of_a_password_manager_are_told_from_what_allows_a_copy() {
        use Registered::*;
        for mark in [ExcludeFromMonitors, ViewerIgnore] {
            assert!(marks_secret(mark, &[]) && marks_secret(mark, &[1]));
        }
        for mark in [IncludeInHistory, UploadToCloud] {
            assert!(marks_secret(mark, &[0, 0, 0, 0, 9]));
            assert!(!marks_secret(mark, &[1, 0, 0, 0]));
            assert!(!marks_secret(mark, &[0]));
        }
        assert!(!marks_secret(Png, &[0; 4]));
        for (mark, data) in SECRET_MARKS {
            assert!(marks_secret(mark, &data));
        }
    }
}
