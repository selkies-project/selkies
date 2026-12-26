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
