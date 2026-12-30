/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! NVENC on the Direct3D 11 device a Windows capture runs on: the texture the capture hands over
//! is registered with the session and coded where it lies, no pixel of it read, written, or
//! copied by anything but the encode engine.
//!
//! The session is an [`NvencSession`] like CUDA's, so its configuration, its color description,
//! its rate control, its held frames, and its references are the ones every other NVENC stream
//! has. What differs is the conversion to YUV, which is the engine's own here: it follows the
//! matrix the session declares, and weights the two columns of a chroma block where the CUDA
//! kernels average them. A 10-bit stream needs samples only those kernels compute, and is refused.

use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::core::Interface;

use super::*;

/// Textures a session keeps registered: a capture cycles a few, and past this the one longest
/// unused goes, so a capture opened again leaves none behind.
const TEXTURES: usize = 8;

/// A texture registered with the session, held so its registration cannot outlive it.
struct Registered {
    texture: ID3D11Texture2D,
    resource: NV_ENC_REGISTERED_PTR,
}

/// An NVENC session that codes textures of one Direct3D 11 device.
pub struct TextureEncoder {
    session: NvencSession,
    /// The longest unused first.
    inputs: Vec<Registered>,
    /// The device the session was opened on, which outlives it.
    _device: ID3D11Device,
}

// SAFETY: a session is driven by one thread at a time, and the device and its textures are free
// of any thread.
unsafe impl Send for TextureEncoder {}

impl std::ops::Deref for TextureEncoder {
    type Target = NvencSession;

    fn deref(&self) -> &NvencSession {
        &self.session
    }
}

impl std::ops::DerefMut for TextureEncoder {
    fn deref_mut(&mut self) -> &mut NvencSession {
        &mut self.session
    }
}

/// The driver's library, loaded once and resident for the process as the CUDA sessions keep it.
fn library() -> Result<Arc<NvencLibrary>, String> {
    static RESIDENT: std::sync::OnceLock<Arc<NvencLibrary>> = std::sync::OnceLock::new();
    if let Some(lib) = RESIDENT.get() {
        return Ok(lib.clone());
    }
    let lib = Arc::new(NvencEncoder::load_nvenc()?);
    nvenc_negotiate(&lib);
    Ok(RESIDENT.get_or_init(|| lib).clone())
}

/// The codecs the engine of `device`'s adapter encodes, and the formats it encodes each in.
///
/// # Errors
/// No driver, or a session that would not open, either of which a real session fails on too.
pub(crate) fn probe_codecs(
    device: &ID3D11Device,
) -> Result<Vec<(Codec, crate::encoders::Formats)>, String> {
    let lib = library()?;
    // SAFETY: the device outlives the probe's session, which closes before the call returns.
    unsafe {
        probe_session_codecs(
            &lib,
            NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
            device.as_raw(),
        )
    }
}

impl TextureEncoder {
    /// Open a session at the size, codec, and rate of `settings` on `device`, whose adapter the log
    /// calls `adapter`.
    ///
    /// # Errors
    /// A 10-bit stream, and all [`NvencEncoder::new`] is refused for.
    pub(crate) fn new(
        settings: &CaptureSettings,
        device: &ID3D11Device,
        adapter: String,
    ) -> Result<Self, String> {
        if settings.video_bit_depth >= 10 && matches!(settings.codec, Codec::H265 | Codec::Av1) {
            return Err("a texture is coded at 8 bits".into());
        }
        // SAFETY: the struct holds the device past the session.
        let session = unsafe {
            NvencSession::open(
                library()?,
                NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
                device.as_raw(),
                adapter,
                settings,
                &NvencTuning::default(),
            )
        }?;
        Ok(Self {
            session,
            inputs: Vec::new(),
            _device: device.clone(),
        })
    }

