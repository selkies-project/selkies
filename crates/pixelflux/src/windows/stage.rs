/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What becomes of a captured texture on its way to the encoder: drawn to the stream's size and
//! to 8 bits where it is neither yet (`draw`), and read into memory for a session that takes its
//! pictures there: where it changed alone, since what lies in memory is the picture before it.
//! The watermark goes on by a pass of its own, at the stream's size (`draw::Compose`).

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::adapters::Gpu;
use super::draw::{Compose, Draw};
use crate::capturer::duplicate::{Shape, Turn};
use crate::capturer::fit::{Geometry, Size};
use crate::capturer::{Area, Changed, Payload};
use crate::encoders::overlay::OverlayState;
use crate::geometry::{Physical, Rectangle};

/// Where a session reads its pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reads {
    Texture,
    /// In memory the CPU reads.
    Memory,
    /// In memory the encoder's device reads by itself, whose address it keeps: its own copy, and
    /// not the driver's mapping, which another device may be refused.
    PinnedMemory,
}

/// What a copy of the picture lacks of the newest one.
struct Behind(Area);

impl Behind {
    /// A copy that holds nothing yet.
    fn all() -> Self {
        let mut area = Area::default();
        area.add_unknown();
        Self(area)
    }

    /// The parts of a picture of `size` to copy, after which the copy lacks nothing. All of it is
    /// one part where the places are not known, or cover so much that telling them apart saves
    /// nothing.
    fn take(&mut self, size: Size) -> Vec<Rectangle<i32, Physical>> {
        let (width, height) = (size.width as i32, size.height as i32);
        let whole = Rectangle::new((0, 0).into(), (width, height).into());
        let parts = match self.0.changed() {
            Changed::Nothing => Vec::new(),
            Changed::Somewhere => vec![whole],
            Changed::At(rects) => {
                let inside = |r: &Rectangle<i32, Physical>| {
                    let (x, y) = (r.loc.x.max(0), r.loc.y.max(0));
                    let w = (r.loc.x + r.size.w).min(width) - x;
                    let h = (r.loc.y + r.size.h).min(height) - y;
                    (w > 0 && h > 0).then(|| Rectangle::new((x, y).into(), (w, h).into()))
                };
                let parts: Vec<_> = rects.iter().filter_map(inside).collect();
                let covered: i64 = parts
                    .iter()
                    .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
                    .sum();
                if covered * 2 > i64::from(width) * i64::from(height) {
                    vec![whole]
                } else {
                    parts
                }
            }
        };
        self.0.clear();
        parts
    }
}

/// A texture the CPU reads, and what it holds of the picture.
struct Staging {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    mapped: Option<D3D11_MAPPED_SUBRESOURCE>,
    size: Size,
    behind: Behind,
}

impl Staging {
    fn new(gpu: &Gpu, size: Size) -> Result<Self, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.width,
            Height: size.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: the call reads the description and writes the object.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| format!("the readback's texture: {e}"))?;
        Ok(Self {
            context: gpu.context.clone(),
            texture: texture.ok_or("the device gave no texture")?,
            mapped: None,
            size,
            behind: Behind::all(),
        })
    }

    fn unmap(&mut self) {
        if self.mapped.take().is_some() {
            // SAFETY: mapped, and no slice of the mapping outlives the borrow it was made for.
            unsafe { self.context.Unmap(&self.texture, 0) };
        }
    }

    /// Read `picture`, waiting until the GPU has copied it.
    fn read(&mut self, picture: &ID3D11Texture2D) -> Result<(), String> {
        self.unmap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the two textures have one size and format, the parts lie inside it, and the copy
        // is read once mapped.
        unsafe {
            for part in self.behind.take(self.size) {
                let (left, top) = (part.loc.x as u32, part.loc.y as u32);
                self.context.CopySubresourceRegion(
                    &self.texture,
                    0,
                    left,
                    top,
                    0,
                    picture,
                    0,
                    Some(&D3D11_BOX {
                        left,
                        top,
                        front: 0,
                        right: left + part.size.w as u32,
                        bottom: top + part.size.h as u32,
                        back: 1,
                    }),
                );
            }
            self.context
                .Map(&self.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| format!("the picture cannot be read: {e}"))?;
        self.mapped = Some(mapped);
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.unmap();
    }
}

/// The watermark's pass over the drawn picture.
struct Mark {
    compose: Compose,
    /// Its top left in the picture.
    place: (i32, i32),
    /// The newest picture has it, where it is now.
    drawn: bool,
}

