/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The stream: who asked for a sample, and the thread that answers with the server's pictures.
//!
//! A request is answered with the next picture, so the server sets the pace, or after [`TICK`] with
//! the one before, so an application never waits for a page that stalls. Until the server is there,
//! and once it is gone, the picture is black.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use selkies_winsec::pipe::{self, Connection};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Media::KernelStreaming::PINNAME_VIDEO_CAPTURE;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMF2DBuffer2, IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFMediaEvent,
    IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource, IMFMediaStream_Impl,
    IMFMediaStream2, IMFMediaStream2_Impl, IMFMediaType, IMFSample, IMFStreamDescriptor,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEMediaSample, MEStreamStarted, MEStreamStopped,
    MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MF_DEVICESTREAM_FRAMESERVER_SHARED,
    MF_DEVICESTREAM_STREAM_CATEGORY, MF_DEVICESTREAM_STREAM_ID, MF_E_INVALID_STATE_TRANSITION,
    MF_E_INVALIDMEDIATYPE, MF_E_INVALIDREQUEST, MF_E_SHUTDOWN, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FIXED_SIZE_SAMPLES, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_STREAM_STATE, MF_STREAM_STATE_PAUSED, MF_STREAM_STATE_RUNNING,
    MF_STREAM_STATE_STOPPED, MF2DBuffer_LockFlags_Write, MFFrameSourceTypes_Color,
    MFMediaType_Video, MFNominalRange_16_235, MFSampleExtension_Token, MFVideoFormat_NV12,
    MFVideoFormat_YUY2, MFVideoInterlace_Progressive, MFVideoPrimaries_SMPTE170M,
    MFVideoTransferMatrix_BT601,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

use super::media::queue;
use super::{Free, Server, Settings, end, lock};
use crate::library::Library;
use crate::picture::{self, Format, Size};
use crate::wire;

/// The pictures a second the camera is offered with.
const RATE: u32 = 30;
/// The longest a request waits for a new picture.
const TICK: Duration = Duration::from_millis(100);
/// The most requests that may wait. The Frame Server keeps a handful.
const WAITING: usize = 64;

/// The requests taken and not answered yet, each with what its caller wants to find on the sample.
/// Whoever asked counts on one sample for each, so only the end of the stream forgets them.
type Waiting = Arc<Mutex<VecDeque<Option<Free<IUnknown>>>>>;

/// One run of the stream, which answers what waits until it is to stop.
struct Run {
    stop: AtomicBool,
    waiting: Waiting,
}

/// What a stream has until it is shut down.
struct Inner {
    events: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    /// Set as the source starts, and gone with it, so the two do not hold each other for good.
    parent: Option<IMFMediaSource>,
    state: MF_STREAM_STATE,
    format: Format,
    run: Option<Arc<Run>>,
    waiting: Waiting,
}

/// What the stream and its source both reach.
struct Shared {
    /// The source's number, for the trace.
    number: u32,
    settings: Settings,
    /// The requests taken since the source was made.
    asked: AtomicU32,
    /// Whether the trace says that a request was refused.
    refused: AtomicBool,
    inner: Mutex<Option<Free<Inner>>>,
}

impl Shared {
    fn with<T>(&self, what: impl FnOnce(&mut Inner) -> Result<T>) -> Result<T> {
        match &mut *lock(&self.inner) {
            Some(inner) => what(&mut inner.0),
            None => Err(MF_E_SHUTDOWN.into()),
        }
    }

    /// Run the stream, in `format` where one is chosen, and say so where `at` is given.
    fn start(&self, format: Option<Format>, at: Option<&PROPVARIANT>) -> Result<()> {
        self.with(|inner| {
            let format = format.unwrap_or(inner.format);
            let runs = inner.state == MF_STREAM_STATE_RUNNING && inner.format == format;
            if !runs {
                inner.halt();
                // Until there is a thread again
                inner.state = MF_STREAM_STATE_STOPPED;
            }
            // Before the thread, which may have a request from before to answer
            if let Some(at) = at {
                queue(&inner.events, MEStreamStarted.0, at)?;
            }
            if !runs {
                let run = Arc::new(Run {
                    stop: AtomicBool::new(false),
                    waiting: inner.waiting.clone(),
                });
                let pump = Pump {
                    number: self.number,
                    library: Library::get()?,
                    run: run.clone(),
                    events: Free(inner.events.clone()),
                    settings: self.settings.clone(),
                    format,
                };
                thread::Builder::new()
                    .name("selkies-camera".into())
                    .spawn(move || pump.run())
                    .map_err(|_| E_UNEXPECTED)?;
                inner.run = Some(run);
                inner.format = format;
                inner.state = MF_STREAM_STATE_RUNNING;
            }
            Ok(())
        })
    }

