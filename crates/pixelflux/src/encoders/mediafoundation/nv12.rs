/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A picture as the encoder takes it: B,G,R,A drawn to NV12 by the adapter's video processor,
//! BT.709 at limited range, in the GPU's memory from end to end.

use std::mem::ManuallyDrop;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL,
};
use windows::core::Interface;

use crate::capturer::fit::Size;
use crate::windows::texture;

/// The NV12 textures in turn. An encoder may hold on to a picture past the unit it gave for it.
const PICTURES: usize = 4;

/// The older interface's words for RGB at full range, and for BT.709 at limited range.
const RGB_FULL: D3D11_VIDEO_PROCESSOR_COLOR_SPACE =
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
const BT709_LIMITED: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    _bitfield: 1 << 2 | 1 << 4,
};

/// The conversion of one size of picture.
pub(super) struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    targets: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

impl Converter {
    /// For pictures of `size` on `device`.
    ///
    /// # Errors
    /// A device without a video processor, or one that does not convert these formats.
    pub fn new(device: &ID3D11Device, size: Size) -> Result<Self, String> {
        let failed = |e: windows::core::Error| format!("the adapter's video processor: {e}");
        let each_second = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: each_second,
            InputWidth: size.width,
            InputHeight: size.height,
            OutputFrameRate: each_second,
            OutputWidth: size.width,
            OutputHeight: size.height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let on = device;
        let device: ID3D11VideoDevice = on.cast().map_err(failed)?;
        // SAFETY: the calls ask for the device's context and make objects from descriptions.
        let (context, kinds, processor) = unsafe {
            let context: ID3D11VideoContext = on
                .GetImmediateContext()
                .and_then(|context| context.cast())
                .map_err(failed)?;
            let kinds = device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(failed)?;
            let processor = device.CreateVideoProcessor(&kinds, 0).map_err(failed)?;
            (context, kinds, processor)
        };
        let takes = |format: DXGI_FORMAT, how: i32| {
            // SAFETY: the call reads the processor's table.
            unsafe { kinds.CheckVideoProcessorFormat(format) }
                .is_ok_and(|served| served & how as u32 != 0)
        };
        if !takes(
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0,
        ) || !takes(
            DXGI_FORMAT_NV12,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0,
        ) {
            return Err("the adapter's video processor draws no NV12 from RGB".into());
        }
        // SAFETY: settings of the processor made above, which nothing else uses.
        unsafe {
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            if let Ok(newer) = context.cast::<ID3D11VideoContext1>() {
                newer.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                newer.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                context.VideoProcessorSetStreamColorSpace(&processor, 0, &RGB_FULL);
                context.VideoProcessorSetOutputColorSpace(&processor, &BT709_LIMITED);
            }
        }
        let targets = (0..PICTURES)
            .map(|_| {
                let target = texture(on, size, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?;
                let whole = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut view = None;
                // SAFETY: the call reads the description and writes the object.
                unsafe {
                    device.CreateVideoProcessorOutputView(&target, &kinds, &whole, Some(&mut view))
                }
                .map_err(failed)?;
                Ok((target, view.ok_or("the video processor gave no view")?))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            device,
            context,
            kinds,
            processor,
            targets,
            next: 0,
        })
    }

    /// `picture`, of the converter's size and on its device, as NV12. The texture is drawn over
    /// [`PICTURES`] calls later.
    pub fn convert(&mut self, picture: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        let whole = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        // SAFETY: the call reads the description and writes the object.
        unsafe {
            self.device
                .CreateVideoProcessorInputView(picture, &self.kinds, &whole, Some(&mut view))
        }
        .map_err(|e| format!("the video processor cannot read the picture: {e}"))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(view),
            ..Default::default()
        };
        let (target, drawn) = &self.targets[self.next];
        self.next = (self.next + 1) % self.targets.len();
        // SAFETY: the views are of this processor's kind and live past the call, and the one the
        // stream holds is let go of once.
        let done = unsafe {
            let done = self.context.VideoProcessorBlt(
                &self.processor,
                drawn,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done
        };
        done.map_err(|e| format!("the video processor did not draw the picture: {e}"))?;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::adapters::Gpu;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };

    /// The plain colors come out as BT.709 at limited range has them, luma and chroma.
    #[test]
    #[ignore = "requires a GPU with a video processor"]
    fn the_colors_are_bt709_at_limited_range() {
        let gpu = Gpu::open(None).unwrap();
        let size = Size {
            width: 320,
            height: 180,
        };
        let mut converter = Converter::new(&gpu.device, size).unwrap();
        for ([b, g, r], [y, u, v]) in [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([0, 0, 255], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([255, 0, 0], [32, 240, 118]),
        ] {
            let pixels = [b, g, r, 255].repeat((size.width * size.height) as usize);
            let picture = texture(
                &gpu.device,
                size,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
            )
            .unwrap();
            // SAFETY: the rows span the texture, and the copy is read while it is mapped.
            unsafe {
                gpu.context.UpdateSubresource(
                    &picture,
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    size.width * 4,
                    0,
                );
                let drawn = converter.convert(&picture).unwrap();
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                drawn.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut read = None;
                gpu.device
                    .CreateTexture2D(&desc, None, Some(&mut read))
                    .unwrap();
                let read = read.unwrap();
                gpu.context.CopyResource(&read, drawn);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                gpu.context
                    .Map(&read, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                let (pitch, rows) = (mapped.RowPitch as usize, size.height as usize);
                let planes =
                    std::slice::from_raw_parts(mapped.pData as *const u8, pitch * rows * 3 / 2);
                let chroma = pitch * (rows + rows / 4) + 100;
                let got = [
                    planes[pitch * (rows / 2) + 100],
                    planes[chroma],
                    planes[chroma + 1],
                ];
                gpu.context.Unmap(&read, 0);
                for (got, want) in got.into_iter().zip([y, u, v]) {
                    assert!(
                        got.abs_diff(want) <= 2,
                        "{r},{g},{b}: {got}, not {want} of {y},{u},{v}"
                    );
                }
            }
        }
    }
}
