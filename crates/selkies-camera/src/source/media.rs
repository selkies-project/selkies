/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The source: the state a camera is in, and the events Media Foundation follows it by.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, ERROR_SET_NOT_FOUND};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFGetService, IMFGetService_Impl,
    IMFMediaEvent, IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource,
    IMFMediaSource_Impl, IMFMediaSourceEx, IMFMediaSourceEx_Impl, IMFMediaStream2,
    IMFPresentationDescriptor, IMFSampleAllocatorControl, IMFSampleAllocatorControl_Impl,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MENewStream, MESourceStarted, MESourceStopped,
    MEUpdatedStream, MF_DEVICEMFT_SENSORPROFILE_COLLECTION, MF_E_INVALID_STATE_TRANSITION,
    MF_E_INVALIDSTREAMNUMBER, MF_E_SHUTDOWN, MF_E_UNSUPPORTED_SERVICE,
    MF_E_UNSUPPORTED_TIME_FORMAT, MFMEDIASOURCE_IS_LIVE, MFSampleAllocatorUsage,
    MFSampleAllocatorUsage_UsesCustomAllocator,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HRESULT, IUnknown, IUnknownImpl, Ref, Result, implement};

use super::stream::{Stream, StreamParts};
use super::{Free, Settings, end, hand, lock};
use crate::library::{self, Library};

/// What a source has until it is shut down.
struct Open {
    events: IMFMediaEventQueue,
    attributes: IMFAttributes,
    presentation: IMFPresentationDescriptor,
    stream: IMFMediaStream2,
    parts: StreamParts,
    started: bool,
    /// Whether the stream was announced since the last stop, so another start names it as known.
    announced: bool,
}

/// The camera as Media Foundation sees it: live, with one stream, and neither pause nor seeking.
#[implement(IMFMediaSourceEx, IMFGetService, IKsControl, IMFSampleAllocatorControl)]
pub struct Source {
    /// Which of this process's sources it is, for the trace.
    number: u32,
    open: Mutex<Option<Free<Open>>>,
}

impl Source {
    /// The source with what the camera's `attributes` say, read into `settings`.
    pub(super) fn new(attributes: &IMFAttributes, settings: Settings) -> Result<Self> {
        static MADE: AtomicU32 = AtomicU32::new(1);
        let number = MADE.fetch_add(1, Ordering::Relaxed);
        let library = Library::get()?;
        let own = library.attributes()?;
        // SAFETY: calls on objects of the system, whose references they take themselves.
        unsafe {
            attributes.CopyAllItems(&own)?;
            // Without it a program that asks for profiles finds none and takes the stream as it is.
            if let Ok(profiles) = library::profiles() {
                own.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &profiles)?;
            }
        }
        let told = match &settings.server {
            Some(_) => "of a server",
            None => "of no server",
        };
        trace!("source {number}: made, {:?}, {told}", settings.size);
        let (stream, parts) = Stream::new(library, settings, number)?;
        let presentation = library.presentation(&parts.descriptor)?;
        // SAFETY: a call with a number; the one stream is there.
        unsafe { presentation.SelectStream(0)? };
        Ok(Source {
            number,
            open: Mutex::new(Some(Free(Open {
                events: library.event_queue()?,
                attributes: own,
                presentation,
                stream: stream.into(),
                parts,
                started: false,
                announced: false,
            }))),
        })
    }

    /// Do `what` with the parts of a source that is not shut down.
    fn with<T>(&self, what: impl FnOnce(&mut Open) -> Result<T>) -> Result<T> {
        match &mut *lock(&self.open) {
            Some(open) => what(&mut open.0),
            None => Err(MF_E_SHUTDOWN.into()),
        }
    }
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
    fn GetEvent(&self, flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        // It may wait for long, so nothing is held meanwhile.
        let events = self.with(|open| Ok(open.events.clone()))?;
        // SAFETY: a call on the system's queue.
        unsafe { events.GetEvent(flags.0) }
    }

    fn BeginGetEvent(&self, callback: Ref<IMFAsyncCallback>, state: Ref<IUnknown>) -> Result<()> {
        // SAFETY: as above, with the caller's objects.
        self.with(|open| unsafe { open.events.BeginGetEvent(callback.as_ref(), state.as_ref()) })
    }

    fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        // SAFETY: as above.
        self.with(|open| unsafe { open.events.EndGetEvent(result.as_ref()) })
    }

    fn QueueEvent(
        &self,
        met: u32,
        extended: *const GUID,
        status: HRESULT,
        value: *const PROPVARIANT,
    ) -> Result<()> {
        // SAFETY: as above.
        self.with(|open| unsafe { open.events.QueueEventParamVar(met, extended, status, value) })
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        self.with(|_| Ok(MFMEDIASOURCE_IS_LIVE.0 as u32))
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        // SAFETY: a call on the system's object.
        self.with(|open| unsafe { open.presentation.Clone() })
    }

    fn Start(
        &self,
        presentation: Ref<IMFPresentationDescriptor>,
        time_format: *const GUID,
        position: *const PROPVARIANT,
    ) -> Result<()> {
        let presentation = presentation.ok()?;
        if position.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: not null, and the caller's to have right.
        if !time_format.is_null() && unsafe { *time_format } != GUID::zeroed() {
            return Err(MF_E_UNSUPPORTED_TIME_FORMAT.into());
        }
        let source: IMFMediaSourceEx = self.to_interface();
        let source = IMFMediaSource::from(source);
        let started = self.with(|open| {
            let (mut selected, mut descriptor) = (false.into(), None);
            // SAFETY: calls on the system's objects, which write what they are handed.
            unsafe {
                if presentation.GetStreamDescriptorCount()? != 1 {
                    return Err(E_INVALIDARG.into());
                }
                presentation.GetStreamDescriptorByIndex(0, &mut selected, &mut descriptor)?;
                let descriptor = descriptor.ok_or(E_INVALIDARG)?;
                if descriptor.GetStreamIdentifier()? != 0 {
                    return Err(MF_E_INVALIDSTREAMNUMBER.into());
                }
                let now = PROPVARIANT::from(Library::get()?.time());
                if selected.as_bool() {
                    let chosen = descriptor.GetMediaTypeHandler()?.GetCurrentMediaType()?;
                    let format = open.parts.format_of(&chosen)?;
                    open.presentation.SelectStream(0)?;
                    let news = if open.announced {
                        MEUpdatedStream
                    } else {
                        MENewStream
                    };
                    open.parts.belongs_to(&source);
                    let ok = HRESULT(0);
                    let none = GUID::zeroed();
                    open.events
                        .QueueEventParamUnk(news.0 as u32, &none, ok, &open.stream)?;
                    open.announced = true;
                    open.parts.start(Some(format), Some(&now))?;
                } else {
                    open.presentation.DeselectStream(0)?;
                    open.parts.stop(None)?;
                    open.announced = false;
                }
                queue(&open.events, MESourceStarted.0, &now)?;
            }
            open.started = true;
            Ok(())
        });
        trace!("source {}: Start: {}", self.number, end(&started));
        started
    }

    fn Stop(&self) -> Result<()> {
        let stopped = self.with(|open| {
            if !std::mem::take(&mut open.started) {
                return Err(MF_E_INVALID_STATE_TRANSITION.into());
            }
            let now = PROPVARIANT::from(Library::get()?.time());
            open.parts.stop(Some(&now))?;
            open.announced = false;
            // SAFETY: a call on the system's object.
            unsafe { open.presentation.DeselectStream(0)? };
            queue(&open.events, MESourceStopped.0, &now)
        });
        trace!("source {}: Stop: {}", self.number, end(&stopped));
        stopped
    }

    fn Pause(&self) -> Result<()> {
        self.with(|_| Err(MF_E_INVALID_STATE_TRANSITION.into()))
    }

    fn Shutdown(&self) -> Result<()> {
        let Some(Free(open)) = lock(&self.open).take() else {
            return Err(MF_E_SHUTDOWN.into());
        };
        open.parts.shut_down();
        // SAFETY: a call on the system's queue.
        let shut = unsafe { open.events.Shutdown() };
        trace!("source {}: Shutdown: {}", self.number, end(&shut));
        shut
    }
}

