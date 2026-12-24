/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One pass of the GPU over a captured picture: down to the stream's size, each pixel the average
//! of the area it covers, and from an HDR desktop's floats to 8 bits (`capturer::tone`).

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::PCSTR;

use super::adapters::Gpu;
use crate::capturer::fit::{Geometry, Size};
use crate::capturer::tone;

/// The pass, with `tone::HLSL` ahead of it. Shader model 4 runs on every device that captures.
const HLSL: &str = "
float4 whole(uint id : SV_VertexID) : SV_Position {
    return float4(id == 1 ? 3 : -1, id == 2 ? -3 : 1, 0, 1);
}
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
Texture2D<float4> picture : register(t0);
cbuffer Constants : register(b0) { float2 ratio; float2 size; float white; bool hdr; }
";

#[repr(C)]
struct Constants {
    ratio: [f32; 2],
    size: [f32; 2],
    white: f32,
    hdr: u32,
    pad: [u32; 2],
}

/// The pass from one geometry to another, and the texture it draws into.
pub(super) struct Draw {
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    view: ID3D11RenderTargetView,
    target: ID3D11Texture2D,
    output: Size,
}

/// A texture on `device`, for the uses `bind` names.
pub(super) fn texture(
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

/// The code of the function `entry` for `target`.
fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let source = [DECLARED, tone::HLSL, HLSL].concat();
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

impl Draw {
    /// The pass for pictures of `geometry`, linear where `white` tells the desktop's SDR white.
    pub fn new(gpu: &Gpu, geometry: Geometry, white: Option<f32>) -> Result<Self, String> {
        use windows::core::s;
        let device = &gpu.device;
        let vertex_code = compile(s!("whole"), s!("vs_4_0"))?;
        let pixel_code = compile(s!("average"), s!("ps_4_0"))?;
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
        let target = texture(
            device,
            output,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
        )?;
        let failed = |e| format!("the picture's pass: {e}");
        let (mut vertex, mut pixel, mut constants, mut view) = (None, None, None, None);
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
                        ByteWidth: size_of::<Constants>() as u32,
                        Usage: D3D11_USAGE_IMMUTABLE,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    Some(&D3D11_SUBRESOURCE_DATA {
                        pSysMem: (&raw const values).cast(),
                        ..Default::default()
                    }),
                    Some(&mut constants),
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
            constants: constants.ok_or(made)?,
            view: view.ok_or(made)?,
            target,
            output,
        })
    }

    /// The texture that shows the picture drawn last.
    pub fn target(&self) -> &ID3D11Texture2D {
        &self.target
    }

    /// Draw `picture`, and return the texture that shows it until the next one is drawn.
    pub fn draw(&self, picture: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        let mut read = None;
        // SAFETY: every object lives on the device whose context is used, and the state set here
        // is the only state the context ever has.
        unsafe {
            self.device
                .CreateShaderResourceView(picture, None, Some(&mut read))
                .map_err(|e| format!("the captured texture cannot be read: {e}"))?;
            let c = &self.context;
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetShaderResources(0, Some(&[read]));
            c.OMSetRenderTargets(Some(&[Some(self.view.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: self.output.width as f32,
                Height: self.output.height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            c.Draw(3, 0);
            c.PSSetShaderResources(0, Some(&[None]));
            c.OMSetRenderTargets(None, None);
        }
        Ok(&self.target)
    }
}
