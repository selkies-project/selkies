/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One asynchronous encoder transform: a picture goes in when it asks for one, and its unit comes
//! out when it says so.
//!
//! The transform speaks through events, which the system delivers on a thread of its own
//! ([`Listener`]). A caller waits for the one it needs and never longer than it says: a driver that
//! stopped answering costs the session and not the capture.

use std::mem::ManuallyDrop;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{E_NOTIMPL, S_OK};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonAllowFrameDrops, CODECAPI_AVEncCommonBufferSize,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoEncodeQP, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoMaxNumRefFrame, CODECAPI_AVEncVideoMaxQP, CODECAPI_AVEncVideoMinQP,
    CODECAPI_AVLowLatencyMode, CODECAPI_AVScenarioInfo, ICodecAPI, IMFAsyncCallback,
    IMFAsyncCallback_Impl, IMFAsyncResult, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC_UNLOCK, MFMediaType_Video, MFNominalRange_16_235,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, eAVEncAV1VProfile_Main_420_8, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8,
    eAVScenarioInfo_DisplayRemoting,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, IUnknownImpl, Interface, Ref, implement};

use super::library::Library;
use super::rate::Rate;
use crate::capturer::fit::Size;
use crate::encoders::Codec;

/// What a transform is opened for.
#[derive(Clone, Copy)]
pub(super) struct Stream {
    pub codec: Codec,
    pub size: Size,
    pub rate: Rate,
    /// The quantizer of a stream of constant quality (`rate::quantizer`); `None` for one at a
    /// constant rate.
    pub quantizer: Option<u64>,
    /// The quantizers a constant rate keeps between, zero where nothing bounds it.
    pub bounds: (u32, u32),
}

/// The subtype and the profile a stream of `codec` is asked for in; `None` where this interface
/// has no encoder of it.
pub(super) fn coded(codec: Codec) -> Option<(GUID, u32)> {
    Some(match codec {
        Codec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_High.0 as u32),
        Codec::H265 => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
        Codec::Av1 => (MFVideoFormat_AV1, eAVEncAV1VProfile_Main_420_8.0 as u32),
        _ => return None,
    })
}

/// What the transform said and nobody has acted on yet.
#[derive(Default)]
struct Said {
    /// Pictures it asked for.
    wanted: u32,
    /// Units it has ready.
    ready: u32,
    /// Why it says nothing more.
    failed: Option<String>,
}

#[derive(Default)]
struct Mailbox {
    said: Mutex<Said>,
    changed: Condvar,
}

impl Mailbox {
    fn note(&self, note: impl FnOnce(&mut Said)) {
        note(&mut self.said.lock().unwrap());
        self.changed.notify_all();
    }

    /// Take one of what `pick` counts, waiting up to `wait` for it.
    fn take(
        &self,
        wait: Duration,
        what: &str,
        pick: impl Fn(&mut Said) -> &mut u32,
    ) -> Result<(), String> {
        let said = self.said.lock().unwrap();
        let (mut said, _) = self
            .changed
            .wait_timeout_while(said, wait, |said| said.failed.is_none() && *pick(said) == 0)
            .unwrap();
        if let Some(why) = &said.failed {
            return Err(why.clone());
        }
        match pick(&mut said) {
            0 => Err(format!("the encoder {what} for {} ms", wait.as_millis())),
            some => {
                *some -= 1;
                Ok(())
            }
        }
    }
}

/// What the system calls with each event, until the transform is shut down.
#[implement(IMFAsyncCallback)]
struct Listener {
    events: IMFMediaEventGenerator,
    mailbox: Arc<Mailbox>,
}

