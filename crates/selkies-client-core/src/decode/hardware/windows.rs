/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Windows' own decoders, through Media Foundation.
//!
//! Each codec's transform decodes with the graphics card where it is handed a Direct3D 11 device,
//! and gives textures of that device; without one it decodes on the processor, into memory. H.264
//! is part of Windows, and H.265, VP9, and AV1 come as extensions of its store, most of them there
//! from the start. All of them are asked for low latency: a frame goes in and its picture comes
//! out of the same call.
//!
//! `mfplat.dll` is looked up as the program runs, as an edition of Windows without its media
//! features has none.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::{Arc, OnceLock};

use libloading::Library;
use parking_lot::Mutex;
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT,
    MF_VERSION, MFMediaType_Video, MFSTARTUP_LITE, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_P010,
    MFVideoFormat_VP80, MFVideoFormat_VP90, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, HRESULT, Interface};

use crate::decode::VideoDecoder;
use crate::decode::color::{Depth, PlaneBuffer, PlaneLayout, Planes};
use crate::decode::format::KeyFrame;
use crate::decode::frame::{DecodedFrame, DecoderBackend, HeldPlanes, Picture};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// The time of a frame in units of 100 ns, which the transforms want to grow and nothing here reads.
const FRAME_TIME: i64 = 166_667;
/// The pictures a decoder has to have beyond those it predicts from: the one that is drawn, the
/// one that waits to be, and the one that is made.
const HELD: u32 = 4;
/// The end of an H.264 or H.265 access unit, which is the delimiter of the next: a parser that
/// waits for that gives its picture now.
const H264_END: [u8; 6] = [0, 0, 0, 1, 0x09, 0xf0];
const H265_END: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];

type Out = *mut *mut c_void;

fn failed(what: &str) -> impl Fn(Error) -> ClientCoreError + '_ {
    move |err| ClientCoreError::Codec(format!("{what}: {err}"))
}

fn missing(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Unsupported(why.to_string())
}

/// The functions of Media Foundation this calls, valid for the life of the process.
struct MediaFoundation {
    enumerate: unsafe extern "system" fn(
        GUID,
        u32,
        *const MFT_REGISTER_TYPE_INFO,
        *const MFT_REGISTER_TYPE_INFO,
        *mut *mut Option<IMFActivate>,
        *mut u32,
    ) -> HRESULT,
    media_type: unsafe extern "system" fn(Out) -> HRESULT,
    sample: unsafe extern "system" fn(Out) -> HRESULT,
    memory: unsafe extern "system" fn(u32, Out) -> HRESULT,
    device_manager: unsafe extern "system" fn(*mut u32, Out) -> HRESULT,
}

/// The object `call` writes.
fn made<T: Interface>(call: impl FnOnce(Out) -> HRESULT) -> windows::core::Result<T> {
    let mut raw = ptr::null_mut();
    call(&raw mut raw).ok()?;
    if raw.is_null() {
        return Err(Error::empty());
    }
    // SAFETY: a call that succeeds hands over one reference to an object of this interface.
    Ok(unsafe { T::from_raw(raw) })
}