    /// Encode `texture`, B,G,R,A of the session's size, at the quantizer `crf` selects or the
    /// session's rate, as a key frame where `force_idr`. It is read until the call returns.
    pub(crate) fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_number: u64,
        crf: u32,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        // SAFETY: the resource is registered on this session, stays mapped for the encode alone,
        // and the texture behind it is held by `inputs`.
        unsafe {
            self.session.reconfigure_if_needed(crf);
            let resource = self.register(texture)?;
            let (funcs, session) = (self.session.nvenc_funcs, self.session.encoder_session);
            let mut map = NV_ENC_MAP_INPUT_RESOURCE {
                version: sv(NvStruct::MapInputResource),
                registeredResource: resource,
                ..Default::default()
            };
            let status = (funcs.nvEncMapInputResource.unwrap())(session, &mut map);
            if status != NVENCSTATUS::NV_ENC_SUCCESS {
                return Err(format!("Failed to map the captured texture ({status:?})"));
            }
            let coded = self.session.submit_frame(
                map.mappedResource,
                NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
                frame_number,
                force_idr,
                &mut || {},
            );
            (funcs.nvEncUnmapInputResource.unwrap())(session, map.mappedResource);
            coded
        }
    }

    /// The registration of `texture`, made the first time it comes.
    unsafe fn register(
        &mut self,
        texture: &ID3D11Texture2D,
    ) -> Result<NV_ENC_REGISTERED_PTR, String> {
        if let Some(at) = self
            .inputs
            .iter()
            .position(|r| r.texture.as_raw() == texture.as_raw())
        {
            let input = self.inputs.remove(at);
            let resource = input.resource;
            self.inputs.push(input);
            return Ok(resource);
        }
        if self.inputs.len() == TEXTURES {
            let oldest = self.inputs.remove(0);
            self.unregister(oldest);
        }
        let mut register = NV_ENC_REGISTER_RESOURCE {
            version: sv(NvStruct::RegisterResource),
            resourceType: NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
            width: self.session.width,
            height: self.session.height,
            resourceToRegister: texture.as_raw(),
            bufferFormat: NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            bufferUsage: NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
            ..Default::default()
        };
        let status = (self.session.nvenc_funcs.nvEncRegisterResource.unwrap())(
            self.session.encoder_session,
            &mut register,
        );
        if status != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!(
                "Failed to register the captured texture ({status:?})"
            ));
        }
        self.inputs.push(Registered {
            texture: texture.clone(),
            resource: register.registeredResource,
        });
        Ok(register.registeredResource)
    }

    unsafe fn unregister(&self, input: Registered) {
        (self.session.nvenc_funcs.nvEncUnregisterResource.unwrap())(
            self.session.encoder_session,
            input.resource,
        );
    }

    /// Let go of every texture, ahead of the capture that owns them.
    pub(crate) fn release_inputs(&mut self) {
        for input in std::mem::take(&mut self.inputs) {
            // SAFETY: nothing is mapped between two encodes.
            unsafe { self.unregister(input) };
        }
    }

    /// [`NvencEncoder::reconfigure_resolution`] for this session: false where the size stayed and
    /// the stream runs on, true where it restarts with a key frame.
    ///
    /// # Errors
    /// What the session cannot follow in place, for which the caller opens another.
    pub(crate) fn reconfigure_resolution(
        &mut self,
        settings: &CaptureSettings,
    ) -> Result<bool, String> {
        self.session.check_resize(settings)?;
        self.release_inputs();
        self.session.omit_stripe_headers = settings.omit_stripe_headers;
        if (settings.width as u32, settings.height as u32)
            == (self.session.width, self.session.height)
        {
            self.session.reconfigure_rate(settings);
            return Ok(false);
        }
        self.session.resize(settings)?;
        Ok(true)
    }
}

/// Unregister the textures ahead of the session, which closes ahead of the device.
impl Drop for TextureEncoder {
    fn drop(&mut self) {
        self.release_inputs();
        // SAFETY: nothing of the session is used after.
        unsafe { self.session.close() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webcam::decode::{Decoder as _, VideoDecoder};
    use crate::windows::adapters::{Gpu, list};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    /// A picture of `width` x `height` with something to code in it, or all of one `shade` of gray.
    fn texture(gpu: &Gpu, width: u32, height: u32, shade: Option<u8>) -> ID3D11Texture2D {
        let gray = |i| {
            shade.map_or_else(
                || (i % width / 16 * 9 + i / width / 16 * 5) % 256,
                u32::from,
            )
        };
        let pixels: Vec<u32> = (0..width * height)
            .map(|i| 0xff00_0000 | (gray(i) * 0x0001_0101))
            .collect();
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
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut made = None;
        // SAFETY: the pixels are as many as the description tells, and outlive the call.
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, Some(&data), Some(&mut made))
        }
        .unwrap();
        made.unwrap()
    }