/// Put the event `met` with `value` into `events`.
pub(super) fn queue(events: &IMFMediaEventQueue, met: i32, value: &PROPVARIANT) -> Result<()> {
    // SAFETY: the call copies what it is handed.
    unsafe { events.QueueEventParamVar(met as u32, &GUID::zeroed(), HRESULT(0), value) }
}

impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        // The store itself and no copy: Windows writes in it, and expects to find that again.
        self.with(|open| Ok(open.attributes.clone()))
    }

    fn GetStreamAttributes(&self, stream: u32) -> Result<IMFAttributes> {
        self.with(|open| match stream {
            0 => Ok(open.parts.attributes.clone()),
            _ => Err(MF_E_INVALIDSTREAMNUMBER.into()),
        })
    }

    fn SetD3DManager(&self, _manager: Ref<IUnknown>) -> Result<()> {
        // The pictures are in memory, and Windows goes on without.
        Err(E_NOTIMPL.into())
    }
}

impl IMFGetService_Impl for Source_Impl {
    fn GetService(&self, _: *const GUID, _: *const GUID, object: *mut *mut c_void) -> Result<()> {
        self.with(|_| Ok(()))?;
        // SAFETY: the caller's pointer, checked for null.
        unsafe { hand(object, std::ptr::null_mut())? };
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

/// The stream takes the memory of its samples from the system itself, so an allocator it is given
/// goes unused.
impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(&self, stream: u32, _allocator: Ref<IUnknown>) -> Result<()> {
        self.with(|_| match stream {
            0 => Ok(()),
            _ => Err(MF_E_INVALIDSTREAMNUMBER.into()),
        })
    }

    fn GetAllocatorUsage(
        &self,
        stream: u32,
        input: *mut u32,
        usage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        self.with(|_| match stream {
            0 => Ok(()),
            _ => Err(MF_E_INVALIDSTREAMNUMBER.into()),
        })?;
        // SAFETY: the caller's pointers, checked for null.
        unsafe {
            hand(input, 0)?;
            hand(usage, MFSampleAllocatorUsage_UsesCustomAllocator)
        }
    }
}

/// The camera has no controls: neither zoom nor exposure, nor any other.
impl IKsControl_Impl for Source_Impl {
    fn KsProperty(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.into())
    }

    fn KsMethod(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.into())
    }

    fn KsEvent(
        &self,
        _: *const KSIDENTIFIER,
        _: u32,
        _: *mut c_void,
        _: u32,
        _: *mut u32,
    ) -> Result<()> {
        Err(ERROR_SET_NOT_FOUND.into())
    }
}