impl MediaFoundation {
    /// The system's, started once, and with it the multithreaded apartment its objects live in,
    /// which any thread that entered none is then in.
    fn get() -> Result<&'static Self> {
        static LOADED: OnceLock<std::result::Result<MediaFoundation, String>> = OnceLock::new();
        LOADED.get_or_init(Self::load).as_ref().map_err(missing)
    }

    fn load() -> std::result::Result<Self, String> {
        // SAFETY: a library of the system's, which does nothing as it is loaded.
        let library = unsafe { Library::new("mfplat.dll") }
            .map_err(|err| format!("no Media Foundation here: {err}"))?;
        macro_rules! function {
            ($name:literal) => {
                // SAFETY: the field it is kept in has the signature the system's header declares.
                *unsafe { library.get(concat!($name, "\0").as_bytes()) }
                    .map_err(|err| format!("this Media Foundation has no {}: {err}", $name))?
            };
        }
        let start: unsafe extern "system" fn(u32, u32) -> HRESULT = function!("MFStartup");
        let functions = Self {
            enumerate: function!("MFTEnumEx"),
            media_type: function!("MFCreateMediaType"),
            sample: function!("MFCreateSample"),
            memory: function!("MFCreateMemoryBuffer"),
            device_manager: function!("MFCreateDXGIDeviceManager"),
        };
        // SAFETY: the calls take numbers alone.
        unsafe { CoIncrementMTAUsage().and_then(|_| start(MF_VERSION, MFSTARTUP_LITE).ok()) }
            .map_err(|err| format!("Media Foundation does not start: {err}"))?;
        std::mem::forget(library);
        Ok(functions)
    }

    /// The decoders of a codec, the system's first choice first.
    fn decoders(&self, subtype: GUID) -> windows::core::Result<Vec<IMFActivate>> {
        let coded = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let (mut list, mut count) = (ptr::null_mut(), 0);
        // SAFETY: the call reads what it is handed and writes the list, whose entries are read once
        // each before its memory goes back.
        unsafe {
            (self.enumerate)(
                MFT_CATEGORY_VIDEO_DECODER,
                flags.0 as u32,
                &raw const coded,
                ptr::null(),
                &raw mut list,
                &raw mut count,
            )
            .ok()?;
            let found = (0..count as usize)
                .filter_map(|index| ptr::read(list.add(index)))
                .collect();
            CoTaskMemFree(Some(list as *const c_void));
            Ok(found)
        }
    }

    /// A sample with one buffer of `bytes`.
    fn sample(&self, bytes: usize) -> windows::core::Result<(IMFSample, IMFMediaBuffer)> {
        let bytes = u32::try_from(bytes).map_err(|_| Error::empty())?;
        // SAFETY: the calls write the objects, and the sample keeps the buffer.
        unsafe {
            let sample: IMFSample = made(|out| (self.sample)(out))?;
            let buffer: IMFMediaBuffer = made(|out| (self.memory)(bytes, out))?;
            sample.AddBuffer(&buffer)?;
            Ok((sample, buffer))
        }
    }
}

/// The graphics card's device that decodes and hands over its pictures. Its immediate context is
/// used by the decoder's thread and by the one that draws, and locks itself between them.
pub struct Card {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

// SAFETY: a Direct3D 11 device and Media Foundation's manager are free-threaded, and the context is
// told to protect itself as the device is made.
unsafe impl Send for Card {}
// SAFETY: as above.
unsafe impl Sync for Card {}

impl Card {
    /// The device, made once; after it is lost, as in an update of its driver, another.
    fn get(foundation: &MediaFoundation) -> Result<Arc<Self>> {
        static CARD: Mutex<Option<Arc<Card>>> = Mutex::new(None);
        let mut kept = CARD.lock();
        if let Some(card) = kept.as_ref()
            // SAFETY: a call without arguments.
            && unsafe { card.device.GetDeviceRemovedReason() }.is_ok()
        {
            return Ok(Arc::clone(card));
        }
        let card = Arc::new(Self::make(foundation).map_err(missing)?);
        *kept = Some(Arc::clone(&card));
        Ok(card)
    }

    fn make(foundation: &MediaFoundation) -> windows::core::Result<Self> {
        let (mut device, mut context, mut token) = (None, None, 0);
        // SAFETY: the calls write what they are handed, and the manager keeps the device.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )?;
            let (device, context): (ID3D11Device, ID3D11DeviceContext) = (
                device.ok_or_else(Error::empty)?,
                context.ok_or_else(Error::empty)?,
            );
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let manager: IMFDXGIDeviceManager =
                made(|out| (foundation.device_manager)(&raw mut token, out))?;
            manager.ResetDevice(&device, token)?;
            Ok(Self {
                device,
                context,
                manager,
            })
        }
    }
}

/// A picture in a texture of the decoder's, which gets it back as this is dropped.
pub struct CardPicture {
    pub card: Arc<Card>,
    pub texture: ID3D11Texture2D,
    /// Which of the texture's layers it is.
    pub layer: u32,
    pub size: (u32, u32),
    pub ten_bit: bool,
    _sample: IMFSample,
}

