/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Same-device BGRA scaling for WGC-to-NVENC output sizing.
//!
//! One D3D11 video processor reads the native WGC texture and writes a
//! persistent output texture of the requested video size. NVENC sees only the
//! output texture, and only its encoded bitstream reaches the CPU. Input views
//! are retained per pool texture, just as NVENC registrations are. Nothing
//! crosses adapters or uses a CPU readback.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::Interface;

use super::geometry::Geometry;

/// The resources of one output-sized D3D11VideoProcessor session.
pub(super) struct VideoScaler {
    device: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    output: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    geometry: Geometry,
    inputs: HashMap<*mut c_void, ID3D11VideoProcessorInputView>,
}

impl VideoScaler {
    /// Build and probe the scaler on the same device as WGC and NVENC.
    ///
    /// `BIND_RENDER_TARGET` is the binding the output view requires. NVENC
    /// registers this texture directly; this driver need not also accept an
    /// `NVENC`-specific bind flag on a BGRA resource. A failure is returned
    /// before capture advertises a scaled stream; CPU encoding remains
    /// available for devices refusing this operation.
    pub(super) fn new(device: &ID3D11Device, geometry: Geometry) -> Result<Self, String> {
        let video_device = device
            .cast::<ID3D11VideoDevice>()
            .map_err(|e| format!("D3D11 video device: {e}"))?;
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("GetImmediateContext for scaling: {e}"))?
            .cast::<ID3D11VideoContext>()
            .map_err(|e| format!("D3D11 video context: {e}"))?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: geometry.source.width,
            InputHeight: geometry.source.height,
            OutputWidth: geometry.output.width,
            OutputHeight: geometry.output.height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            ..Default::default()
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
            .map_err(|e| format!("BGRA video processor enumerator: {e}"))?;
        unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .map_err(|e| format!("BGRA video processing is unsupported: {e}"))?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;
        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: geometry.output.width,
            Height: geometry.output.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output = None;
        unsafe { device.CreateTexture2D(&output_desc, None, Some(&mut output)) }
            .map_err(|e| format!("BGRA scaling output texture: {e}"))?;
        let output = output.ok_or_else(|| "BGRA scaling returned no output texture".to_string())?;
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        unsafe {
            let mut view = None;
            video_device
                .CreateVideoProcessorOutputView(&output, &enumerator, &view_desc, Some(&mut view))
                .map_err(|e| format!("BGRA output view: {e}"))?;
            let view = view.ok_or_else(|| "BGRA scaling returned no output view".to_string())?;
            Ok(Self {
                device: video_device,
                enumerator,
                context,
                processor,
                output,
                view,
                geometry,
                inputs: HashMap::new(),
            })
        }
    }

    /// Scale the native WGC texture. One progressive stream, a full source
    /// rectangle, and the exact requested output rectangle carry no implicit
    /// frame-rate conversion or color-space change.
    pub(super) fn scale(&mut self, input: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        let key = input.as_raw();
        if !self.inputs.contains_key(&key) {
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut view = None;
            unsafe {
                self.device.CreateVideoProcessorInputView(
                    input,
                    &self.enumerator,
                    &desc,
                    Some(&mut view),
                )
            }
            .map_err(|e| format!("BGRA input view: {e}"))?;
            let view = view.ok_or_else(|| "BGRA processing returned no input view".to_string())?;
            self.inputs.insert(key, view);
        }
        let input_view = self.inputs[&key].clone();
        let source = RECT {
            left: 0,
            top: 0,
            right: self.geometry.source.width as i32,
            bottom: self.geometry.source.height as i32,
        };
        let target = RECT {
            left: 0,
            top: 0,
            right: self.geometry.output.width as i32,
            bottom: self.geometry.output.height as i32,
        };
        unsafe {
            self.context
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&source));
            self.context
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&target));
            self.context
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&target));
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: windows::core::BOOL(1),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let result = unsafe {
            self.context.VideoProcessorBlt(
                &self.processor,
                &self.view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.map_err(|e| format!("BGRA VideoProcessorBlt: {e}"))?;
        Ok(&self.output)
    }

    /// The geometry's output width and height in video pixels.
    #[cfg(test)]
    pub(super) fn size(&self) -> super::geometry::Size {
        self.geometry.output
    }
}
