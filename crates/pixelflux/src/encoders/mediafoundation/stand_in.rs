/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A transform that behaves as a vendor's encoder does, well or badly, so that what drives one is
//! tested where there is none. Its events, samples, and media types are the system's own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoEncodeQP,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, ICodecAPI_Impl,
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFMediaBuffer, IMFMediaEvent,
    IMFMediaEventGenerator, IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaType,
    IMFSample, IMFShutdown, IMFShutdown_Impl, IMFTransform, IMFTransform_Impl,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_TRANSFORM_ASYNC_UNLOCK, MFSHUTDOWN_COMPLETED, MFSHUTDOWN_STATUS,
    MFT_INPUT_STREAM_INFO, MFT_MESSAGE_TYPE, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_Quality,
};
use windows::Win32::System::Com::IStream;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::{VARENUM, VARIANT, VT_BOOL, VT_UI4, VT_UI8};
use windows::core::{GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

use super::library::Library;
use super::rate::{self, Rate};
use super::session::{Proven, prove};
use super::transform::{Stream, Transform};
use crate::CaptureSettings;
use crate::capturer::fit::Size;
use crate::encoders::codec::{Codec, FRAME_DELTA, FRAME_KEY};
use crate::encoders::driver_library;
use crate::encoders::sps::fixtures::VCE_SPS;

const PPS: &[u8] = &[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80];
const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x21];
const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x02];

/// The kind of number the properties take, and nothing else passes for.
const KINDS: [(GUID, VARENUM); 7] = [
    (CODECAPI_AVLowLatencyMode, VT_BOOL),
    (CODECAPI_AVEncVideoEncodeQP, VT_UI8),
    (CODECAPI_AVEncCommonRateControlMode, VT_UI4),
    (CODECAPI_AVEncCommonMeanBitRate, VT_UI4),
    (CODECAPI_AVEncCommonBufferSize, VT_UI4),
    (CODECAPI_AVEncMPVGOPSize, VT_UI4),
    (CODECAPI_AVEncVideoForceKeyFrame, VT_UI4),
];

/// How the encoder behaves, which is well where nothing says otherwise.
#[derive(Clone, Copy, Default)]
struct Manner {
    /// It gives a unit only once this many more pictures are in.
    holds: usize,
    /// It takes the request for a key frame and codes none.
    ignores_keys: bool,
    /// It says nothing more once this many pictures are in.
    silent_after: Option<usize>,
    /// It reports an error of its engine's then instead.
    fails: bool,
    /// It has a constant bitrate alone.
    no_quality: bool,
    /// It takes no bitrate as it runs.
    fixed_rate: bool,
    /// It tells its parameter sets in its type and not in its units.
    headerless: bool,
    /// It changes its type before its first unit.
    changes_type: bool,
    /// The caller brings the buffers.
    caller_allocates: bool,
}

/// What it was told, and what it is at.
#[derive(Default)]
struct State {
    properties: HashMap<GUID, u64>,
    output: Option<IMFMediaType>,
    input: Option<IMFMediaType>,
    taken: usize,
    /// The times of the pictures.
    times: Vec<i64>,
    units: Vec<Vec<u8>>,
    given: usize,
    changed: bool,
    started: bool,
    down: bool,
}

#[implement(IMFTransform, IMFMediaEventGenerator, ICodecAPI, IMFShutdown)]
struct StandIn {
    library: &'static Library,
    queue: IMFMediaEventQueue,
    attributes: IMFAttributes,
    manner: Manner,
    state: Arc<Mutex<State>>,
}

impl StandIn {
    fn tell(&self, kind: i32, status: HRESULT) -> Result<()> {
        // SAFETY: the call copies what it is handed.
        unsafe {
            self.queue.QueueEventParamVar(
                kind as u32,
                &GUID::zeroed(),
                status,
                &PROPVARIANT::default(),
            )
        }
    }
}

impl IMFMediaEventGenerator_Impl for StandIn_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.queue.GetEvent(flags.0) }
    }
    fn BeginGetEvent(&self, call: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        unsafe { self.queue.BeginGetEvent(call.as_ref(), state.as_ref()) }
    }
    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.queue.EndGetEvent(result.as_ref()) }
    }
    fn QueueEvent(&self, _: u32, _: *const GUID, _: HRESULT, _: *const PROPVARIANT) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IMFShutdown_Impl for StandIn_Impl {
    fn Shutdown(&self) -> Result<()> {
        self.state.lock().unwrap().down = true;
        unsafe { self.queue.Shutdown() }
    }
    fn GetShutdownStatus(&self) -> Result<MFSHUTDOWN_STATUS> {
        Ok(MFSHUTDOWN_COMPLETED)
    }
}