// SAFETY: the texture and the sample are of free-threaded objects, and nothing writes to them while
// this holds them.
unsafe impl Send for CardPicture {}
// SAFETY: as above.
unsafe impl Sync for CardPicture {}

impl CardPicture {
    /// Copies the picture into memory, for who does not draw with the card.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the driver does not hand it out.
    pub fn read_back(&self) -> Result<Box<dyn HeldPlanes + '_>> {
        let (device, context) = (&self.card.device, &self.card.context);
        let mut shape = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the calls read and write what they are handed, and the copy is of one size with
        // the layer it is of.
        let (copy, mapped) = unsafe {
            self.texture.GetDesc(&raw mut shape);
            shape.ArraySize = 1;
            shape.MipLevels = 1;
            shape.BindFlags = 0;
            shape.MiscFlags = 0;
            shape.Usage = D3D11_USAGE_STAGING;
            shape.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut copy = None;
            device
                .CreateTexture2D(&raw const shape, None, Some(&raw mut copy))
                .map_err(failed("a copy of a picture"))?;
            let copy = copy.ok_or_else(|| missing("no copy of a picture"))?;
            context.CopySubresourceRegion(&copy, 0, 0, 0, 0, &self.texture, self.layer, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .map_err(failed("a picture is not mapped"))?;
            (copy, mapped)
        };
        let stride = mapped.RowPitch as usize;
        let rows = shape.Height as usize;
        // SAFETY: a mapped picture of this layout is its rows of brightness and half as many of
        // color, each of `RowPitch` bytes, until it is unmapped.
        let bytes = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * (rows + rows / 2))
        };
        let copied = copy_paired(bytes, stride, rows, self.size, self.ten_bit);
        // SAFETY: the copy was mapped above, and its bytes are not looked at again.
        unsafe { context.Unmap(&copy, 0) };
        Ok(Box::new(copied?))
    }
}

/// Copies a picture of two planes, the second `rows` rows behind the first.
fn copy_paired(
    bytes: &[u8],
    stride: usize,
    rows: usize,
    (width, height): (u32, u32),
    ten_bit: bool,
) -> Result<PlaneBuffer> {
    let color = bytes.get(stride * rows..).unwrap_or_default();
    PlaneBuffer::copy(&Planes {
        width,
        height,
        layout: PlaneLayout {
            full_color: false,
            interleaved: true,
            depth: if ten_bit {
                Depth::TenHigh
            } else {
                Depth::Eight
            },
        },
        planes: [(bytes, stride), (color, stride), (&[], 0)],
    })
}

/// A codec's transform.
struct Transform {
    foundation: &'static MediaFoundation,
    transform: IMFTransform,
    card: Option<Arc<Card>>,
    key: KeyFrame,
    name: String,
    /// The room its pictures take, where it has none for them itself.
    room: Option<usize>,
    /// The rows of its pictures in memory, more than the stream has, and the bytes from one to the
    /// next where the buffer does not say.
    rows: usize,
    stride: usize,
    frames: i64,
}

// SAFETY: the transforms are of the multithreaded apartment, which every thread here is in, and
// one thread at a time uses this.
unsafe impl Send for Transform {}

/// Opens a decoder for the stream `key` begins, on the graphics card or on the processor.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] where Windows or its card has none for the format.
pub fn open(key: &KeyFrame, on_card: bool) -> Result<Box<dyn VideoDecoder>> {
    if key.format.full_color {
        return Err(missing(format!("Windows does not decode {}", key.format)));
    }
    let subtype = match key.format.codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::H265 => MFVideoFormat_HEVC,
        VideoCodec::Vp8 => MFVideoFormat_VP80,
        VideoCodec::Vp9 => MFVideoFormat_VP90,
        VideoCodec::Av1 => MFVideoFormat_AV1,
        VideoCodec::Jpeg => return Err(missing("stripes are not Windows' to decode")),
    };
    let foundation = MediaFoundation::get()?;
    let card = on_card.then(|| Card::get(foundation)).transpose()?;
    let mut why = missing(format!("this Windows has no decoder for {}", key.format));
    for activate in foundation.decoders(subtype).map_err(missing)? {
        match Transform::open(foundation, &activate, subtype, card.clone(), key) {
            Ok(transform) => return Ok(Box::new(transform)),
            Err(err) => why = missing(err),
        }
    }
    Err(why)
}

