/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cameras of Windows over Media Foundation's source reader.
//!
//! The reader is asked for one of the camera's own layouts, so that nothing is converted on the
//! way. Its reading call waits for as long as no picture comes, so a thread of its own makes it and
//! leaves each picture in a [`Latest`]; shutting the camera's source down closes the camera and ends
//! that thread's call with an error.
//!
//! Windows asks nobody for a desktop program. Its user allows the camera to all of them or none, in
//! the settings, and a program that is not allowed is refused as it opens one.

use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use selkies_client_core::camera::{Matrix, RawFormat, RawPicture};
use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_BUSY, ERROR_SHARING_VIOLATION};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_HW_MFT_FAILED_START_STREAMING,
    MF_E_NO_CAPTURE_DEVICES_AVAILABLE, MF_E_SHUTDOWN, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED,
    MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MFNominalRange_0_255,
    MFVideoFormat_I420, MFVideoFormat_IYUV, MFVideoFormat_MJPG, MFVideoFormat_NV12,
    MFVideoFormat_YUY2, MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, HRESULT, PWSTR};

mod loaded;

use loaded::{Loaded, loaded};

use super::latest::{Latest, MOST_BYTES, Taken};
use super::{Camera, CameraError, CameraInfo, Cameras, Mode, RATE, Wish, best};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// The entries a camera's list of types is read to, since it ends where the camera says.
const TYPES: u32 = 1024;

fn meaning(error: &windows::core::Error) -> CameraError {
    let code = error.code();
    if code == E_ACCESSDENIED {
        let place = "it is turned off for desktop apps in Settings, Privacy & security, Camera";
        CameraError::Denied(place.to_owned())
    } else if [
        MF_E_HW_MFT_FAILED_START_STREAMING,
        MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED,
        HRESULT::from_win32(ERROR_SHARING_VIOLATION.0),
        HRESULT::from_win32(ERROR_BUSY.0),
    ]
    .contains(&code)
    {
        CameraError::Busy
    } else if [MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_E_SHUTDOWN].contains(&code) {
        CameraError::Gone
    } else if code == MF_E_NO_CAPTURE_DEVICES_AVAILABLE {
        CameraError::Missing
    } else {
        CameraError::Failed(error.message())
    }
}

/// COM and Media Foundation for this thread, for as long as this lives.
struct Begun(&'static Loaded);

impl Begun {
    fn new() -> Result<Self, CameraError> {
        let functions = loaded().ok_or_else(|| {
            CameraError::Failed("this Windows has no Media Feature Pack".to_owned())
        })?;
        // SAFETY: each is undone once, by `drop` or where the second fails.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| meaning(&e))?;
            functions.startup().map_err(|e| {
                CoUninitialize();
                meaning(&e)
            })?;
        }
        Ok(Self(functions))
    }
}

impl Drop for Begun {
    fn drop(&mut self) {
        // SAFETY: undoes `new` on the same thread, since this is not `Send` by its use.
        unsafe {
            self.0.shutdown();
            CoUninitialize();
        }
    }
}

/// Says that an interface of Media Foundation's goes to another thread, which they all allow.
struct Free<T>(T);

// SAFETY: the source and its reader are free-threaded, and both threads are in the one apartment
// COM has for such.
unsafe impl<T> Send for Free<T> {}

impl<T> Free<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

fn text(of: &IMFActivate, key: &GUID) -> Option<String> {
    let (mut text, mut len) = (PWSTR::null(), 0);
    // SAFETY: the string is the callee's to allocate and this one's to free.
    unsafe {
        of.GetAllocatedString(key, &mut text, &mut len).ok()?;
        let read = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast_const().cast()));
        read
    }
}