impl ICodecAPI_Impl for StandIn_Impl {
    fn IsSupported(&self, _: *const GUID) -> Result<()> {
        Ok(())
    }
    fn IsModifiable(&self, _: *const GUID) -> HRESULT {
        if self.manner.fixed_rate {
            S_FALSE
        } else {
            S_OK
        }
    }
    fn SetValue(&self, property: *const GUID, value: *const VARIANT) -> Result<()> {
        let (property, value) = unsafe { (*property, &*value) };
        let mut state = self.state.lock().unwrap();
        let running = state.started;
        let kind = value.vt();
        let expected = KINDS
            .iter()
            .find(|(named, _)| *named == property)
            .map_or(kind, |(_, kind)| *kind);
        // SAFETY: the field its kind names is the one read.
        let number = unsafe {
            let held = &value.Anonymous.Anonymous.Anonymous;
            match kind {
                VT_BOOL => u64::from(held.boolVal.as_bool()),
                VT_UI8 => held.ullVal,
                _ => u64::from(held.ulVal),
            }
        };
        let refused = kind != expected
            || self.manner.no_quality
                && property == CODECAPI_AVEncCommonRateControlMode
                && number == eAVEncCommonRateControlMode_Quality.0 as u64
            || self.manner.fixed_rate && running && property == CODECAPI_AVEncCommonMeanBitRate;
        if refused {
            return Err(E_INVALIDARG.into());
        }
        state.properties.insert(property, number);
        Ok(())
    }
    fn GetParameterRange(
        &self,
        _: *const GUID,
        _: *mut VARIANT,
        _: *mut VARIANT,
        _: *mut VARIANT,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetParameterValues(&self, _: *const GUID, _: *mut *mut VARIANT, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetDefaultValue(&self, _: *const GUID) -> Result<VARIANT> {
        Err(E_NOTIMPL.into())
    }
    fn GetValue(&self, _: *const GUID) -> Result<VARIANT> {
        Err(E_NOTIMPL.into())
    }
    fn RegisterForEvent(&self, _: *const GUID, _: isize) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn UnregisterForEvent(&self, _: *const GUID) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetAllDefaults(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetValueWithNotify(
        &self,
        _: *const GUID,
        _: *const VARIANT,
        _: *mut *mut GUID,
        _: *mut u32,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetAllDefaultsWithNotify(&self, _: *mut *mut GUID, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetAllSettings(&self, _: Ref<IStream>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetAllSettings(&self, _: Ref<IStream>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetAllSettingsWithNotify(
        &self,
        _: Ref<IStream>,
        _: *mut *mut GUID,
        _: *mut u32,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IMFTransform_Impl for StandIn_Impl {
    fn GetAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attributes.clone())
    }
    fn GetOutputStreamInfo(&self, _: u32) -> Result<MFT_OUTPUT_STREAM_INFO> {
        let brings = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        Ok(if self.manner.caller_allocates {
            MFT_OUTPUT_STREAM_INFO {
                cbSize: 4096,
                ..Default::default()
            }
        } else {
            MFT_OUTPUT_STREAM_INFO {
                dwFlags: brings,
                ..Default::default()
            }
        })
    }
    fn SetInputType(&self, _: u32, kind: Ref<IMFMediaType>, _: u32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.output.is_none() {
            return Err(E_UNEXPECTED.into());
        }
        state.input = kind.cloned();
        Ok(())
    }
    fn SetOutputType(&self, _: u32, kind: Ref<IMFMediaType>, _: u32) -> Result<()> {
        if self.manner.headerless {
            let told = [&[0, 0, 0, 1], VCE_SPS, PPS].concat();
            unsafe { kind.ok()?.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &told)? };
        }
        self.state.lock().unwrap().output = kind.cloned();
        Ok(())
    }
    fn GetOutputAvailableType(&self, _: u32, _: u32) -> Result<IMFMediaType> {
        self.GetOutputCurrentType(0)
    }
    fn GetOutputCurrentType(&self, _: u32) -> Result<IMFMediaType> {
        let state = self.state.lock().unwrap();
        state.output.clone().ok_or_else(|| E_UNEXPECTED.into())
    }
    fn ProcessMessage(&self, message: MFT_MESSAGE_TYPE, _: usize) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::MFT_MESSAGE_NOTIFY_START_OF_STREAM;
        if message == MFT_MESSAGE_NOTIFY_START_OF_STREAM {
            // A caller that did not ask for the asynchronous model gets nothing from one.
            if unsafe { self.attributes.GetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK)? } != 1 {
                return Err(E_UNEXPECTED.into());
            }
            self.state.lock().unwrap().started = true;
            // Vendors' encoders ask for as many pictures as they queue.
            for _ in 0..=self.manner.holds {
                self.tell(METransformNeedInput.0, S_OK)?;
            }
        }
        Ok(())
    }
    fn ProcessInput(&self, _: u32, sample: Ref<IMFSample>, _: u32) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let sample = sample.ok()?;
        state.times.push(unsafe { sample.GetSampleTime()? });
        assert!(unsafe { sample.GetSampleDuration()? } > 0);
        let asked = state
            .properties
            .remove(&CODECAPI_AVEncVideoForceKeyFrame)
            .is_some();
        let key = state.taken == 0 || asked && !self.manner.ignores_keys;
        state.taken += 1;
        let unit = match (key, self.manner.headerless) {
            (true, false) => [&[0, 0, 0, 1], VCE_SPS, PPS, IDR].concat(),
            (true, true) => IDR.to_vec(),
            (false, _) => DELTA.to_vec(),
        };
        state.units.push(unit);
        if self
            .manner
            .silent_after
            .is_some_and(|after| state.taken > after)
        {
            return if self.manner.fails {
                self.tell(METransformHaveOutput.0, E_FAIL)
            } else {
                Ok(())
            };
        }
        let ready = state.taken > self.manner.holds;
        drop(state);
        if ready {
            self.tell(METransformHaveOutput.0, S_OK)?;
        }
        self.tell(METransformNeedInput.0, S_OK)
    }
    fn ProcessOutput(
        &self,
        _: u32,
        count: u32,
        out: *mut MFT_OUTPUT_DATA_BUFFER,
        _: *mut u32,
    ) -> Result<()> {
        assert_eq!(count, 1);
        let mut state = self.state.lock().unwrap();
        if self.manner.changes_type && !state.changed {
            state.changed = true;
            drop(state);
            self.tell(METransformHaveOutput.0, S_OK)?;
            return Err(MF_E_TRANSFORM_STREAM_CHANGE.into());
        }
        let unit = state.units[state.given].clone();
        state.given += 1;
        let out = unsafe { &mut *out };
        assert_eq!(out.pSample.is_some(), self.manner.caller_allocates);
        unsafe {
            let buffer = match &*out.pSample {
                Some(sample) => sample.GetBufferByIndex(0)?,
                None => {
                    let sample = self.library.sample()?;
                    let buffer = self.library.memory(unit.len() as u32)?;
                    sample.AddBuffer(&buffer)?;
                    *out.pSample = Some(sample);
                    buffer
                }
            };
            fill(&buffer, &unit)
        }
    }
    fn GetStreamLimits(&self, _: *mut u32, _: *mut u32, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetStreamCount(&self, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetStreamIDs(&self, _: u32, _: *mut u32, _: u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputStreamInfo(&self, _: u32, _: *mut MFT_INPUT_STREAM_INFO) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> {
        Err(E_NOTIMPL.into())
    }
    fn GetOutputStreamAttributes(&self, _: u32) -> Result<IMFAttributes> {
        Err(E_NOTIMPL.into())
    }
    fn DeleteInputStream(&self, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn AddInputStreams(&self, _: u32, _: *const u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputAvailableType(&self, _: u32, _: u32) -> Result<IMFMediaType> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputCurrentType(&self, _: u32) -> Result<IMFMediaType> {
        Err(E_NOTIMPL.into())
    }
    fn GetInputStatus(&self, _: u32) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }
    fn GetOutputStatus(&self) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }
    fn SetOutputBounds(&self, _: i64, _: i64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn ProcessEvent(&self, _: u32, _: Ref<IMFMediaEvent>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

/// Write `bytes` into `buffer`.
fn fill(buffer: &IMFMediaBuffer, bytes: &[u8]) -> Result<()> {
    unsafe {
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)
    }
}

fn settings() -> CaptureSettings {
    CaptureSettings {
        width: 1920,
        height: 1080,
        codec: Codec::H264,
        target_fps: 60.0,
        video_bitrate_kbps: 6_000,
        video_cbr_mode: true,
        ..Default::default()
    }
}

fn stream(quantizer: Option<u64>) -> Stream {
    Stream {
        codec: Codec::H264,
        size: Size {
            width: 1920,
            height: 1080,
        },
        rate: Rate::new(&settings()),
        quantizer,
        bounds: (0, 0),
    }
}

fn picture() -> IMFMediaBuffer {
    let buffer = Library::get().unwrap().memory(16).unwrap();
    fill(&buffer, &[0; 16]).unwrap();
    buffer
}

/// Whether this Windows is without Media Foundation, an edition's or a server's that has not turned
/// the feature on: the server has no such encoder there, and the tests of one nothing to stand on.
fn absent() -> bool {
    driver_library("mfplat.dll")
        .inspect_err(|e| eprintln!("skipped, no Media Foundation here: {e}"))
        .is_err()
}

/// A queue of Media Foundation's, looked up as [`Library`] does: a Windows without it, or a server
/// without the feature, starts the other tests.
fn event_queue() -> IMFMediaEventQueue {
    let library = driver_library("mfplat.dll").unwrap();
    let mut queue = std::ptr::null_mut();
    // SAFETY: the signature is the system header's, and the call writes one reference, taken here.
    unsafe {
        let create: libloading::Symbol<
            unsafe extern "system" fn(*mut *mut std::ffi::c_void) -> HRESULT,
        > = library.get(b"MFCreateEventQueue\0").unwrap();
        create(&mut queue).unwrap();
        IMFMediaEventQueue::from_raw(queue)
    }
}

/// An encoder of that manner and what it is told.
fn encoder(manner: Manner) -> (IMFTransform, Arc<Mutex<State>>) {
    let library = Library::get().unwrap();
    let state = Arc::<Mutex<State>>::default();
    let made = StandIn {
        library,
        queue: event_queue(),
        attributes: library.media_type().unwrap().cast().unwrap(),
        manner,
        state: state.clone(),
    };
    (made.into(), state)
}

/// The session's own way to a proven encoder of that manner.
fn proven(
    manner: Manner,
    stream: &Stream,
) -> (std::result::Result<Proven, String>, Arc<Mutex<State>>) {
    let (made, state) = encoder(manner);
    let library = Library::get().unwrap();
    (prove(library, made, None, stream, &picture()), state)
}

const WAIT: Duration = Duration::from_millis(200);

/// Each picture gives its own unit before the next goes in, a key frame where asked, and the
/// stream was set up for that: at the bitrate, with low latency and no key frame of its own.
#[test]
fn each_picture_gives_its_unit() {
    if absent() {
        return;
    }
    let stream = stream(None);
    for manner in [
        Manner::default(),
        Manner {
            caller_allocates: true,
            ..Default::default()
        },
        Manner {
            changes_type: true,
            ..Default::default()
        },
        Manner {
            headerless: true,
            ..Default::default()
        },
    ] {
        let (proven, state) = proven(manner, &stream);
        let mut proven = proven.unwrap();
        for (count, key) in [(2, true), (3, false), (4, false), (5, true)] {
            let (unit, kind) = proven.code(&picture(), &stream, count, key, WAIT).unwrap();
            assert_eq!(kind, if key { FRAME_KEY } else { FRAME_DELTA });
            assert!(unit.ends_with(if key { IDR } else { DELTA }));
            assert_eq!(key, unit.windows(PPS.len()).any(|w| w == PPS));
        }
        let state = state.lock().unwrap();
        let of = |property| state.properties[&property];
        assert_eq!(
            of(CODECAPI_AVEncCommonRateControlMode),
            eAVEncCommonRateControlMode_CBR.0 as u64
        );
        assert_eq!(of(CODECAPI_AVEncCommonMeanBitRate), 6_000_000);
        assert_eq!(of(CODECAPI_AVLowLatencyMode), 1);
        assert_eq!(of(CODECAPI_AVEncMPVGOPSize), u64::from(u32::MAX));
        assert!(state.times.is_sorted_by(|a, b| a < b), "{:?}", state.times);
        let output = state.output.as_ref().unwrap();
        unsafe {
            assert_eq!(
                output.GetUINT64(&MF_MT_FRAME_SIZE).unwrap(),
                1920 << 32 | 1080
            );
            assert_eq!(output.GetUINT64(&MF_MT_FRAME_RATE).unwrap(), 60 << 32 | 1);
            assert_eq!(output.GetUINT32(&MF_MT_AVG_BITRATE).unwrap(), 6_000_000);
        }
    }
}

/// An encoder that holds a picture back until the next, or that codes no key frame when asked, is
/// refused before a stream depends on it, and one that says nothing at all is not waited for
/// longer than its first picture may take.
#[test]
fn an_encoder_no_live_picture_can_go_through_is_refused() {
    if absent() {
        return;
    }
    let stream = stream(None);
    let begun = Instant::now();
    for (manner, why) in [
        (
            Manner {
                holds: 1,
                ..Default::default()
            },
            "held a picture back",
        ),
        (
            Manner {
                ignores_keys: true,
                ..Default::default()
            },
            "no key frame",
        ),
        (
            Manner {
                silent_after: Some(0),
                fails: true,
                ..Default::default()
            },
            "failed",
        ),
    ] {
        let (proven, state) = proven(manner, &stream);
        let refused = proven.err().unwrap();
        assert!(refused.contains(why), "{refused}");
        assert!(state.lock().unwrap().down, "shut down after {why}");
    }
    assert!(begun.elapsed() < Duration::from_secs(5));
}

/// An encoder that stops answering, or whose engine fails, fails that picture in the time it is
/// given.
#[test]
fn an_encoder_that_stops_fails_its_picture() {
    if absent() {
        return;
    }
    let stream = stream(None);
    for fails in [false, true] {
        let (proven, _) = proven(
            Manner {
                silent_after: Some(3),
                fails,
                ..Default::default()
            },
            &stream,
        );
        let mut proven = proven.unwrap();
        proven.code(&picture(), &stream, 2, false, WAIT).unwrap();
        let begun = Instant::now();
        assert!(proven.code(&picture(), &stream, 3, false, WAIT).is_err());
        assert!(begun.elapsed() < WAIT * 3);
    }
}

/// A constant quality is set as a quantizer for every kind of picture and moves as the stream
/// runs; an encoder without one refuses it.
#[test]
fn a_constant_quality_is_a_quantizer() {
    if absent() {
        return;
    }
    let quantizer = |crf| rate::quantizer(Codec::H264, rate::engine(0x1002), crf);
    let stream = stream(Some(quantizer(25)));
    let (made, state) = proven(Manner::default(), &stream);
    let made = made.unwrap();
    let told = || state.lock().unwrap().properties[&CODECAPI_AVEncVideoEncodeQP];
    assert_eq!(told(), quantizer(25));
    made.transform.set_quantizer(quantizer(18)).unwrap();
    assert_eq!(told(), quantizer(18));
    let (refused, _) = proven(
        Manner {
            no_quality: true,
            ..Default::default()
        },
        &stream,
    );
    assert!(refused.err().unwrap().contains("rate control"));
}

/// A new bitrate reaches a running stream with its buffer, and one that takes none says so.
#[test]
fn a_bitrate_moves_as_the_stream_runs() {
    if absent() {
        return;
    }
    let stream = stream(None);
    let slower = CaptureSettings {
        video_bitrate_kbps: 1_500,
        target_fps: 30.0,
        ..settings()
    };
    let rate = stream.rate.changed(&slower).unwrap();
    let (made, state) = proven(Manner::default(), &stream);
    made.unwrap().transform.set_rate(&rate, false).unwrap();
    let state = state.lock().unwrap();
    // The stream was opened at 60 frames a second: twice the bits for half the pictures.
    assert_eq!(
        state.properties[&CODECAPI_AVEncCommonMeanBitRate],
        3_000_000
    );
    assert_eq!(
        state.properties[&CODECAPI_AVEncCommonBufferSize],
        u64::from(rate.buffer_bytes())
    );
    let (fixed, _) = proven(
        Manner {
            fixed_rate: true,
            ..Default::default()
        },
        &stream,
    );
    assert!(fixed.unwrap().transform.set_rate(&rate, false).is_err());
}

/// An ended stream shuts its encoder down and leaves nothing that refers to it.
#[test]
fn an_ended_stream_lets_go_of_its_encoder() {
    if absent() {
        return;
    }
    let (made, state) = encoder(Manner::default());
    let opened = Transform::open(Library::get().unwrap(), made, None, &stream(None)).unwrap();
    drop(opened);
    let until = Instant::now() + Duration::from_secs(2);
    while Arc::strong_count(&state) > 1 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(Arc::strong_count(&state), 1);
    assert!(state.lock().unwrap().down);
}