impl Transform {
    fn open(
        foundation: &'static MediaFoundation,
        activate: &IMFActivate,
        subtype: GUID,
        card: Option<Arc<Card>>,
        key: &KeyFrame,
    ) -> windows::core::Result<Self> {
        let pair = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
        let mut name = [0; 128];
        // SAFETY: the calls read and write what they are handed, which outlives each of them; the
        // transform keeps the manager and the types.
        unsafe {
            let _ = activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None);
            let name = String::from_utf16_lossy(&name);
            let name = match name.trim_end_matches('\0') {
                "" => "a decoder of Windows'",
                name => name,
            };
            let transform: IMFTransform = activate.ActivateObject()?;
            let attributes = transform.GetAttributes().ok();
            if let Some(attributes) = &attributes {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            }
            if let Some(card) = &card {
                let aware = attributes.and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok());
                if aware.unwrap_or(0) == 0 {
                    let why = "it decodes on the processor alone";
                    return Err(Error::new(E_NOTIMPL, why));
                }
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, card.manager.as_raw() as usize)?;
            }
            let input: IMFMediaType = made(|out| (foundation.media_type)(out))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, pair(key.width, key.height))?;
            input.SetUINT64(&MF_MT_FRAME_RATE, pair(60, 1))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &input, 0)?;
            let mut opened = Self {
                foundation,
                transform,
                card,
                key: *key,
                name: name.to_owned(),
                room: None,
                rows: key.height as usize,
                stride: 0,
                frames: 0,
            };
            if let Ok(pictures) = opened.transform.GetOutputStreamAttributes(0) {
                let _ = pictures.SetUINT32(&MF_SA_MINIMUM_OUTPUT_SAMPLE_COUNT, HELD);
            }
            opened.settle_output()?;
            opened
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(opened)
        }
    }

    /// Picks the pictures' type anew, as the transform asks for once it knows the stream.
    fn settle_output(&mut self) -> windows::core::Result<()> {
        let wanted = if self.key.format.ten_bit {
            MFVideoFormat_P010
        } else {
            MFVideoFormat_NV12
        };
        // SAFETY: the calls read and write what they are handed.
        unsafe {
            for index in 0.. {
                // Past the last type it offers this is an error, which says that ours is not there.
                let offered = self.transform.GetOutputAvailableType(0, index)?;
                if offered.GetGUID(&MF_MT_SUBTYPE)? != wanted {
                    continue;
                }
                self.transform.SetOutputType(0, &offered, 0)?;
                let size = offered.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let depth = if self.key.format.ten_bit { 2 } else { 1 };
                self.rows = (size & 0xffff_ffff) as usize;
                self.stride = offered
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map_or((size >> 32) as usize * depth, |stride| stride as usize);
                break;
            }
            let info = self.transform.GetOutputStreamInfo(0)?;
            let own =
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            self.room = (info.dwFlags & own as u32 == 0).then_some(info.cbSize as usize);
        }
        Ok(())
    }

    fn feed(&mut self, payload: &[u8]) -> windows::core::Result<Option<IMFSample>> {
        let end: &[u8] = match self.key.format.codec {
            VideoCodec::H264 => &H264_END,
            VideoCodec::H265 => &H265_END,
            _ => &[],
        };
        let length = payload.len() + end.len();
        let (sample, buffer) = self.foundation.sample(length)?;
        let mut newest = None;
        // SAFETY: the buffer has the room it was made with, which is filled before it is unlocked.
        unsafe {
            let mut room = ptr::null_mut();
            buffer.Lock(&raw mut room, None, None)?;
            ptr::copy_nonoverlapping(payload.as_ptr(), room, payload.len());
            ptr::copy_nonoverlapping(end.as_ptr(), room.add(payload.len()), end.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length as u32)?;
            sample.SetSampleTime(self.frames * FRAME_TIME)?;
            sample.SetSampleDuration(FRAME_TIME)?;
            self.frames += 1;
            match self.transform.ProcessInput(0, &sample, 0) {
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    newest = self.take()?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                taken => taken?,
            }
        }
        Ok(self.take()?.or(newest))
    }

    /// The newest picture that is ready.
    fn take(&mut self) -> windows::core::Result<Option<IMFSample>> {
        let mut newest = None;
        loop {
            let sample = match self.room {
                Some(bytes) => Some(self.foundation.sample(bytes)?.0),
                None => None,
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            // SAFETY: the call fills the one output it is handed, whose references are then taken
            // out once each.
            let (done, sample) = unsafe {
                let done = self
                    .transform
                    .ProcessOutput(0, &mut output, &raw mut status);
                drop(ManuallyDrop::take(&mut output[0].pEvents));
                (done, ManuallyDrop::take(&mut output[0].pSample))
            };
            match done {
                Ok(()) => newest = sample.or(newest),
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.settle_output()?,
                Err(err) => return Err(err),
            }
        }
    }

    fn picture(&self, sample: IMFSample) -> Result<Picture> {
        let (size, ten_bit) = ((self.key.width, self.key.height), self.key.format.ten_bit);
        let odd = failed("a picture of Windows' decoder");
        // SAFETY: the calls ask the sample for what it holds and keep it while that is looked at.
        unsafe {
            if let Some(card) = &self.card {
                let surface: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)
                    .and_then(|buffer| buffer.cast())
                    .map_err(&odd)?;
                let texture = made(|out| {
                    surface
                        .GetResource(&ID3D11Texture2D::IID, out)
                        .map_or_else(|err| err.code(), |()| HRESULT(0))
                });
                return Ok(Picture::Card(CardPicture {
                    card: Arc::clone(card),
                    texture: texture.map_err(&odd)?,
                    layer: surface.GetSubresourceIndex().map_err(&odd)?,
                    size,
                    ten_bit,
                    _sample: sample,
                }));
            }
            let buffer = sample.ConvertToContiguousBuffer().map_err(&odd)?;
            let copy = |start: *const u8, stride: usize, length: usize| {
                let needed = stride * (self.rows + self.rows / 2);
                let bytes = std::slice::from_raw_parts(start, needed.min(length));
                copy_paired(bytes, stride, self.rows, size, ten_bit)
            };
            let copied = if let Ok(flat) = buffer.cast::<IMF2DBuffer>() {
                let (mut start, mut stride) = (ptr::null_mut(), 0);
                flat.Lock2D(&raw mut start, &raw mut stride).map_err(&odd)?;
                let copied = copy(start, usize::try_from(stride).unwrap_or(0), usize::MAX);
                let _ = flat.Unlock2D();
                copied
            } else {
                let (mut start, mut length) = (ptr::null_mut(), 0);
                buffer
                    .Lock(&raw mut start, None, Some(&raw mut length))
                    .map_err(&odd)?;
                let copied = copy(start, self.stride, length as usize);
                let _ = buffer.Unlock();
                copied
            };
            Ok(Picture::Planes(Box::new(copied?)))
        }
    }
}

impl VideoDecoder for Transform {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        let sample = self
            .feed(&frame.payload)
            .map_err(failed("Windows' decoder"))?;
        let Some(sample) = sample else {
            return Ok(None);
        };
        let size = (self.key.width, self.key.height);
        DecodedFrame::new(size, frame.frame_id, self.backend(), self.picture(sample)?).map(Some)
    }

    fn backend(&self) -> DecoderBackend {
        if self.card.is_some() {
            DecoderBackend::HardwareMediaFoundation
        } else {
            DecoderBackend::MediaFoundation
        }
    }

    fn decoder_label(&self) -> String {
        self.name.clone()
    }

    fn reset(&mut self) {
        // SAFETY: a message without an object.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
    }
}
