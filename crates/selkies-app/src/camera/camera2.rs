/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cameras of Android over the native side of Camera2.
//!
//! The camera draws into an image reader, whose listener copies each picture into a [`Latest`] and
//! stands it upright. The system asks its user before the first use ([`crate::permission`]), and
//! takes the camera from a program that is put away.

use std::ffi::{CStr, CString, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ndk_sys as sys;
use selkies_client_core::camera::{Matrix, RawFormat, RawPicture};

use super::latest::{Latest, Taken};
use super::upright::{Plane, quarters, upright};
use super::{Camera, CameraError, CameraInfo, Cameras, Mode, Wish, best};
use crate::permission::{Permission, Stand};
use crate::surface;

/// How long its user may take to answer the system's question.
const ANSWER: Duration = Duration::from_secs(120);
/// How often it is looked at which way the phone is held.
const HELD: Duration = Duration::from_millis(500);
/// The pictures the system has in hand at once.
const PICTURES: i32 = 4;

#[link(name = "camera2ndk")]
#[link(name = "mediandk")]
unsafe extern "C" {}

fn failed(why: impl std::fmt::Display) -> CameraError {
    CameraError::Failed(why.to_string())
}

fn refused() -> CameraError {
    CameraError::Denied("it is turned off for Selkies in the system's settings".to_owned())
}

fn camera(status: sys::camera_status_t, what: &str) -> Result<(), CameraError> {
    use sys::camera_status_t as Status;
    match status {
        Status::ACAMERA_OK => Ok(()),
        Status::ACAMERA_ERROR_PERMISSION_DENIED | Status::ACAMERA_ERROR_CAMERA_DISABLED => {
            Err(refused())
        }
        Status::ACAMERA_ERROR_CAMERA_IN_USE | Status::ACAMERA_ERROR_MAX_CAMERA_IN_USE => {
            Err(CameraError::Busy)
        }
        Status::ACAMERA_ERROR_CAMERA_DISCONNECTED => Err(CameraError::Gone),
        status => Err(failed(format_args!("{what} ({})", status.0))),
    }
}

/// What the system made, which its drop gives back.
struct Held<T> {
    at: NonNull<T>,
    free: unsafe fn(NonNull<T>),
}

impl<T> Held<T> {
    fn new(at: *mut T, free: unsafe fn(NonNull<T>), what: &str) -> Result<Self, CameraError> {
        let at = NonNull::new(at).ok_or_else(|| failed(what))?;
        Ok(Self { at, free })
    }

    const fn get(&self) -> *mut T {
        self.at.as_ptr()
    }
}

impl<T> Drop for Held<T> {
    fn drop(&mut self) {
        // SAFETY: made by the system for this alone, and given back once.
        unsafe { (self.free)(self.at) };
    }
}

// SAFETY: the system's own locks guard what these name, and one thread at a time has them.
unsafe impl<T> Send for Held<T> {}

/// Whether the program may use the camera, which the system asks its user where nobody has.
fn allowed() -> Result<(), CameraError> {
    let mut permission = Permission::camera();
    let since = Instant::now();
    loop {
        match permission.look(Instant::now()) {
            Stand::Given => return Ok(()),
            Stand::Asked if since.elapsed() < ANSWER => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Stand::Asked | Stand::Refused => return Err(refused()),
        }
    }
}

/// What a camera says of itself.
struct Known {
    id: CString,
    name: String,
    facing: Facing,
    /// How far its sensor is turned in the case, in degrees.
    turned: u32,
    modes: Vec<Mode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Facing {
    /// To whoever holds the phone, which is what a camera of a call shows first.
    Front,
    Back,
    Plugged,
}

struct Manager(Held<sys::ACameraManager>);

impl Manager {
    fn new() -> Result<Self, CameraError> {
        // SAFETY: takes nothing.
        let manager = unsafe { sys::ACameraManager_create() };
        let free = |at: NonNull<_>| unsafe { sys::ACameraManager_delete(at.as_ptr()) };
        Ok(Self(Held::new(manager, free, "no camera service")?))
    }

    /// The cameras, the front ones first.
    fn cameras(&self) -> Result<Vec<Known>, CameraError> {
        let mut list = ptr::null_mut();
        // SAFETY: the manager is there, and the list is written where it is told.
        let status = unsafe { sys::ACameraManager_getCameraIdList(self.0.get(), &raw mut list) };
        camera(status, "its cameras are not listed")?;
        let free = |at: NonNull<_>| unsafe { sys::ACameraManager_deleteCameraIdList(at.as_ptr()) };
        let list = Held::new(list, free, "its cameras are not listed")?;
        // SAFETY: the list has as many names as it says, each a string that ends, until it is freed.
        let ids: Vec<CString> = unsafe {
            let list = &*list.get();
            let many = usize::try_from(list.numCameras).unwrap_or(0);
            (0..many)
                .map(|nth| CStr::from_ptr(*list.cameraIds.add(nth)).to_owned())
                .collect()
        };
        let mut found: Vec<Known> = ids.into_iter().filter_map(|id| self.known(id)).collect();
        found.sort_by_key(|camera| camera.facing);
        Ok(found)
    }

    fn known(&self, id: CString) -> Option<Known> {
        let mut about = ptr::null_mut();
        // SAFETY: the manager is there, the name ends, and the answer is written where it is told.
        let status = unsafe {
            sys::ACameraManager_getCameraCharacteristics(self.0.get(), id.as_ptr(), &raw mut about)
        };
        camera(status, "nothing is known of it").ok()?;
        let free = |at: NonNull<_>| unsafe { sys::ACameraMetadata_free(at.as_ptr()) };
        let about = Held::new(about, free, "nothing is known of it").ok()?;
        use sys::acamera_metadata_tag as Tag;
        let facing = entry(&about, Tag::ACAMERA_LENS_FACING, |data| unsafe { data.u8_ });
        let facing = match facing.first() {
            Some(0) => Facing::Front,
            Some(1) => Facing::Back,
            _ => Facing::Plugged,
        };
        let turned = entry(&about, Tag::ACAMERA_SENSOR_ORIENTATION, |data| unsafe {
            data.i32_
        });
        let times = entry(
            &about,
            Tag::ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS,
            |data| unsafe { data.i64_ },
        );
        let what = match facing {
            Facing::Front => "Front camera",
            Facing::Back => "Back camera",
            Facing::Plugged => "Camera",
        };
        let name = format!("{what} ({})", id.to_string_lossy());
        Some(Known {
            id,
            name,
            facing,
            turned: turned.first().map_or(0, |by| by.rem_euclid(360) as u32),
            modes: modes(times),
        })
    }
}

/// The sizes in 4:2:0 of a list of formats, widths, heights, and the least nanoseconds a picture takes.
fn modes(times: &[i64]) -> Vec<Mode> {
    let yuv = i64::from(sys::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0);
    let modes = times.as_chunks().0.iter().filter_map(|mode| {
        let &[format, width, height, time] = mode;
        (format == yuv && time > 0).then_some(Mode {
            format: RawFormat::I420,
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            rate: (1e9 / time as f64) as f32,
        })
    });
    modes.collect()
}

/// The values of `tag`, none where the camera does not say; `kind` picks what they are.
fn entry<T>(
    about: &Held<sys::ACameraMetadata>,
    tag: sys::acamera_metadata_tag,
    kind: fn(&sys::ACameraMetadata_const_entry__bindgen_ty_1) -> *const T,
) -> &[T] {
    // SAFETY: all of it may be zero, and it is only read once the system filled it.
    let mut entry: sys::ACameraMetadata_const_entry = unsafe { std::mem::zeroed() };
    // SAFETY: what the camera says is there as long as `about` is, whose borrow the slice has; `kind`
    // is the one the tag is documented to have, of which there are `count`.
    unsafe {
        if sys::ACameraMetadata_getConstEntry(about.get(), tag.0, &raw mut entry)
            != sys::camera_status_t::ACAMERA_OK
        {
            return &[];
        }
        let data = kind(&entry.data);
        if data.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(data, entry.count as usize)
    }
}

/// The cameras Camera2 knows.
pub struct Devices;

impl Cameras for Devices {
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
        let found = Manager::new()?.cameras()?.into_iter();
        Ok(found
            .map(|camera| CameraInfo {
                id: camera.id.to_string_lossy().into_owned(),
                name: camera.name,
            })
            .collect())
    }

    fn open(&self, id: Option<&str>, wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
        allowed()?;
        let manager = Manager::new()?;
        let mut why = CameraError::Missing;
        for known in manager.cameras()? {
            if id.is_some_and(|id| known.id.to_bytes() != id.as_bytes()) {
                continue;
            }
            match Device::start(&manager, &known, wish) {
                Ok(device) => return Ok(Box::new(device)),
                Err(err) if err.is_refusal() => return Err(err),
                Err(err) => why = err,
            }
        }
        Err(why)
    }
}

/// What the system's threads leave pictures in. They may come once more after everything was
/// closed, so a small part of this is never freed.
struct Tap {
    latest: Weak<Latest>,
    /// How many quarters a picture is turned to stand upright.
    quarters: Arc<AtomicU32>,
}

unsafe extern "C" fn came(tap: *mut c_void, reader: *mut sys::AImageReader) {
    // SAFETY: the listener was given a `Tap` that is never freed.
    let tap = unsafe { &*tap.cast::<Tap>() };
    let mut image = ptr::null_mut();
    // SAFETY: the reader is there while its listener is called.
    let status = unsafe { sys::AImageReader_acquireLatestImage(reader, &raw mut image) };
    if status != sys::media_status_t::AMEDIA_OK {
        return;
    }
    let free = |at: NonNull<_>| unsafe { sys::AImage_delete(at.as_ptr()) };
    let Ok(image) = Held::new(image, free, "") else {
        return;
    };
    let Some(latest) = tap.latest.upgrade() else {
        return;
    };
    if let Some(picture) = copied(&image, tap.quarters.load(Ordering::Relaxed), latest.spare()) {
        latest.put(picture);
    }
}

fn copied(image: &Held<sys::AImage>, quarters: u32, data: Vec<u8>) -> Option<Taken> {
    let good = |status| (status == sys::media_status_t::AMEDIA_OK).then_some(());
    let plane = |nth: c_int| {
        let (mut at, mut length, mut row, mut step) = (ptr::null_mut(), 0, 0, 0);
        // SAFETY: the image is there as long as `image` is, whose borrow the slice has, and each
        // answer is written where it is told.
        unsafe {
            good(sys::AImage_getPlaneData(
                image.get(),
                nth,
                &raw mut at,
                &raw mut length,
            ))?;
            good(sys::AImage_getPlaneRowStride(
                image.get(),
                nth,
                &raw mut row,
            ))?;
            good(sys::AImage_getPlanePixelStride(
                image.get(),
                nth,
                &raw mut step,
            ))?;
            let at = NonNull::new(at)?;
            Some(Plane {
                data: std::slice::from_raw_parts(at.as_ptr(), usize::try_from(length).ok()?),
                row: usize::try_from(row).ok()?,
                step: usize::try_from(step).ok()?,
            })
        }
    };
    let (mut width, mut height) = (0, 0);
    // SAFETY: as above.
    unsafe {
        good(sys::AImage_getWidth(image.get(), &raw mut width))?;
        good(sys::AImage_getHeight(image.get(), &raw mut height))?;
    }
    let size = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    let planes = [plane(0)?, plane(1)?, plane(2)?];
    let (data, width, height) = upright(planes, size, quarters, data)?;
    let width = u32::try_from(width).ok()?;
    Some(Taken {
        format: RawFormat::I420,
        width,
        height: u32::try_from(height).ok()?,
        stride: width,
        // As a JPEG's, which is what the system says of this format.
        matrix: Matrix::Bt601,
        full_range: true,
        data,
    })
}

unsafe extern "C" fn gone(tap: *mut c_void, _device: *mut sys::ACameraDevice) {
    // SAFETY: the device was given a `Tap` that is never freed.
    let tap = unsafe { &*tap.cast::<Tap>() };
    if let Some(latest) = tap.latest.upgrade() {
        latest.end(CameraError::Gone);
    }
}

unsafe extern "C" fn broke(tap: *mut c_void, _device: *mut sys::ACameraDevice, error: c_int) {
    // SAFETY: the device was given a `Tap` that is never freed.
    let tap = unsafe { &*tap.cast::<Tap>() };
    if let Some(latest) = tap.latest.upgrade() {
        latest.end(match u32::try_from(error) {
            Ok(sys::ERROR_CAMERA_IN_USE | sys::ERROR_MAX_CAMERAS_IN_USE) => CameraError::Busy,
            Ok(sys::ERROR_CAMERA_DISABLED) => refused(),
            _ => failed(format_args!("the system gave it up ({error})")),
        });
    }
}

unsafe extern "C" fn settled(_: *mut c_void, _: *mut sys::ACameraCaptureSession) {}

/// A camera that streams. What is made of another goes before it.
struct Device {
    _session: Held<sys::ACameraCaptureSession>,
    _request: Held<sys::ACaptureRequest>,
    _target: Held<sys::ACameraOutputTarget>,
    _outputs: Held<sys::ACaptureSessionOutputContainer>,
    _output: Held<sys::ACaptureSessionOutput>,
    _device: Held<sys::ACameraDevice>,
    _reader: Held<sys::AImageReader>,
    latest: Arc<Latest>,
    quarters: Arc<AtomicU32>,
    turned: u32,
    is_front: bool,
    looked: Instant,
    name: String,
    mode: Mode,
    read: Option<Taken>,
}

impl Device {
    fn start(manager: &Manager, known: &Known, wish: Wish) -> Result<Self, CameraError> {
        let mode = best(&known.modes, wish).and_then(|at| known.modes.get(at));
        let mode = *mode.ok_or_else(|| failed("it has no size that can be sent"))?;
        let is_front = known.facing == Facing::Front;
        let held = surface::turned().unwrap_or(0);
        let latest = Arc::new(Latest::default());
        let turn = Arc::new(AtomicU32::new(quarters(known.turned, held, is_front)));
        let tap = Box::into_raw(Box::new(Tap {
            latest: Arc::downgrade(&latest),
            quarters: Arc::clone(&turn),
        }));
        let sizes = (i32::try_from(mode.width), i32::try_from(mode.height));
        let (Ok(width), Ok(height)) = sizes else {
            return Err(failed("it has no size that can be sent"));
        };
        // SAFETY: each part is made by the system where it is told and looked at before it is used,
        // each is given back after what was made of it, and the callbacks have what never goes.
        unsafe {
            let mut reader = ptr::null_mut();
            let format = sys::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0 as i32;
            let _ = sys::AImageReader_new(width, height, format, PICTURES, &raw mut reader);
            let free = |at: NonNull<_>| {
                sys::AImageReader_setImageListener(at.as_ptr(), ptr::null_mut());
                sys::AImageReader_delete(at.as_ptr());
            };
            let reader = Held::new(reader, free, "nothing takes its pictures")?;
            let mut listener = sys::AImageReader_ImageListener {
                context: tap.cast(),
                onImageAvailable: Some(came),
            };
            sys::AImageReader_setImageListener(reader.get(), &raw mut listener);
            let mut window = ptr::null_mut();
            sys::AImageReader_getWindow(reader.get(), &raw mut window);
            if window.is_null() {
                return Err(failed("nothing takes its pictures"));
            }

            let mut callbacks = sys::ACameraDevice_StateCallbacks {
                context: tap.cast(),
                onDisconnected: Some(gone),
                onError: Some(broke),
            };
            let mut device = ptr::null_mut();
            camera(
                sys::ACameraManager_openCamera(
                    manager.0.get(),
                    known.id.as_ptr(),
                    &raw mut callbacks,
                    &raw mut device,
                ),
                "it does not open",
            )?;
            let free = |at: NonNull<_>| {
                sys::ACameraDevice_close(at.as_ptr());
            };
            let device = Held::new(device, free, "it does not open")?;

            let mut output = ptr::null_mut();
            sys::ACaptureSessionOutput_create(window, &raw mut output);
            let free = |at: NonNull<_>| sys::ACaptureSessionOutput_free(at.as_ptr());
            let output = Held::new(output, free, "its session takes no output")?;
            let mut outputs = ptr::null_mut();
            sys::ACaptureSessionOutputContainer_create(&raw mut outputs);
            let free = |at: NonNull<_>| sys::ACaptureSessionOutputContainer_free(at.as_ptr());
            let outputs = Held::new(outputs, free, "its session takes no output")?;
            camera(
                sys::ACaptureSessionOutputContainer_add(outputs.get(), output.get()),
                "its session takes no output",
            )?;

            let mut target = ptr::null_mut();
            sys::ACameraOutputTarget_create(window, &raw mut target);
            let free = |at: NonNull<_>| sys::ACameraOutputTarget_free(at.as_ptr());
            let target = Held::new(target, free, "its session takes no output")?;
            let mut request = ptr::null_mut();
            camera(
                sys::ACameraDevice_createCaptureRequest(
                    device.get(),
                    sys::ACameraDevice_request_template::TEMPLATE_RECORD,
                    &raw mut request,
                ),
                "it takes no request",
            )?;
            let free = |at: NonNull<_>| sys::ACaptureRequest_free(at.as_ptr());
            let request = Held::new(request, free, "it takes no request")?;
            camera(
                sys::ACaptureRequest_addTarget(request.get(), target.get()),
                "it takes no request",
            )?;

            let states = sys::ACameraCaptureSession_stateCallbacks {
                context: ptr::null_mut(),
                onClosed: Some(settled),
                onReady: Some(settled),
                onActive: Some(settled),
            };
            let mut session = ptr::null_mut();
            camera(
                sys::ACameraDevice_createCaptureSession(
                    device.get(),
                    outputs.get(),
                    &raw const states,
                    &raw mut session,
                ),
                "its session does not start",
            )?;
            let free = |at: NonNull<_>| sys::ACameraCaptureSession_close(at.as_ptr());
            let session = Held::new(session, free, "its session does not start")?;
            let mut requests = request.get();
            camera(
                sys::ACameraCaptureSession_setRepeatingRequest(
                    session.get(),
                    ptr::null_mut(),
                    1,
                    &raw mut requests,
                    ptr::null_mut(),
                ),
                "its session does not start",
            )?;
            Ok(Self {
                _session: session,
                _request: request,
                _target: target,
                _outputs: outputs,
                _output: output,
                _device: device,
                _reader: reader,
                latest,
                quarters: turn,
                turned: known.turned,
                is_front,
                looked: Instant::now(),
                name: known.name.clone(),
                mode,
                read: None,
            })
        }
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
        if self.looked.elapsed() >= HELD {
            self.looked = Instant::now();
            if let Some(held) = surface::turned() {
                let turn = quarters(self.turned, held, self.is_front);
                self.quarters.store(turn, Ordering::Relaxed);
            }
        }
        let Some(picture) = self.latest.take(self.read.take(), wait)? else {
            return Ok(None);
        };
        Ok(Some(self.read.insert(picture).raw()))
    }
}
