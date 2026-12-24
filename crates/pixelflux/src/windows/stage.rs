/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What becomes of a captured texture on its way to the encoder: drawn to the stream's size and
//! to 8 bits where it is neither yet (`draw`), and read into memory for a session that takes its
//! pictures there.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::adapters::Gpu;
use super::draw::Draw;
use crate::capturer::Payload;
use crate::capturer::fit::{Geometry, Size};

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

/// A texture the CPU reads, and what it holds of the picture.
struct Staging {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    mapped: Option<D3D11_MAPPED_SUBRESOURCE>,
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
        // SAFETY: the two textures have one size and format, and the copy is read once mapped.
        unsafe {
            self.context.CopyResource(&self.texture, picture);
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

/// The way of one capture's textures to its encoder.
pub(super) struct Stage {
    gpu: Gpu,
    output: Size,
    draw: Option<Draw>,
    staging: Option<Staging>,
    /// The picture for a device that keeps the address, a row's bytes after another's.
    pinned: Vec<u8>,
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
            output: geometry.output,
            draw,
            staging: None,
            pinned: Vec::new(),
            drawn: false,
            read: None,
        })
    }

    /// A new picture came: what was made of the last one is stale.
    pub fn renew(&mut self) {
        self.drawn = false;
        self.read = None;
    }

    /// `picture` as a session `reads` it. What was made of it holds until [`Self::renew`], so a
    /// still screen's picture is drawn and read once.
    pub fn payload<'a>(
        &'a mut self,
        picture: &'a ID3D11Texture2D,
        reads: Reads,
    ) -> Result<Payload<'a>, String> {
        let shown = match &self.draw {
            Some(draw) if self.drawn => draw.target(),
            Some(draw) => {
                let shown = draw.draw(picture)?;
                self.drawn = true;
                shown
            }
            None => picture,
        };
        if reads == Reads::Texture {
            return Ok(Payload::Texture(shown));
        }
        let staging = match &mut self.staging {
            Some(staging) => staging,
            none => none.insert(Staging::new(&self.gpu, self.output)?),
        };
        let row = self.output.width as usize * 4;
        let height = self.output.height as usize;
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
            for (to, from) in self.pinned.chunks_exact_mut(row).zip(rows.chunks(pitch)) {
                to.copy_from_slice(&from[..row]);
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
                stage.payload(&picture, Reads::Texture).unwrap(),
                Payload::Texture(t) if *t == picture
            ));
            for reads in [Reads::Memory, Reads::PinnedMemory, Reads::Memory] {
                let (rows, stride) = stage.payload(&picture, reads).unwrap().rows();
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
        assert_eq!(first(stage.payload(&one, Reads::Memory).unwrap()), 1);
        assert_eq!(first(stage.payload(&two, Reads::Memory).unwrap()), 1);
        stage.renew();
        assert_eq!(first(stage.payload(&two, Reads::Memory).unwrap()), 2);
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
            let (rows, stride) = stage.payload(&picture, Reads::Memory).unwrap().rows();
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
            let (rows, _) = stage.payload(&picture, Reads::PinnedMemory).unwrap().rows();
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