/// The way of one capture's textures to its encoder.
pub(super) struct Stage {
    gpu: Gpu,
    geometry: Geometry,
    draw: Option<Draw>,
    staging: Option<Staging>,
    /// The picture for a device that keeps the address, a row's bytes after another's.
    pinned: Vec<u8>,
    pinned_behind: Behind,
    /// The newest picture's changes were counted.
    noted: bool,
    mark: Option<Mark>,
    /// The drawn picture is the newest one, and so is the one in memory.
    drawn: bool,
    read: Option<Reads>,
}

impl Stage {
    /// For textures of `geometry`, linear where `white` tells the desktop's SDR white.
    pub fn new(gpu: &Gpu, geometry: Geometry, white: Option<f32>) -> Result<Self, String> {
        let draw = (geometry.output != geometry.source || white.is_some())
            .then(|| Draw::new(gpu, geometry, white))
            .transpose()?;
        Ok(Self {
            gpu: gpu.clone(),
            geometry,
            draw,
            staging: None,
            pinned: Vec::new(),
            pinned_behind: Behind::all(),
            noted: false,
            mark: None,
            drawn: false,
            read: None,
        })
    }

    /// A new picture came: what was made of the last one is stale.
    pub fn renew(&mut self) {
        self.drawn = false;
        self.read = None;
        self.noted = false;
        if let Some(mark) = &mut self.mark {
            mark.drawn = false;
        }
    }

    /// Have `watermark` on the pictures where it lies now, which `moved` it from where it was.
    pub fn mark(
        &mut self,
        watermark: &OverlayState,
        moved: &[Rectangle<i32, Physical>],
    ) -> Result<(), String> {
        let mark = match &mut self.mark {
            Some(_) if moved.is_empty() => return Ok(()),
            Some(mark) => mark,
            none => {
                let (rgba, width, height) = watermark.sprite().ok_or("there is no watermark")?;
                let bgra = rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&[r, g, b, a]| [b, g, r, a]);
                let mut compose = Compose::new(
                    &self.gpu,
                    self.geometry.output,
                    Turn::None,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    None,
                )?;
                compose.shape(&Shape {
                    size: Size { width, height },
                    pixels: bgra.collect(),
                    blends: true,
                })?;
                none.insert(Mark {
                    compose,
                    place: (0, 0),
                    drawn: false,
                })
            }
        };
        mark.place = watermark.position();
        mark.drawn = false;
        self.read = None;
        for behind in self.copies() {
            for r in moved {
                behind.0.add(r.loc.x, r.loc.y, r.size.w, r.size.h);
            }
        }
        Ok(())
    }

    /// What each copy in memory lacks.
    fn copies(&mut self) -> impl Iterator<Item = &mut Behind> {
        let staging = self.staging.as_mut().map(|staging| &mut staging.behind);
        staging.into_iter().chain([&mut self.pinned_behind])
    }

    /// Count where the newest picture differs from the one last coded, in the picture's own
    /// pixels, toward what the copies in memory lack.
    fn note(&mut self, changed: Changed<'_>) {
        if std::mem::replace(&mut self.noted, true) {
            return;
        }
        let geometry = self.geometry;
        for behind in self.copies() {
            match changed {
                Changed::Nothing => {}
                Changed::Somewhere => behind.0.add_unknown(),
                Changed::At(rects) => {
                    for r in rects.iter().map(|r| geometry.scaled(r)) {
                        behind.0.add(r.loc.x, r.loc.y, r.size.w, r.size.h);
                    }
                }
            }
        }
    }

    /// `picture`, which `changed` since the last one coded, as a session `reads` it. What was made
    /// of it holds until [`Self::renew`], so a still screen's picture is drawn and read once.
    pub fn payload<'a>(
        &'a mut self,
        picture: &'a ID3D11Texture2D,
        changed: Changed<'_>,
        reads: Reads,
    ) -> Result<Payload<'a>, String> {
        self.note(changed);
        let shown = match &self.draw {
            Some(draw) if self.drawn => draw.target(),
            Some(draw) => {
                let shown = draw.draw(picture)?;
                self.drawn = true;
                shown
            }
            None => picture,
        };
        let shown = match &mut self.mark {
            Some(mark) => {
                if !std::mem::replace(&mut mark.drawn, true) {
                    mark.compose.draw(shown, Some(mark.place))?;
                }
                mark.compose.target()
            }
            None => shown,
        };
        if reads == Reads::Texture {
            return Ok(Payload::Texture(shown));
        }
        let staging = match &mut self.staging {
            Some(staging) => staging,
            none => none.insert(Staging::new(&self.gpu, self.geometry.output)?),
        };
        let Size { width, height } = self.geometry.output;
        let (row, height) = (width as usize * 4, height as usize);
        if self.read.is_none() {
            staging.read(shown)?;
        }
        let mapped = staging.mapped.as_ref().ok_or("the picture is not mapped")?;
        let pitch = mapped.RowPitch as usize;
        // SAFETY: the mapping spans its pitch for every row but the last, which is a row long,
        // and stays until the next read.
        let rows = unsafe {
            std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (height - 1) + row)
        };
        // The software encoders take a picture's rows without a gap.
        if reads == Reads::Memory && pitch == row {
            self.read = Some(reads);
            return Ok(Payload::bgra(rows, pitch));
        }
        if self.read != Some(Reads::PinnedMemory) {
            self.pinned.resize(row * height, 0);
            for part in self.pinned_behind.take(self.geometry.output) {
                let across = part.loc.x as usize * 4..(part.loc.x + part.size.w) as usize * 4;
                for y in part.loc.y as usize..(part.loc.y + part.size.h) as usize {
                    self.pinned[y * row..][across.clone()]
                        .copy_from_slice(&rows[y * pitch..][across.clone()]);
                }
            }
            self.read = Some(Reads::PinnedMemory);
        }
        Ok(Payload::bgra(&self.pinned, row))
    }
}