fn name_of(camera: &IMFActivate) -> Option<String> {
    text(camera, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
}

/// The cameras of the system, each to be activated.
fn sources(functions: &Loaded) -> windows::core::Result<Vec<IMFActivate>> {
    let (mut list, mut count) = (ptr::null_mut::<Option<IMFActivate>>(), 0u32);
    // SAFETY: the list is `count` interfaces long, each of which is taken out once, and its memory
    // this one's to free.
    unsafe {
        let attributes = functions.create_attributes(1)?;
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        functions.enum_device_sources(&attributes, &mut list, &mut count)?;
        let found = (0..count as usize).filter_map(|at| ptr::read(list.add(at)));
        let found = found.collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        Ok(found)
    }
}

/// Two numbers in one, as sizes and rates are kept.
fn pair(of: &IMFMediaType, key: &GUID) -> Option<(u32, u32)> {
    // SAFETY: a plain read.
    let both = unsafe { of.GetUINT64(key) }.ok()?;
    Some(((both >> 32) as u32, both as u32))
}

fn mode_of(kind: &IMFMediaType) -> Option<Mode> {
    let (width, height) = pair(kind, &MF_MT_FRAME_SIZE)?;
    let rate = match pair(kind, &MF_MT_FRAME_RATE) {
        Some((frames, seconds)) if frames > 0 && seconds > 0 => frames as f32 / seconds as f32,
        _ => RATE,
    };
    // SAFETY: a plain read.
    let subtype = unsafe { kind.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    let formats = [
        (MFVideoFormat_NV12, RawFormat::Nv12),
        (MFVideoFormat_I420, RawFormat::I420),
        (MFVideoFormat_IYUV, RawFormat::I420),
        (MFVideoFormat_YUY2, RawFormat::Yuyv),
        (MFVideoFormat_MJPG, RawFormat::Mjpeg),
    ];
    let (_, format) = formats.into_iter().find(|(guid, _)| *guid == subtype)?;
    Some(Mode {
        format,
        width,
        height,
        rate,
    })
}

/// The cameras Media Foundation lists.
pub struct Devices;

impl Cameras for Devices {
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
        let begun = Begun::new()?;
        let found = sources(begun.0).map_err(|e| meaning(&e))?;
        let known = |camera: &IMFActivate| {
            let id = text(
                camera,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            )?;
            Some(CameraInfo {
                name: name_of(camera).unwrap_or_else(|| id.clone()),
                id,
            })
        };
        Ok(found.iter().filter_map(known).collect())
    }

    fn open(&self, id: Option<&str>, wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
        let begun = Begun::new()?;
        let link = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
        let mut found = sources(begun.0).map_err(|e| meaning(&e))?;
        found.retain(|camera| id.is_none() || text(camera, link).as_deref() == id);
        let mut why = None;
        for camera in &found {
            match start(begun.0, camera, wish) {
                Ok((source, latest, mode)) => {
                    return Ok(Box::new(Device {
                        source,
                        latest,
                        mode,
                        name: name_of(camera).unwrap_or_else(|| "Camera".to_owned()),
                        read: None,
                        _begun: begun,
                    }));
                }
                Err(e) => why = why.or(Some(e)),
            }
        }
        Err(why.unwrap_or(CameraError::Missing))
    }
}

/// A camera's source, which is shut down where nobody takes it.
struct Source(IMFMediaSource);

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: the source may be shut down from any thread, and more than once.
        let _ = unsafe { self.0.Shutdown() };
    }
}

/// Opens a camera, and has a thread read it.
fn start(
    functions: &Loaded,
    camera: &IMFActivate,
    wish: Wish,
) -> Result<(Source, Arc<Latest>, Mode), CameraError> {
    let failed = |e: windows::core::Error| meaning(&e);
    // SAFETY: interfaces that live as long as they are used here, on a thread that began with them.
    unsafe {
        let source = Source(camera.ActivateObject::<IMFMediaSource>().map_err(failed)?);
        let reader = functions.create_source_reader(&source.0).map_err(failed)?;
        let mut kinds = Vec::new();
        for index in 0..TYPES {
            let Ok(kind) = reader.GetNativeMediaType(VIDEO, index) else {
                break;
            };
            kinds.extend(mode_of(&kind).map(|mode| (kind, mode)));
        }
        let modes: Vec<Mode> = kinds.iter().map(|(_, mode)| *mode).collect();
        let at = best(&modes, wish)
            .ok_or_else(|| CameraError::Failed("it has no picture that is known".to_owned()))?;
        let (kind, mode) = kinds.swap_remove(at);
        let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        reader.SetStreamSelection(all, false).map_err(failed)?;
        reader.SetStreamSelection(VIDEO, true).map_err(failed)?;
        reader
            .SetCurrentMediaType(VIDEO, None, &kind)
            .map_err(failed)?;

        let latest = Arc::new(Latest::default());
        let (moved, into) = (Free((reader, kind)), Arc::clone(&latest));
        std::thread::Builder::new()
            .name("selkies-camera-reader".to_owned())
            .spawn(move || {
                let moved = moved;
                let why = Begun::new().and_then(|_begun| {
                    let (reader, kind) = moved.into_inner();
                    read(&reader, &kind, mode, &into)
                });
                into.end(why.err().unwrap_or(CameraError::Gone));
            })
            .map_err(|e| CameraError::Failed(e.to_string()))?;
        Ok((source, latest, mode))
    }
}