    /// AV1 caps a tile at 4096 pixels of width, which a wide window goes past: with a column more
    /// the session opens there, and what it codes decodes at its size.
    #[test]
    #[ignore = "requires an NVIDIA GPU with an AV1 engine"]
    fn gpu_an_av1_picture_wider_than_a_tile_is_coded() {
        let listed = list();
        let nvidia = listed.iter().find(|a| a.adapter.vendor == 0x10de);
        let gpu = Gpu::open(Some(nvidia.expect("an NVIDIA adapter"))).unwrap();
        let open = |width: u32, height: u32, tile_columns: Option<u32>| {
            let settings = CaptureSettings {
                codec: Codec::Av1,
                width: i32::try_from(width).unwrap(),
                height: i32::try_from(height).unwrap(),
                target_fps: 60.0,
                video_cbr_mode: true,
                video_bitrate_kbps: 20_000,
                omit_stripe_headers: true,
                ..Default::default()
            };
            let tuning = NvencTuning {
                tile_columns,
                ..Default::default()
            };
            // SAFETY: the device outlives the session, which the struct closes.
            unsafe {
                NvencSession::open(
                    library()?,
                    NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX,
                    gpu.device.as_raw(),
                    String::new(),
                    &settings,
                    &tuning,
                )
            }
            .map(|session| TextureEncoder {
                session,
                inputs: Vec::new(),
                _device: gpu.device.clone(),
            })
        };
        let coded = |width: u32, height: u32, tile_columns: Option<u32>| -> Result<_, String> {
            let picture = texture(&gpu, width, height, None);
            let mut session = open(width, height, tile_columns)?;
            let mut decoder = VideoDecoder::new(Codec::Av1)?;
            let (mut slowest, mut bytes) = (std::time::Duration::ZERO, 0);
            for i in 0..10 {
                let start = std::time::Instant::now();
                let frame = session.encode(&picture, i, 25, i == 0)?;
                if i > 0 {
                    slowest = slowest.max(start.elapsed());
                }
                bytes += frame.len();
                decoder.decode(&frame).map_err(|e| format!("{e:?}"))?;
            }
            let shown = decoder.frame().ok_or("no picture")?;
            let size = [shown.width, shown.height].map(|side| u32::try_from(side).unwrap());
            assert_eq!(size, [width, height]);
            Ok((slowest, bytes))
        };
        let mut failed = Vec::new();
        for (width, height) in [
            (4080, 2318),
            (4096, 2304),
            (4112, 1440),
            (4112, 1984),
            (4112, 2000),
            (4112, 2338),
            (5120, 1440),
            (5120, 2160),
            (5120, 2880),
        ] {
            let [one, two] = [1, 2].map(|columns| coded(width, height, Some(columns)));
            let ours = coded(width, height, None);
            println!("{width}x{height}: one column {one:?}, two {two:?}, ours {ours:?}");
            if ours.is_err() {
                failed.push((width, height));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// A session of textures past one AV1 tile, or past the size its level is held to, shrinks and
    /// grows back in place, the first picture after each resize whole and new.
    #[test]
    #[ignore = "requires an NVIDIA GPU with an AV1 engine"]
    fn gpu_an_av1_texture_past_4096x2160_is_coded_and_resized() {
        let listed = list();
        let nvidia = listed.iter().find(|a| a.adapter.vendor == 0x10de);
        let gpu = Gpu::open(Some(nvidia.expect("an NVIDIA adapter"))).unwrap();
        let mut failed = Vec::new();
        for (w, h) in [
            (4096, 2160),
            (4112, 1440),
            (4112, 2160),
            (4112, 2338),
            (4096, 2304),
            (5120, 1440),
            (5120, 2160),
            (5120, 2880),
        ] {
            let mut settings = CaptureSettings {
                codec: Codec::Av1,
                width: w,
                height: h,
                target_fps: 60.0,
                video_cbr_mode: true,
                video_bitrate_kbps: 20_000,
                omit_stripe_headers: true,
                ..Default::default()
            };
            let mut session = match TextureEncoder::new(&settings, &gpu.device, String::new()) {
                Ok(session) => session,
                Err(e) => {
                    failed.push(format!("{w}x{h}: {e}"));
                    continue;
                }
            };
            let mut decoder = VideoDecoder::new(Codec::Av1).expect("a decoder");
            let sizes = [
                (w, h),
                (4096.min(w), 1440),
                (w, h),
                (1280, 720),
                (320, 240),
                (w, h),
            ];
            for (i, (width, height)) in (0u8..).zip(sizes) {
                (settings.width, settings.height) = (width, height);
                if i > 0
                    && let Err(e) = session.reconfigure_resolution(&settings)
                {
                    failed.push(format!("{w}x{h}: to {width}x{height}: {e}"));
                    break;
                }
                let shade = 40 + 30 * i;
                let [width, height] = [width, height].map(|side| u32::try_from(side).unwrap());
                let picture = texture(&gpu, width, height, Some(shade));
                let coded = session
                    .encode(&picture, u64::from(i), 25, i == 0)
                    .expect("encode");
                assert!(decoder.decode(&coded).expect("decode"), "a picture");
                let shown = decoder.frame().expect("a picture");
                let size = [shown.width, shown.height].map(|side| u32::try_from(side).unwrap());
                assert_eq!(size, [width, height]);
                // Of the same gray everywhere, across the seam of the tiles too.
                let y = 16 + (i32::from(shade) * 219 + 127) / 255;
                let row = &shown.y[shown.y_stride * (shown.height / 2)..][..shown.width];
                assert!(
                    row.iter().all(|&seen| (i32::from(seen) - y).abs() <= 3),
                    "{w}x{h}: {width}x{height} is not {y}: {:?}",
                    &row[..8]
                );
                println!("{w}x{h}: {width}x{height} coded, {} bytes", coded.len());
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }
}
