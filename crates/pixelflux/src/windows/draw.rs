/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The GPU's passes over a captured picture. One draws it down to the stream's size, each pixel
//! the average of the area it covers, and from an HDR desktop's floats to 8 bits
//! (`capturer::tone`); the other turns a duplicated desktop upright and lays the pointer over it
//! (`capturer::duplicate`).

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::{PCSTR, s};

use super::adapters::Gpu;
use crate::capturer::duplicate::{Shape, Turn};
use crate::capturer::fit::{Geometry, Size};
use crate::capturer::tone;

/// A triangle over the whole target, for every pass. Shader model 4 runs on every device that
/// captures.
const WHOLE: &str = "
Texture2D<float4> picture : register(t0);
float4 whole(uint id : SV_VertexID) : SV_Position {
    return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1);
}
";

/// The pass to the stream's size, with `tone::HLSL` ahead of it.
const AVERAGE: &str = "
float4 average(float4 at : SV_Position) : SV_Target {
    float2 low = (at.xy - 0.5) * ratio;
    float2 high = low + ratio;
    int2 last = int2(size) - 1;
    float3 sum = 0;
    float area = 0;
    for (int y = int(low.y); y < high.y; y++) {
        for (int x = int(low.x); x < high.x; x++) {
            float2 covered = min(high, float2(x, y) + 1) - max(low, float2(x, y));
            float3 rgb = picture.Load(int3(min(int2(x, y), last), 0)).rgb;
            sum += (hdr ? tone(rgb) : rgb) * covered.x * covered.y;
            area += covered.x * covered.y;
        }
    }
    return float4(sum / area, 1);
}
";

/// What the shader reads beside the picture, laid out as its constant buffer.
const DECLARED: &str = "
cbuffer Constants : register(b0) { float2 ratio; float2 size; float white; bool hdr; }
";

#[repr(C)]
#[derive(Clone, Copy)]
struct Constants {
    ratio: [f32; 2],
    size: [f32; 2],
    white: f32,
    hdr: u32,
    pad: [u32; 2],
}

/// One shader over a whole target, and the target.
struct Pass {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    view: ID3D11RenderTargetView,
    target: ID3D11Texture2D,
    size: Size,
}

/// The pass from one geometry to another.
pub(super) struct Draw(Pass);

/// A texture on `device`, for the uses `bind` names.
pub(crate) fn texture(
    device: &ID3D11Device,
    size: Size,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let mut made = None;
    // SAFETY: the call reads the description and writes the object.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut made)) }
        .map_err(|e| format!("a {}x{} texture: {e}", size.width, size.height))?;
    made.ok_or_else(|| "the device gave no texture".into())
}

/// The code of the function `entry` of `source` for `target`.
fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let (mut code, mut errors) = (None, None);
    let bytes = |blob: &ID3DBlob| {
        // SAFETY: a blob's pointer spans its size.
        unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
            .to_vec()
    };
    // SAFETY: the source spans the length told, and the call writes the two objects.
    let made = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (made, code) {
        (Ok(()), Some(code)) => Ok(bytes(&code)),
        (made, _) => Err(format!(
            "the shader does not compile: {made:?} {}",
            errors.map_or_else(String::new, |e| String::from_utf8_lossy(&bytes(&e))
                .into_owned())
        )),
    }
}