/// Reads the camera into `into` until it ends.
fn read(
    reader: &IMFSourceReader,
    kind: &IMFMediaType,
    mode: Mode,
    into: &Latest,
) -> Result<(), CameraError> {
    // SAFETY: plain reads of attributes that may be missing.
    let number = |key: &GUID| unsafe { kind.GetUINT32(key) }.ok();
    let row = match mode.format {
        RawFormat::Mjpeg => 0,
        RawFormat::Yuyv => mode.width.saturating_mul(2),
        _ => mode.width,
    };
    // A picture whose rows run upwards has a negative stride, which only RGB has.
    let stride = number(&MF_MT_DEFAULT_STRIDE).filter(|stride| (row..=1 << 20).contains(stride));
    let bt709 = number(&MF_MT_YUV_MATRIX) == Some(MFVideoTransferMatrix_BT709.0 as u32);
    let full = number(&MF_MT_VIDEO_NOMINAL_RANGE) == Some(MFNominalRange_0_255.0 as u32);
    loop {
        let (mut flags, mut sample) = (0u32, None::<IMFSample>);
        // SAFETY: the reader is this thread's to read, and both are written before it returns.
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample)) }
            .map_err(|e| meaning(&e))?;
        let over = MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0;
        if flags & over as u32 != 0 {
            return Err(CameraError::Gone);
        }
        let Some(sample) = sample else {
            continue;
        };
        let mut data = into.spare();
        copy(&sample, &mut data).map_err(|e| meaning(&e))?;
        if data.is_empty() {
            continue;
        }
        into.put(Taken {
            format: mode.format,
            width: mode.width,
            height: mode.height,
            stride: stride.unwrap_or(row),
            matrix: if bt709 { Matrix::Bt709 } else { Matrix::Bt601 },
            full_range: full,
            data,
        });
    }
}

/// Copies a sample into `data`, which stays empty for one with more in it than any picture has.
fn copy(sample: &IMFSample, data: &mut Vec<u8>) -> windows::core::Result<()> {
    data.clear();
    let (mut from, mut len) = (ptr::null_mut(), 0u32);
    // SAFETY: the buffer holds `len` bytes there from the lock to the unlock.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        buffer.Lock(&mut from, None, Some(&mut len))?;
        if !from.is_null() && len as usize <= MOST_BYTES {
            data.extend_from_slice(std::slice::from_raw_parts(from, len as usize));
        }
        buffer.Unlock()
    }
}

/// A camera that streams, whose source is shut down before COM is.
struct Device {
    source: Source,
    latest: Arc<Latest>,
    mode: Mode,
    name: String,
    read: Option<Taken>,
    _begun: Begun,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Device").field(&self.source.0).finish()
    }
}

impl Camera for Device {
    fn name(&self) -> &str {
        &self.name
    }

    fn mode(&self) -> Mode {
        self.mode
    }

    fn next(&mut self, wait: Duration) -> Result<Option<RawPicture<'_>>, CameraError> {
        let picture = self.latest.take(self.read.take(), wait)?;
        Ok(picture.map(|picture| self.read.insert(picture).raw()))
    }
}