    /// Stop the stream, and say so where `at` is given.
    fn stop(&self, at: Option<&PROPVARIANT>) -> Result<()> {
        self.with(|inner| {
            inner.end();
            inner.state = MF_STREAM_STATE_STOPPED;
            match at {
                Some(at) => queue(&inner.events, MEStreamStopped.0, at),
                None => Ok(()),
            }
        })
    }
}

impl Inner {
    /// End the thread, which is gone within a [`TICK`]. No sample of it comes after this: it hands
    /// one over under the same lock, and only while it is to run. What was asked for waits on for
    /// the next run.
    fn halt(&mut self) {
        if let Some(run) = self.run.take() {
            let _waiting = lock(&self.waiting);
            run.stop.store(true, Ordering::Release);
        }
    }

    /// End the thread, and forget what was asked for.
    fn end(&mut self) {
        self.halt();
        lock(&self.waiting).clear();
    }
}

/// The stream as its source holds it.
pub(super) struct StreamParts {
    shared: Arc<Shared>,
    pub descriptor: IMFStreamDescriptor,
    pub attributes: IMFAttributes,
}

impl StreamParts {
    /// The format of `chosen`, which has to be one the stream offers.
    pub fn format_of(&self, chosen: &IMFMediaType) -> Result<Format> {
        let size = self.shared.settings.size;
        // SAFETY: calls on the system's object with constant keys.
        let (subtype, chosen) = unsafe {
            let size = chosen.GetUINT64(&MF_MT_FRAME_SIZE)?;
            (chosen.GetGUID(&MF_MT_SUBTYPE)?, wire::unpack(size))
        };
        Format::ALL
            .into_iter()
            .find(|format| subtype == subtype_of(*format) && chosen == Some(size))
            .ok_or_else(|| MF_E_INVALIDMEDIATYPE.into())
    }

    pub fn belongs_to(&self, source: &IMFMediaSource) {
        let _ = self.shared.with(|inner| {
            inner.parent = Some(source.clone());
            Ok(())
        });
    }

    pub fn start(&self, format: Option<Format>, at: Option<&PROPVARIANT>) -> Result<()> {
        self.shared.start(format, at)
    }

    pub fn stop(&self, at: Option<&PROPVARIANT>) -> Result<()> {
        self.shared.stop(at)
    }

    pub fn shut_down(&self) {
        if let Some(Free(mut inner)) = lock(&self.shared.inner).take() {
            inner.end();
            // SAFETY: a call on the system's queue.
            let _ = unsafe { inner.events.Shutdown() };
        }
    }
}

/// The one stream of the camera.
#[implement(IMFMediaStream2)]
pub(super) struct Stream {
    shared: Arc<Shared>,
}

fn subtype_of(format: Format) -> GUID {
    match format {
        Format::Nv12 => MFVideoFormat_NV12,
        Format::Yuy2 => MFVideoFormat_YUY2,
    }
}

/// `format` at `size` as Media Foundation describes it. The primaries are named beside the matrix:
/// Windows' Camera app takes a picture whose type names none for BT.709, whatever its matrix.
fn media_type(library: &Library, size: Size, format: Format) -> Result<IMFMediaType> {
    let ratio = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
    let bytes = (format.row(size) * format.rows(size)) as u32;
    let kind = library.media_type()?;
    // SAFETY: calls on the system's object with constant keys.
    unsafe {
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, &subtype_of(format))?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, wire::pack(size))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, ratio(RATE, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, ratio(1, 1))?;
        for (key, value) in [
            (&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32),
            (&MF_MT_ALL_SAMPLES_INDEPENDENT, 1),
            (&MF_MT_FIXED_SIZE_SAMPLES, 1),
            (&MF_MT_SAMPLE_SIZE, bytes),
            (&MF_MT_DEFAULT_STRIDE, format.row(size) as u32),
            (&MF_MT_AVG_BITRATE, bytes.saturating_mul(8 * RATE)),
            (&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32),
            (&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32),
            (&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_SMPTE170M.0 as u32),
        ] {
            kind.SetUINT32(key, value)?;
        }
    }
    Ok(kind)
}

