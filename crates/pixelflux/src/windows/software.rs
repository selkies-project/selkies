/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows software encode path: a WGC texture is copied into one reusable
//! D3D11 staging texture, its rows are packed into a BGRA frame, and the shared
//! pixelflux pipeline encodes that frame. NVENC's direct-texture path does none
//! of this; the copy is made only where CPU encoding was requested or NVENC
//! could not start.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::geometry::{self, Geometry, Size};
use crate::CaptureSettings;
use crate::encoders::FrameSource;
#[cfg(test)]
use crate::encoders::codec::Codec;
use crate::encoders::software::EncodedStripe;
use crate::pipeline::X11Pipeline;
use fast_image_resize::{
    PixelType, Resizer,
    images::{Image, ImageRef},
};

/// One CPU encode session and the staging texture it reads WGC frames through.
///
/// The device context, staging texture, map, and unmap all stay on the capture
/// thread. Every map is balanced on the success path and on a row-copy panic by
/// [`FrameMap`]'s destructor, so a failed readback cannot leave the next frame's
/// texture mapped. Packing the rows is required because `RowPitch` may exceed
/// the visible BGRA width; the shared encoder takes a tightly packed frame.
pub(super) struct SoftwareEncoder {
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    geometry: Geometry,
    output: Option<(Resizer, Image<'static>)>,
    pipeline: X11Pipeline,
}

/// An active staging map that releases itself without relying on the caller.
struct FrameMap<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
    mapped: windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE,
}

impl Drop for FrameMap<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

impl SoftwareEncoder {
    /// Create the CPU pipeline and one readback texture of the capture's size.
    ///
    /// The shared pipeline is forced to its software H.264 rung because it would
    /// otherwise try the host NVENC path a second time. It retains the operator's
    /// bitrate, quality, GOP, reference, and threading settings.
    pub(super) fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        settings: &CaptureSettings,
    ) -> Result<Self, String> {
        Self::with_geometry(
            device,
            geometry::fit(settings, Size { width, height }),
            settings,
        )
    }

    /// Create the pipeline at the output's size and its readback at the native size.
    fn with_geometry(
        device: &ID3D11Device,
        geometry: Geometry,
        settings: &CaptureSettings,
    ) -> Result<Self, String> {
        let mut settings = settings.clone();
        settings.use_cpu = true;
        // Keep the requested codec: the shared pipeline selects its software encoder and
        // walks its own ladder where this build carries none.
        settings.width = geometry.output.width as i32;
        settings.height = geometry.output.height as i32;
        let pipeline = X11Pipeline::reading(settings, FrameSource::Host { rgba: false }, "Windows");
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("GetImmediateContext for CPU readback: {e}"))?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: geometry.source.width,
            Height: geometry.source.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .map_err(|e| format!("CreateTexture2D for CPU readback: {e}"))?;
        let staging = staging.ok_or_else(|| "CPU readback returned no texture".to_string())?;
        let output = (geometry.output != geometry.source).then(|| {
            (
                Resizer::new(),
                Image::new(
                    geometry.output.width,
                    geometry.output.height,
                    PixelType::U8x4,
                ),
            )
        });
        Ok(Self {
            context,
            staging,
            geometry,
            output,
            pipeline,
        })
    }

    /// Continue a stream at its next frame number after a hardware encoder demotion.
    pub(super) fn renumber_from(&mut self, next_frame: u16) {
        self.pipeline.renumber_from(next_frame);
    }

    /// Apply a live CBR/VBV/FPS change with the shared pipeline's own reconfiguration.
    pub(super) fn update_rate(&mut self, settings: &CaptureSettings) {
        self.pipeline.update_rate(
            settings.video_bitrate_kbps,
            settings.video_vbv_multiplier,
            settings.target_fps,
        );
    }

    /// Apply the display's live tunables without rebuilding the software session.
    pub(super) fn update_tunables(&mut self, settings: &CaptureSettings) {
        let tunables = crate::LiveTunables::from_settings(settings);
        self.pipeline.update_tunables(&tunables);
    }

    /// Tell the cleanup policy the link's measured rate where one is known.
    pub(super) fn set_link_rate(&mut self, kbps: i32) {
        self.pipeline.set_link_rate(kbps);
    }

    /// Read one WGC texture into packed BGRA rows and encode it.
    ///
    /// `force_idr` is passed to the shared pipeline, which also applies its own
    /// scheduled GOP and decides whether an otherwise-static frame needs sending.
    pub(super) fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        force_idr: bool,
    ) -> Result<Vec<EncodedStripe>, String> {
        if force_idr {
            self.pipeline.request_idr();
        }
        let pixels = self.read_pixels(texture)?;
        if let Some((resizer, output)) = &mut self.output {
            resizer
                .resize(
                    &ImageRef::new(
                        self.geometry.source.width,
                        self.geometry.source.height,
                        &pixels,
                        PixelType::U8x4,
                    )
                    .map_err(|e| format!("native BGRA input: {e}"))?,
                    output,
                    None,
                )
                .map_err(|e| format!("BGRA output resize: {e}"))?;
            Ok(self
                .pipeline
                .process(output.buffer(), output.width() as usize * 4))
        } else {
            Ok(self
                .pipeline
                .process(&pixels, self.geometry.source.width as usize * 4))
        }
    }

    /// Copy a frame into packed BGRA texture rows, honoring the staging pitch.
    fn read_pixels(&self, texture: &ID3D11Texture2D) -> Result<Vec<u8>, String> {
        unsafe { self.context.CopyResource(&self.staging, texture) };
        let mut mapped = Default::default();
        unsafe {
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| format!("Map CPU readback texture: {e}"))?;
        let frame = FrameMap {
            context: &self.context,
            texture: &self.staging,
            mapped,
        };
        let width = self.geometry.source.width as usize;
        let row_bytes = width * 4;
        let height = self.geometry.source.height as usize;
        let pitch = frame.mapped.RowPitch as usize;
        if pitch < row_bytes {
            return Err(format!(
                "CPU readback pitch {pitch} is smaller than the {row_bytes} BGRA bytes in a row"
            ));
        }
        let mut pixels = vec![0u8; row_bytes * height];
        let input = frame.mapped.pData as *const u8;
        for (y, row) in pixels.chunks_exact_mut(row_bytes).enumerate() {
            let source = unsafe { input.add(y * pitch) };
            let source = unsafe { std::slice::from_raw_parts(source, row_bytes) };
            row.copy_from_slice(source);
        }
        Ok(pixels)
    }
}