impl IMFAsyncCallback_Impl for Listener_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
        // SAFETY: the result is of the request made for this event, and the next is asked for once
        // this one is taken.
        let kind = unsafe {
            self.events.EndGetEvent(result.as_ref()).and_then(|event| {
                event.GetStatus()?.ok()?;
                event.GetType()
            })
        };
        let next = kind.and_then(|kind| {
            match kind as i32 {
                kind if kind == METransformNeedInput.0 => {
                    self.mailbox.note(|said| said.wanted += 1)
                }
                kind if kind == METransformHaveOutput.0 => {
                    self.mailbox.note(|said| said.ready += 1);
                }
                _ => {}
            }
            let again: IMFAsyncCallback = self.to_object().into_interface();
            // SAFETY: the generator keeps the callback until the event comes.
            unsafe { self.events.BeginGetEvent(&again, None) }
        });
        if let Err(e) = next {
            self.mailbox
                .note(|said| said.failed = Some(format!("the encoder failed: {e}")));
        }
        Ok(())
    }
}

/// A transform that streams.
pub(super) struct Transform {
    library: &'static Library,
    transform: IMFTransform,
    properties: ICodecAPI,
    mailbox: Arc<Mailbox>,
    /// The bytes of the buffer a unit is written into, where the transform brings none.
    room: Option<u32>,
}

/// An error of the call that does `what`.
fn failed(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("{what}: {e}")
}

/// Two numbers in the one attribute that holds both.
fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// What `sample` holds.
fn bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    // SAFETY: the bytes are read between the lock and its end, and no more than there are.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut length) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let held = if data.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(data, length as usize).to_vec()
        };
        buffer.Unlock()?;
        Ok(held)
    }
}