impl Stream {
    pub fn new(library: &Library, settings: Settings, number: u32) -> Result<(Self, StreamParts)> {
        let kinds = Format::ALL.map(|format| media_type(library, settings.size, format));
        let kinds = kinds.into_iter().collect::<Result<Vec<_>>>()?;
        let descriptor = library.stream(&kinds)?;
        let attributes = library.attributes()?;
        // SAFETY: calls on the system's objects with constant keys.
        unsafe {
            if let Some(first) = kinds.first() {
                descriptor
                    .GetMediaTypeHandler()?
                    .SetCurrentMediaType(first)?;
            }
            for store in [&attributes, &descriptor.cast()?] {
                store.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
                store.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
                store.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
                store.SetUINT32(
                    &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
                    MFFrameSourceTypes_Color.0 as u32,
                )?;
            }
        }
        let shared = Arc::new(Shared {
            number,
            settings,
            asked: AtomicU32::new(0),
            refused: AtomicBool::new(false),
            inner: Mutex::new(Some(Free(Inner {
                events: library.event_queue()?,
                descriptor: descriptor.clone(),
                parent: None,
                state: MF_STREAM_STATE_STOPPED,
                format: Format::Nv12,
                run: None,
                waiting: Waiting::default(),
            }))),
        });
        let parts = StreamParts {
            shared: shared.clone(),
            descriptor,
            attributes,
        };
        Ok((Stream { shared }, parts))
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        // It may wait for long, so nothing is held meanwhile.
        let events = self.shared.with(|inner| Ok(inner.events.clone()))?;
        // SAFETY: a call on the system's queue.
        unsafe { events.GetEvent(flags.0) }
    }

    fn BeginGetEvent(&self, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        // SAFETY: as above, with the caller's objects.
        self.shared.with(|inner| unsafe {
            inner
                .events
                .BeginGetEvent(callback.as_ref(), state.as_ref())
        })
    }

    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        // SAFETY: as above.
        self.shared
            .with(|inner| unsafe { inner.events.EndGetEvent(result.as_ref()) })
    }

    fn QueueEvent(
        &self,
        met: u32,
        extended: *const GUID,
        status: HRESULT,
        value: *const PROPVARIANT,
    ) -> Result<()> {
        // SAFETY: as above.
        self.shared.with(|inner| unsafe {
            inner
                .events
                .QueueEventParamVar(met, extended, status, value)
        })
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        self.shared
            .with(|inner| inner.parent.clone().ok_or_else(|| E_UNEXPECTED.into()))
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        self.shared.with(|inner| Ok(inner.descriptor.clone()))
    }

    fn RequestSample(&self, token: Ref<IUnknown>) -> Result<()> {
        let shared = &self.shared;
        let taken = shared.with(|inner| {
            if inner.state != MF_STREAM_STATE_RUNNING {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            let mut waiting = lock(&inner.waiting);
            if waiting.len() >= WAITING {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            waiting.push_back(token.as_ref().cloned().map(Free));
            Ok(())
        });
        let number = shared.number;
        if taken.is_ok() {
            if shared.asked.fetch_add(1, Ordering::Relaxed) == 0 {
                trace!("source {number}: the first request for a sample");
            }
        } else if !shared.refused.swap(true, Ordering::Relaxed) {
            trace!("source {number}: a request is refused: {}", end(&taken));
        }
        taken
    }
}

impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, state: MF_STREAM_STATE) -> Result<()> {
        let set = match state {
            MF_STREAM_STATE_RUNNING => self.shared.start(None, None),
            MF_STREAM_STATE_STOPPED => self.shared.stop(None),
            MF_STREAM_STATE_PAUSED => self.shared.with(|inner| {
                if inner.state == MF_STREAM_STATE_STOPPED {
                    return Err(MF_E_INVALID_STATE_TRANSITION.into());
                }
                inner.halt();
                inner.state = MF_STREAM_STATE_PAUSED;
                Ok(())
            }),
            _ => Err(MF_E_INVALID_STATE_TRANSITION.into()),
        };
        let number = self.shared.number;
        trace!(
            "source {number}: SetStreamState({}): {}",
            state.0,
            end(&set)
        );
        set
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        self.shared.with(|inner| Ok(inner.state))
    }
}

/// The thread of one run.
struct Pump {
    number: u32,
    library: &'static Library,
    run: Arc<Run>,
    events: Free<IMFMediaEventQueue>,
    settings: Settings,
    format: Format,
}