/// A test texture filled with its caller's BGRA pixels.
#[cfg(test)]
fn test_texture(device: &ID3D11Device, width: u32, height: u32, pixels: &[u8]) -> ID3D11Texture2D {
    use windows::Win32::Graphics::Direct3D11::{D3D11_SUBRESOURCE_DATA, D3D11_USAGE_DEFAULT};

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr() as *const std::ffi::c_void,
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, Some(&initial), Some(&mut texture)) }
        .expect("BGRA test texture");
    texture.expect("BGRA texture object")
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
        D3D11CreateDevice,
    };

    #[test]
    fn warp_readback_packs_bgra_rows_without_changing_the_pixels() {
        let flags = D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0);
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .expect("WARP D3D11 device");
        let device = device.expect("WARP device object");
        let expected: Vec<u8> = (0..8 * 3 * 4).map(|i| (i as u8).wrapping_mul(29)).collect();
        let texture = test_texture(&device, 8, 3, &expected);
        let pipeline_settings = CaptureSettings {
            codec: Codec::H264,
            width: 8,
            height: 3,
            ..Default::default()
        };
        let mut software =
            SoftwareEncoder::new(&device, 8, 3, &pipeline_settings).expect("software readback");
        let pixels = software.read_pixels(&texture).expect("BGRA readback");
        assert_eq!(pixels, expected, "padded GPU rows become packed BGRA rows");
        let stripes = software
            .encode(&texture, true)
            .expect("software H.264 encodes");
        assert!(!stripes.is_empty(), "the first frame is a key frame");

        let requested = CaptureSettings {
            codec: Codec::H264,
            width: 4,
            height: 2,
            ..Default::default()
        };
        let mut scaled = SoftwareEncoder::new(&device, 8, 4, &requested).expect("scaled readback");
        let texture = test_texture(&device, 8, 4, &(0..8 * 4 * 4).collect::<Vec<u8>>());
        let output = scaled.encode(&texture, true).expect("scaled H.264 encode");
        assert_eq!(output.len(), 1);
        let frame = output[0].data.as_ref();
        assert_eq!(u16::from_be_bytes(frame[6..8].try_into().unwrap()), 4);
        assert_eq!(u16::from_be_bytes(frame[8..10].try_into().unwrap()), 2);
    }
}