impl Transform {
    /// Have `transform` stream as `stream` says, reading its pictures through `manager`'s device,
    /// or from memory without one.
    ///
    /// # Errors
    /// The transform refuses something the stream cannot do without. What it is only advised of,
    /// it may refuse.
    pub fn open(
        library: &'static Library,
        transform: IMFTransform,
        manager: Option<&IMFDXGIDeviceManager>,
        stream: &Stream,
    ) -> Result<Self, String> {
        // SAFETY: calls on the transform with values and objects that live past them; the manager
        // is counted by the transform.
        unsafe {
            transform
                .GetAttributes()
                .and_then(|attributes| attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1))
                .map_err(failed("the encoder is not an asynchronous one"))?;
            if let Some(manager) = manager {
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    .map_err(failed("the encoder does not take the capture's device"))?;
            }
        }
        let events: IMFMediaEventGenerator = transform
            .cast()
            .map_err(failed("the encoder has no events"))?;
        let mut opened = Self {
            library,
            properties: transform
                .cast()
                .map_err(failed("the encoder has no properties"))?,
            transform,
            mailbox: Arc::default(),
            room: None,
        };
        opened.configure(stream)?;
        opened
            .set_types(stream)
            .map_err(failed("the encoder refuses the stream"))?;
        opened.read_room()?;
        let listener: IMFAsyncCallback = Listener {
            events: events.clone(),
            mailbox: opened.mailbox.clone(),
        }
        .into();
        // SAFETY: the generator keeps the callback, and the messages carry no pointer.
        unsafe {
            events
                .BeginGetEvent(&listener, None)
                .map_err(failed("the encoder tells no events"))?;
            for message in [
                MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            ] {
                opened
                    .transform
                    .ProcessMessage(message, 0)
                    .map_err(failed("the encoder does not start"))?;
            }
        }
        Ok(opened)
    }

    fn set(&self, property: &GUID, value: impl Into<VARIANT>) -> windows::core::Result<()> {
        // SAFETY: the value is a number, which the call reads.
        unsafe { self.properties.SetValue(property, &value.into()) }
    }

    /// Set what the stream is better with and right without.
    fn advise(&self, name: &str, property: &GUID, value: impl Into<VARIANT>) -> bool {
        let set = self.set(property, value);
        if let Err(e) = &set {
            crate::log::debug!(
                "[pixelflux] The Media Foundation encoder keeps its own {name}: {e}."
            );
        }
        set.is_ok()
    }

    /// The properties, which are read as the types are set.
    fn configure(&self, stream: &Stream) -> Result<(), String> {
        let mode = match stream.quantizer {
            Some(_) => eAVEncCommonRateControlMode_Quality,
            None => eAVEncCommonRateControlMode_CBR,
        };
        self.set(&CODECAPI_AVEncCommonRateControlMode, mode.0 as u32)
            .map_err(failed("the encoder has no such rate control"))?;
        match stream.quantizer {
            Some(quantizer) => self.set_quantizer(quantizer)?,
            None => self.set_rate(&stream.rate, true)?,
        }
        self.advise("latency", &CODECAPI_AVLowLatencyMode, true);
        self.advise(
            "scenario",
            &CODECAPI_AVScenarioInfo,
            eAVScenarioInfo_DisplayRemoting.0 as u32,
        );
        self.advise("B-frames", &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32);
        self.advise("reference frames", &CODECAPI_AVEncVideoMaxNumRefFrame, 1u32);
        self.advise(
            "dropped frames",
            &CODECAPI_AVEncCommonAllowFrameDrops,
            false,
        );
        if stream.codec == Codec::H264 {
            self.advise("entropy coding", &CODECAPI_AVEncH264CABACEnable, true);
        }
        self.advise(
            "key frame interval",
            &CODECAPI_AVEncMPVGOPSize,
            stream.rate.period(),
        );
        let (least, most) = stream.bounds;
        for (name, property, bound) in [
            ("least quantizer", &CODECAPI_AVEncVideoMinQP, least),
            ("greatest quantizer", &CODECAPI_AVEncVideoMaxQP, most),
        ] {
            if bound > 0 && stream.quantizer.is_none() {
                self.advise(name, property, bound);
            }
        }
        Ok(())
    }

    /// Hold the stream to `rate`, `opening` or as it runs. The decoder's buffer follows where the
    /// encoder resizes it then.
    ///
    /// # Errors
    /// The encoder keeps the bitrate it has.
    pub fn set_rate(&self, rate: &Rate, opening: bool) -> Result<(), String> {
        self.set(&CODECAPI_AVEncCommonMeanBitRate, rate.bits())
            .map_err(failed("the encoder refuses the bitrate"))?;
        // SAFETY: the call reads the encoder's state. Its second success code says no.
        if opening
            || unsafe {
                self.properties
                    .IsModifiable(&CODECAPI_AVEncCommonBufferSize)
            } == S_OK
        {
            self.advise(
                "buffer",
                &CODECAPI_AVEncCommonBufferSize,
                rate.buffer_bytes(),
            );
        }
        Ok(())
    }

    /// Code what follows at `quantizer` (`rate::quantizer`).
    ///
    /// # Errors
    /// The encoder keeps the one it has.
    pub fn set_quantizer(&self, quantizer: u64) -> Result<(), String> {
        self.set(&CODECAPI_AVEncVideoEncodeQP, quantizer)
            .map_err(failed("the encoder refuses the quantizer"))
    }

    /// Settle what comes out and then what goes in, the order an encoder takes them in.
    fn set_types(&self, stream: &Stream) -> windows::core::Result<()> {
        let (subtype, profile) = coded(stream.codec).ok_or(E_NOTIMPL)?;
        let of = |subtype: &GUID| -> windows::core::Result<IMFMediaType> {
            let kind = self.library.media_type()?;
            let rate = stream.rate.frames();
            // SAFETY: values written under their keys.
            unsafe {
                kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                kind.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pair(stream.size.width, stream.size.height),
                )?;
                kind.SetUINT64(&MF_MT_FRAME_RATE, pair(rate.num, rate.den))?;
                kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
                kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            }
            Ok(kind)
        };
        let output = of(&subtype)?;
        // SAFETY: as above, and the transform reads the types.
        unsafe {
            output.SetUINT32(&MF_MT_AVG_BITRATE, stream.rate.bits())?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            self.transform.SetOutputType(0, &output, 0)?;
            self.transform.SetInputType(0, &of(&MFVideoFormat_NV12)?, 0)
        }
    }

    /// Learn who brings the buffers the units are written into.
    fn read_room(&mut self) -> Result<(), String> {
        // SAFETY: the call fills the description it returns.
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .map_err(failed("the encoder does not describe its stream"))?;
        let brings = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
        self.room = (info.dwFlags & brings as u32 == 0).then_some(info.cbSize);
        Ok(())
    }

    /// The unit of `picture`, shown at `time` for `duration`, as a key frame where `key`, waiting
    /// up to `wait` for the encoder to take the one and to give the other.
    ///
    /// # Errors
    /// The encoder failed, held the picture back, or gave another's unit; it takes no more then.
    pub fn code(
        &self,
        picture: &IMFMediaBuffer,
        (time, duration): (i64, i64),
        key: bool,
        wait: Duration,
    ) -> Result<Vec<u8>, String> {
        self.mailbox
            .take(wait, "asked for no picture", |said| &mut said.wanted)?;
        if self.mailbox.said.lock().unwrap().ready > 0 {
            return Err("the encoder gave more units than it had pictures".into());
        }
        if key {
            self.set(&CODECAPI_AVEncVideoForceKeyFrame, 1u32)
                .map_err(failed("the encoder codes no key frame when asked"))?;
        }
        let sample = self
            .library
            .sample()
            .map_err(failed("a picture's sample"))?;
        // SAFETY: the sample keeps the picture, and the transform the sample for as long as it
        // reads it.
        unsafe {
            sample
                .AddBuffer(picture)
                .and_then(|()| sample.SetSampleTime(time))
                .and_then(|()| sample.SetSampleDuration(duration))
                .and_then(|()| self.transform.ProcessInput(0, &sample, 0))
        }
        .map_err(failed("the encoder refuses the picture"))?;
        loop {
            self.mailbox
                .take(wait, "held a picture back", |said| &mut said.ready)?;
            if let Some(unit) = self.unit()? {
                return Ok(unit);
            }
        }
    }

    /// The unit the encoder said is ready; `None` where it changed its stream's type first, and
    /// says again when the unit is.
    fn unit(&self) -> Result<Option<Vec<u8>>, String> {
        let ours = self
            .room
            .map(|room| {
                let sample = self.library.sample()?;
                // SAFETY: the sample keeps the buffer.
                unsafe { sample.AddBuffer(&self.library.memory(room)?) }?;
                Ok(sample)
            })
            .transpose()
            .map_err(failed("a unit's sample"))?;
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(ours),
            ..Default::default()
        }];
        let mut status = 0;
        // SAFETY: the call reads and writes the one entry, whose two objects are taken out of it
        // once, whether they are the ones that went in or the encoder's.
        let (given, sample) = unsafe {
            let given = self.transform.ProcessOutput(0, &mut out, &mut status);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            (given, ManuallyDrop::take(&mut out[0].pSample))
        };
        match given {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: the type is the encoder's own.
                unsafe {
                    self.transform
                        .GetOutputAvailableType(0, 0)
                        .and_then(|kind| self.transform.SetOutputType(0, &kind, 0))
                }
                .map_err(failed("the encoder's new type"))?;
                return Ok(None);
            }
            Err(e) => return Err(format!("the encoder gives no unit: {e}")),
        }
        let sample = sample.ok_or("the encoder gave an empty unit")?;
        bytes(&sample)
            .map(Some)
            .map_err(failed("the unit cannot be read"))
    }

    /// The parameter sets the encoder tells beside its stream, where it does.
    pub fn told(&self) -> Option<Vec<u8>> {
        // SAFETY: the blob is written into as many bytes as it says it has.
        unsafe {
            let kind = self.transform.GetOutputCurrentType(0).ok()?;
            let mut told = vec![0; kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? as usize];
            kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut told, None)
                .ok()?;
            Some(told)
        }
    }
}

/// An asynchronous transform ends by being shut down, which also has its events let go of the
/// listener that holds them.
impl Drop for Transform {
    fn drop(&mut self) {
        if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
            // SAFETY: nothing is asked of the transform after.
            let _ = unsafe { shutdown.Shutdown() };
        }
    }
}