#[cfg(test)]
mod tests {
    use super::super::draw::texture;
    use super::*;
    use crate::capturer::tone;
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R32G32B32A32_FLOAT};

    fn filled(gpu: &Gpu, size: Size, format: DXGI_FORMAT, pixels: &[u8]) -> ID3D11Texture2D {
        let made = texture(&gpu.device, size, format, D3D11_BIND_SHADER_RESOURCE).unwrap();
        let pitch = pixels.len() as u32 / size.height;
        // SAFETY: the rows span the texture.
        unsafe {
            gpu.context
                .UpdateSubresource(&made, 0, None, pixels.as_ptr().cast(), pitch, 0)
        };
        made
    }

    fn same(size: Size) -> Geometry {
        Geometry {
            source: size,
            output: size,
        }
    }

    /// A picture of the stream's size reaches memory as it is, whatever pitch the driver maps it
    /// at, and a texture session gets the captured texture itself.
    #[test]
    fn a_picture_of_the_streams_size_is_untouched() {
        let gpu = Gpu::open(None).unwrap();
        for width in [2, 6, 34, 130] {
            let size = Size { width, height: 4 };
            let pixels: Vec<u8> = (0..width * 4 * 4).map(|i| (i * 29) as u8).collect();
            let picture = filled(&gpu, size, DXGI_FORMAT_B8G8R8A8_UNORM, &pixels);
            let mut stage = Stage::new(&gpu, same(size), None).unwrap();
            assert!(matches!(
                stage.payload(&picture, Changed::Somewhere, Reads::Texture).unwrap(),
                Payload::Texture(t) if *t == picture
            ));
            for reads in [Reads::Memory, Reads::PinnedMemory, Reads::Memory] {
                let (rows, stride) = stage
                    .payload(&picture, Changed::Somewhere, reads)
                    .unwrap()
                    .rows();
                assert_eq!(
                    (rows, stride),
                    (&pixels[..], width as usize * 4),
                    "{reads:?}"
                );
            }
        }
    }

    /// What was made of a picture stands until a new one comes.
    #[test]
    fn a_picture_is_read_once() {
        let gpu = Gpu::open(None).unwrap();
        let size = Size {
            width: 4,
            height: 2,
        };
        let one = filled(&gpu, size, DXGI_FORMAT_B8G8R8A8_UNORM, &[1; 32]);
        let two = filled(&gpu, size, DXGI_FORMAT_B8G8R8A8_UNORM, &[2; 32]);
        let mut stage = Stage::new(&gpu, same(size), None).unwrap();
        let first = |p: Payload<'_>| p.rows().0[0];
        assert_eq!(
            first(
                stage
                    .payload(&one, Changed::Somewhere, Reads::Memory)
                    .unwrap()
            ),
            1
        );
        assert_eq!(
            first(
                stage
                    .payload(&two, Changed::Somewhere, Reads::Memory)
                    .unwrap()
            ),
            1
        );
        stage.renew();
        assert_eq!(
            first(
                stage
                    .payload(&two, Changed::Somewhere, Reads::Memory)
                    .unwrap()
            ),
            2
        );
    }

    /// Memory takes what changed and nothing else, at the stream's size, whether it was read or
    /// not for the pictures between, and both of its copies come to the same.
    #[test]
    fn only_what_changed_is_read() {
        let gpu = Gpu::open(None).unwrap();
        let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
        for (source, scale) in [((64, 32), 1), ((64, 32), 2)] {
            let source = Size {
                width: source.0,
                height: source.1,
            };
            let output = Size {
                width: source.width / scale,
                height: source.height / scale,
            };
            let filled_with = |v: u8| {
                let pixels = vec![v; (source.width * source.height * 4) as usize];
                filled(&gpu, source, DXGI_FORMAT_B8G8R8A8_UNORM, &pixels)
            };
            for reads in [Reads::Memory, Reads::PinnedMemory] {
                let mut stage = Stage::new(&gpu, Geometry { source, output }, None).unwrap();
                let mut shows = |v, changed: Changed<'_>, reads| {
                    let picture = filled_with(v);
                    stage.renew();
                    let payload = stage.payload(&picture, changed, reads).unwrap();
                    let row = output.width as usize * 4;
                    let rows = payload.rows().0.to_vec();
                    move |x: usize, y: usize| rows[y * row + x * 4]
                };
                let s = scale as usize;
                let at = shows(10, Changed::At(&[]), reads);
                assert_eq!(
                    (at(0, 0), at(31 / s, 15 / s)),
                    (10, 10),
                    "the first is whole"
                );
                let at = shows(20, Changed::At(&[rect(4, 2, 8, 6)]), reads);
                assert_eq!(at(4 / s, 2 / s), 20);
                assert_eq!(at(11 / s, 7 / s), 20);
                assert_eq!((at(0, 0), at(12 / s, 8 / s)), (10, 10));
                drop(shows(
                    30,
                    Changed::At(&[rect(40, 20, 4, 4)]),
                    Reads::Texture,
                ));
                let at = shows(40, Changed::At(&[rect(60, 28, 40, 40)]), reads);
                assert_eq!(
                    at(40 / s, 20 / s),
                    40,
                    "left out when the GPU alone read it"
                );
                assert_eq!(at(63 / s, 31 / s), 40, "cut at the edge");
                assert_eq!((at(4 / s, 2 / s), at(0, 0)), (20, 10));
                let at = shows(50, Changed::At(&[rect(0, 0, 64, 17)]), reads);
                assert_eq!(at(0, 31 / s), 50, "more than half is all");
                let at = shows(60, Changed::Somewhere, reads);
                assert_eq!(at(20 / s, 30 / s), 60);
            }
        }
    }

    /// The watermark is on the texture and in memory as the CPU blends it, and leaves nothing
    /// where it was.
    #[test]
    fn the_watermark_goes_where_it_is_put() {
        use crate::encoders::overlay::Marked;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mark.png");
        let mark = |x: u32, y: u32| [200, (x * 60) as u8, (y * 80) as u8, (x * 85) as u8];
        image::RgbaImage::from_fn(4, 3, |x, y| image::Rgba(mark(x, y)))
            .save(&path)
            .unwrap();
        let gpu = Gpu::open(None).unwrap();
        let size = Size {
            width: 16,
            height: 12,
        };
        let pixels =
            |by: u32| -> Vec<u8> { (0..16 * 12 * 4).map(|i| (i * by) as u8 | 1).collect() };
        // Bottom right, and moving.
        for location in [4, 6] {
            let settings = crate::CaptureSettings {
                watermark_path: path.to_str().unwrap().into(),
                watermark_location_enum: location,
                ..Default::default()
            };
            let mut marked = Marked::new(&settings);
            let mut stage = Stage::new(&gpu, same(size), None).unwrap();
            for (count, by) in [29, 29, 29, 53, 53].into_iter().enumerate() {
                let bytes = pixels(by);
                let picture = filled(&gpu, size, DXGI_FORMAT_B8G8R8A8_UNORM, &bytes);
                let mut moved = Vec::new();
                marked.place((16, 12), false, &mut moved);
                let changed = if [0, 3].contains(&count) {
                    stage.renew();
                    Changed::Somewhere
                } else {
                    Changed::Nothing
                };
                let mark = marked.watermark().unwrap();
                stage.mark(mark, &moved).unwrap();
                let mut want = bytes;
                mark.blend_bgra(&mut want, 64, 16, 12);
                for reads in [Reads::Texture, Reads::Memory, Reads::PinnedMemory] {
                    let shown = match stage.payload(&picture, changed, reads).unwrap() {
                        Payload::Texture(shown) => {
                            let mut read = Stage::new(&gpu, same(size), None).unwrap();
                            let rows = read.payload(shown, Changed::Somewhere, Reads::Memory);
                            rows.unwrap().rows().0.to_vec()
                        }
                        rows => rows.rows().0.to_vec(),
                    };
                    for (at, (got, want)) in shown.iter().zip(&want).enumerate() {
                        assert!(
                            at % 4 == 3 || got.abs_diff(*want) <= 1,
                            "{location} {reads:?} picture {count} at {at}: {got}, not {want}"
                        );
                    }
                }
            }
        }
    }

    /// Each pixel of a smaller picture is the average of the area it covers, at a whole ratio and
    /// at a broken one.
    #[test]
    fn a_smaller_picture_averages_what_it_covers() {
        let gpu = Gpu::open(None).unwrap();
        for (from, to) in [((8, 8), (4, 4)), ((12, 6), (8, 4)), ((10, 14), (4, 6))] {
            let source = Size {
                width: from.0,
                height: from.1,
            };
            let output = Size {
                width: to.0,
                height: to.1,
            };
            let value = |x: u32, y: u32, c: u32| (x * 37 + y * 91 + c * 53) % 256;
            let pixels: Vec<u8> = (0..from.1)
                .flat_map(|y| {
                    (0..from.0).flat_map(move |x| {
                        (0..4).map(move |c| if c == 3 { 255 } else { value(x, y, c) as u8 })
                    })
                })
                .collect();
            let picture = filled(&gpu, source, DXGI_FORMAT_B8G8R8A8_UNORM, &pixels);
            let mut stage = Stage::new(&gpu, Geometry { source, output }, None).unwrap();
            let (rows, stride) = stage
                .payload(&picture, Changed::Somewhere, Reads::Memory)
                .unwrap()
                .rows();
            let (rx, ry) = (
                f64::from(from.0) / f64::from(to.0),
                f64::from(from.1) / f64::from(to.1),
            );
            let covered = |at: u32, low: f64, high: f64| {
                (high.min(f64::from(at) + 1.0) - low.max(f64::from(at))).max(0.0)
            };
            for y in 0..to.1 {
                for x in 0..to.0 {
                    for c in 0..3 {
                        let (left, top) = (f64::from(x) * rx, f64::from(y) * ry);
                        let sum: f64 = (0..from.1)
                            .flat_map(|v| (0..from.0).map(move |u| (u, v)))
                            .map(|(u, v)| {
                                f64::from(value(u, v, c))
                                    * covered(u, left, left + rx)
                                    * covered(v, top, top + ry)
                            })
                            .sum();
                        let got = rows[y as usize * stride + (x * 4 + c) as usize];
                        let want = sum / (rx * ry);
                        assert!(
                            (f64::from(got) - want).abs() <= 1.0,
                            "{from:?} to {to:?} at {x},{y} channel {c}: {got}, not {want}"
                        );
                    }
                }
            }
        }
    }

    /// The shader maps an HDR picture as `tone::map` does.
    #[test]
    fn an_hdr_picture_is_mapped_as_the_reference_maps_it() {
        let gpu = Gpu::open(None).unwrap();
        let size = Size {
            width: 64,
            height: 16,
        };
        let colors: Vec<[f32; 3]> = (0..size.width * size.height)
            .map(|i| {
                let v = i as f32 / 100.0;
                [v, v * 0.4, (v * 7.0).fract() - 0.1]
            })
            .collect();
        let pixels: Vec<u8> = colors
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 1.0])
            .flat_map(f32::to_ne_bytes)
            .collect();
        let picture = filled(&gpu, size, DXGI_FORMAT_R32G32B32A32_FLOAT, &pixels);
        for white in [1.0, 2.5] {
            let mut stage = Stage::new(&gpu, same(size), Some(white)).unwrap();
            let (rows, _) = stage
                .payload(&picture, Changed::Somewhere, Reads::PinnedMemory)
                .unwrap()
                .rows();
            for (got, color) in rows.as_chunks::<4>().0.iter().zip(&colors) {
                let [r, g, b] = tone::map(*color, white);
                for (got, want) in [(got[0], b), (got[1], g), (got[2], r)] {
                    assert!(
                        got.abs_diff(want) <= 1,
                        "{color:?} at {white}: {got}, not {want}"
                    );
                }
            }
        }
    }
}