impl Pump {
    fn run(self) {
        let size = self.settings.size;
        let black = picture::black(size);
        // The message last read, and the one being read
        let mut shown = vec![0; wire::HEADER + size.bytes()];
        let mut next = shown.clone();
        let mut connection = None;
        let number = self.number;
        let (mut answered, mut pictures, mut failed) = (0u32, false, false);
        trace!(
            "source {number}: runs in {:?}, {} requests wait",
            self.format,
            lock(&self.run.waiting).len()
        );
        while !self.run.stop.load(Ordering::Acquire) {
            let by = Instant::now() + TICK;
            if connection.is_none() {
                connection = self.settings.server.as_ref().and_then(|s| connect(s, by));
                // Nothing of the connection before is shown again
                shown.fill(0);
                if connection.is_some() {
                    trace!("source {number}: connected to the server");
                }
            }
            match &connection {
                Some(server) => match server.read(&mut next, by) {
                    Ok(length) => {
                        let message = next.get(..length).unwrap_or_default();
                        if wire::read(message, size).is_some() {
                            std::mem::swap(&mut shown, &mut next);
                        } else {
                            connection = None;
                            thread::sleep(by.saturating_duration_since(Instant::now()));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(_) => {
                        connection = None;
                        thread::sleep(by.saturating_duration_since(Instant::now()));
                    }
                },
                None => thread::sleep(by.saturating_duration_since(Instant::now())),
            }
            let picture = connection.as_ref().and_then(|_| wire::read(&shown, size));
            if !pictures && picture.is_some() {
                pictures = true;
                trace!("source {number}: the server's first picture");
            }
            if lock(&self.run.waiting).is_empty() {
                continue;
            }
            match self.sample(picture.unwrap_or(&black)) {
                Ok(sample) if self.answer(&sample) => {
                    answered = answered.saturating_add(1);
                    if answered == 1 {
                        trace!("source {number}: the first sample is handed over");
                    }
                }
                Ok(_) => {}
                Err(error) if !failed => {
                    failed = true;
                    trace!("source {number}: no sample: {}", end::<()>(&Err(error)));
                }
                Err(_) => {}
            }
        }
        trace!("source {number}: ran, {answered} samples handed over");
    }

    /// Hand `sample` to who asked first, where the stream has not stopped meanwhile. A request that
    /// fails waits on for the next picture, since nobody would ask again for it. Whether it was
    /// answered.
    fn answer(&self, sample: &IMFSample) -> bool {
        let mut waiting = lock(&self.run.waiting);
        if self.run.stop.load(Ordering::Acquire) {
            return false;
        }
        let answered = waiting
            .front()
            .is_some_and(|token| self.hand_over(sample, token.as_ref()).is_ok());
        if answered {
            waiting.pop_front();
        }
        answered
    }

    fn hand_over(&self, sample: &IMFSample, token: Option<&Free<IUnknown>>) -> Result<()> {
        // SAFETY: calls on the system's objects, which take references of their own.
        unsafe {
            if let Some(Free(token)) = token {
                sample.SetUnknown(&MFSampleExtension_Token, token)?;
            }
            self.events.0.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                HRESULT(0),
                sample,
            )
        }
    }

    fn sample(&self, picture: &[u8]) -> Result<IMFSample> {
        let size = self.settings.size;
        let sample = self.library.sample()?;
        let buffer = self
            .library
            .surface(size.width(), size.height(), self.format.fourcc())?;
        let plane: IMF2DBuffer2 = buffer.cast()?;
        let (mut first, mut start) = (std::ptr::null_mut(), std::ptr::null_mut());
        let (mut pitch, mut length) = (0, 0);
        // SAFETY: between the lock and the unlock the memory is `length` bytes from `start`, and what
        // is left of it from the first row on is this thread's alone.
        unsafe {
            plane.Lock2DSize(
                MF2DBuffer_LockFlags_Write,
                &mut first,
                &mut pitch,
                &mut start,
                &mut length,
            )?;
            let skipped = first.addr().checked_sub(start.addr());
            let room = skipped.and_then(|skipped| (length as usize).checked_sub(skipped));
            let fits = match (room, usize::try_from(pitch)) {
                (Some(room), Ok(pitch)) if !first.is_null() => {
                    let out = std::slice::from_raw_parts_mut(first, room);
                    picture::write(picture, size, self.format, out, pitch)
                }
                _ => false,
            };
            plane.Unlock2D()?;
            if !fits {
                return Err(E_UNEXPECTED.into());
            }
            buffer.SetCurrentLength(plane.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.library.time())?;
            sample.SetSampleDuration(i64::from(10_000_000 / RATE))?;
        }
        Ok(sample)
    }
}

/// The first pipe of `server` that is there, its owner's, and free, told which camera this is.
fn connect(server: &Server, by: Instant) -> Option<Connection> {
    server.pipes.iter().find_map(|path| {
        let pipe = pipe::connect(path, &[&server.owner], Instant::now()).ok()?;
        pipe.write(&server.hello, by).ok()?;
        Some(pipe)
    })
}