impl Pass {
    /// The pass of the function `entry` in `source` to a target of `size` and `format`, which reads
    /// `constants`.
    fn new<C: Copy>(
        gpu: &Gpu,
        source: &str,
        entry: PCSTR,
        constants: &C,
        size: Size,
        format: DXGI_FORMAT,
    ) -> Result<Self, String> {
        let device = &gpu.device;
        let vertex_code = compile(WHOLE, s!("whole"), s!("vs_4_0"))?;
        let pixel_code = compile(&[WHOLE, source].concat(), entry, s!("ps_4_0"))?;
        let target = texture(
            device,
            size,
            format,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
        )?;
        let failed = |e| format!("the picture's pass: {e}");
        let (mut vertex, mut pixel, mut buffer, mut view) = (None, None, None, None);
        // SAFETY: the calls read the code and the values they are handed and write the objects.
        unsafe {
            device
                .CreateVertexShader(&vertex_code, None, Some(&mut vertex))
                .map_err(failed)?;
            device
                .CreatePixelShader(&pixel_code, None, Some(&mut pixel))
                .map_err(failed)?;
            device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: size_of::<C>() as u32,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    Some(&D3D11_SUBRESOURCE_DATA {
                        pSysMem: (&raw const *constants).cast(),
                        ..Default::default()
                    }),
                    Some(&mut buffer),
                )
                .map_err(failed)?;
            device
                .CreateRenderTargetView(&target, None, Some(&mut view))
                .map_err(failed)?;
        }
        let made = "the device gave no object for the picture's pass";
        Ok(Self {
            context: gpu.context.clone(),
            device: device.clone(),
            vertex: vertex.ok_or(made)?,
            pixel: pixel.ok_or(made)?,
            constants: buffer.ok_or(made)?,
            view: view.ok_or(made)?,
            target,
            size,
        })
    }

    /// Draw over the target from the textures `reads`, in the order the shader names them.
    fn draw(&self, reads: &[&ID3D11Texture2D]) -> Result<(), String> {
        let views = reads
            .iter()
            .map(|texture| {
                let mut read = None;
                // SAFETY: the call makes a view of a texture on its own device.
                unsafe {
                    self.device
                        .CreateShaderResourceView(*texture, None, Some(&mut read))
                }
                .map_err(|e| format!("the captured texture cannot be read: {e}"))?;
                Ok(read)
            })
            .collect::<Result<Vec<_>, String>>()?;
        // SAFETY: every object lives on the device whose context is used, and the state set here
        // is the only state the context ever has.
        unsafe {
            let c = &self.context;
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetShaderResources(0, Some(&views));
            c.OMSetRenderTargets(Some(&[Some(self.view.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.size.width as f32,
                Height: self.size.height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.Draw(3, 0);
            c.PSSetShaderResources(0, Some(&vec![None; views.len()]));
            c.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

impl Draw {
    /// The pass for pictures of `geometry`, linear where `white` tells the desktop's SDR white.
    pub fn new(gpu: &Gpu, geometry: Geometry, white: Option<f32>) -> Result<Self, String> {
        let Geometry { source, output } = geometry;
        let values = Constants {
            ratio: [
                source.width as f32 / output.width as f32,
                source.height as f32 / output.height as f32,
            ],
            size: [source.width as f32, source.height as f32],
            white: white.unwrap_or(1.0),
            hdr: u32::from(white.is_some()),
            pad: [0; 2],
        };
        Pass::new(
            gpu,
            &[DECLARED, tone::HLSL, AVERAGE].concat(),
            s!("average"),
            &values,
            output,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )
        .map(Self)
    }

    /// The texture that shows the picture drawn last.
    pub fn target(&self) -> &ID3D11Texture2D {
        &self.0.target
    }

    /// Draw `picture`, and return the texture that shows it until the next one is drawn.
    pub fn draw(&self, picture: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        self.0.draw(&[picture])?;
        Ok(&self.0.target)
    }
}

/// The pass that shows a duplicated desktop as its user sees it. The pointer is laid over an HDR
/// desktop at its SDR white.
const COMPOSE: &str = "
Texture2D<float4> pointer : register(t1);
cbuffer Constants : register(b0) {
    int2 size; int2 place; int2 extent; int turn; int blends; float white; int hdr; int2 pad;
}
float3 encoded(float3 c) {
    return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1.0 / 2.4) - 0.055;
}
float3 decoded(float3 c) {
    return c <= 0.04045 ? c / 12.92 : pow(abs(c + 0.055) / 1.055, 2.4);
}
float4 compose(float4 at : SV_Position) : SV_Target {
    int2 to = int2(at.xy);
    int2 from = to;
    if (turn == 1) from = int2(to.y, size.x - 1 - to.x);
    if (turn == 2) from = size - 1 - to;
    if (turn == 3) from = int2(size.y - 1 - to.y, to.x);
    float3 rgb = picture.Load(int3(from, 0)).rgb;
    int2 over = to - place;
    if (over.x >= 0 && over.y >= 0 && over.x < extent.x && over.y < extent.y) {
        float4 c = pointer.Load(int3(over, 0));
        if (!blends && c.a == 0) {
            float3 seen = hdr ? encoded(saturate(rgb / white)) : rgb;
            uint3 flipped = uint3(seen * 255 + 0.5) ^ uint3(c.rgb * 255 + 0.5);
            float3 shown = float3(flipped) / 255;
            if (c.r + c.g + c.b > 0) rgb = hdr ? decoded(shown) * white : shown;
        } else {
            rgb = lerp(rgb, hdr ? decoded(c.rgb) * white : c.rgb, c.a);
        }
    }
    return float4(rgb, 1);
}
";

/// What [`COMPOSE`] reads beside its textures, laid out as its constant buffer.
#[repr(C)]
#[derive(Clone, Copy)]
struct Placed {
    size: [i32; 2],
    place: [i32; 2],
    extent: [i32; 2],
    turn: i32,
    blends: i32,
    white: f32,
    hdr: i32,
    pad: [i32; 2],
}

/// A duplicated desktop turned upright with the pointer over it.
pub(super) struct Compose {
    pass: Pass,
    device: ID3D11Device,
    values: Placed,
    /// The pointer's picture; one transparent pixel until there is one.
    pointer: ID3D11Texture2D,
}

impl Compose {
    /// For desktops of `format` that are `upright` once turned by `turn`, linear where `white`
    /// tells the desktop's SDR white.
    pub fn new(
        gpu: &Gpu,
        upright: Size,
        turn: Turn,
        format: DXGI_FORMAT,
        white: Option<f32>,
    ) -> Result<Self, String> {
        let values = Placed {
            size: [upright.width as i32, upright.height as i32],
            place: [0; 2],
            extent: [0; 2],
            turn: match turn {
                Turn::None => 0,
                Turn::Quarter => 1,
                Turn::Half => 2,
                Turn::ThreeQuarters => 3,
            },
            blends: 0,
            white: white.unwrap_or(1.0).max(1.0e-3),
            hdr: i32::from(white.is_some()),
            pad: [0; 2],
        };
        let one = Size {
            width: 1,
            height: 1,
        };
        Ok(Self {
            pass: Pass::new(gpu, COMPOSE, s!("compose"), &values, upright, format)?,
            device: gpu.device.clone(),
            values,
            pointer: texture(
                &gpu.device,
                one,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE,
            )?,
        })
    }

    /// Lay `shape` over the desktop from now on.
    pub fn shape(&mut self, shape: &Shape) -> Result<(), String> {
        self.pointer = texture(
            &self.device,
            shape.size,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_SHADER_RESOURCE,
        )?;
        self.values.extent = [shape.size.width as i32, shape.size.height as i32];
        self.values.blends = i32::from(shape.blends);
        // SAFETY: the rows span the texture just made.
        unsafe {
            self.pass.context.UpdateSubresource(
                &self.pointer,
                0,
                None,
                shape.pixels.as_ptr().cast(),
                shape.size.width * 4,
                0,
            );
        }
        Ok(())
    }

    /// The texture `desktop` was drawn into last.
    pub fn target(&self) -> &ID3D11Texture2D {
        &self.pass.target
    }

    /// Draw `desktop` with the pointer's top left at `place`, or without it.
    pub fn draw(&self, desktop: &ID3D11Texture2D, place: Option<(i32, i32)>) -> Result<(), String> {
        let values = Placed {
            place: place.map_or([0; 2], |(x, y)| [x, y]),
            extent: place.map_or([0; 2], |_| self.values.extent),
            ..self.values
        };
        // SAFETY: the values span the buffer, which was made for them.
        unsafe {
            self.pass.context.UpdateSubresource(
                &self.pass.constants,
                0,
                None,
                (&raw const values).cast(),
                0,
                0,
            );
        }
        self.pass.draw(&[desktop, &self.pointer])
    }
}

#[cfg(test)]
mod tests {
    use super::super::stage::{Reads, Stage};
    use super::*;
    use crate::capturer::Changed;
    use crate::capturer::duplicate::{Kind, over};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32A32_FLOAT;

    const TURNS: [Turn; 4] = [Turn::None, Turn::Quarter, Turn::Half, Turn::ThreeQuarters];

    /// The linear light of an 8-bit sRGB value.
    fn linear(v: u8) -> f32 {
        let v = f32::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    /// A desktop turned every way a monitor can be, with every kind of pointer over its middle and
    /// over its edges, is what the CPU makes of the two. An HDR desktop that shows the same looks
    /// the same, but where a pointer mixes with it, which it does in linear light.
    #[test]
    fn a_duplicated_desktop_is_shown_as_its_user_sees_it() {
        let gpu = Gpu::open(None).unwrap();
        let surface = Size {
            width: 12,
            height: 8,
        };
        let pixels: Vec<[u8; 4]> = (0..surface.width * surface.height)
            .map(|i| [(i * 29) as u8, (i * 53) as u8, (i * 91) as u8, 255])
            .collect();
        let color: Vec<u8> = (0..3 * 4).flat_map(|i| [i * 20, 200, 90, i * 23]).collect();
        let masked: Vec<u8> = (0..3 * 4)
            .flat_map(|i| [i * 20, 0, 255, if i % 2 == 0 { 0 } else { 255 }])
            .collect();
        let mono = [0xc0, 0xa0, 0x60, 0xa0, 0x40, 0xe0, 0x00, 0x20];
        let shapes = [
            Shape::read(Kind::Masked, (3, 4), 12, &masked).unwrap(),
            Shape::read(Kind::Monochrome, (3, 4), 1, &mono).unwrap(),
            Shape::read(Kind::Color, (3, 4), 12, &color).unwrap(),
        ];
        for (white, format, shapes) in [
            (None, DXGI_FORMAT_B8G8R8A8_UNORM, &shapes[..]),
            (Some(2.5), DXGI_FORMAT_R32G32B32A32_FLOAT, &shapes[..2]),
        ] {
            let bytes: Vec<u8> = match white {
                None => pixels.concat(),
                Some(white) => pixels
                    .iter()
                    .flat_map(|&[b, g, r, _]| [r, g, b].map(|v| linear(v) * white))
                    .collect::<Vec<f32>>()
                    .chunks(3)
                    .flat_map(|c| [c[0], c[1], c[2], 1.0])
                    .flat_map(f32::to_ne_bytes)
                    .collect(),
            };
            let desktop =
                texture(&gpu.device, surface, format, D3D11_BIND_SHADER_RESOURCE).unwrap();
            // SAFETY: the rows span the texture.
            unsafe {
                gpu.context.UpdateSubresource(
                    &desktop,
                    0,
                    None,
                    bytes.as_ptr().cast(),
                    bytes.len() as u32 / surface.height,
                    0,
                );
            }
            for turn in TURNS {
                let upright = turn.upright(surface);
                let mut compose = Compose::new(&gpu, upright, turn, format, white).unwrap();
                for shape in shapes {
                    compose.shape(shape).unwrap();
                    for place in [None, Some((3, 2)), Some((-1, -2)), Some((7, 6))] {
                        compose.draw(&desktop, place).unwrap();
                        let same = Geometry {
                            source: upright,
                            output: upright,
                        };
                        let mut stage = Stage::new(&gpu, same, white).unwrap();
                        let (rows, _) = stage
                            .payload(compose.target(), Changed::Somewhere, Reads::PinnedMemory)
                            .unwrap()
                            .rows();
                        for y in 0..surface.height as i32 {
                            for x in 0..surface.width as i32 {
                                let at = turn.place(surface, (x, y, 1, 1));
                                let mut want = pixels[(y * surface.width as i32 + x) as usize];
                                if let Some((left, top)) = place
                                    && let Some(pixel) = shape.at(at.0 - left, at.1 - top)
                                {
                                    want = over(pixel, shape.blends, want);
                                }
                                let got =
                                    (at.1 as usize * upright.width as usize + at.0 as usize) * 4;
                                for (got, want) in rows[got..got + 3].iter().zip(want) {
                                    assert!(
                                        got.abs_diff(want) <= 1,
                                        "{white:?} {turn:?} {place:?} at {x},{y}: {got}, not {want}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
