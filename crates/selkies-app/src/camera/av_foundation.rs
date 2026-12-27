/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cameras of macOS and iOS over AVFoundation.
//!
//! A capture session hands each picture to a delegate on a queue of its own, which copies it into a
//! [`Latest`]. The pictures are asked for as BGRA: the system converts from whatever matrix the
//! camera has, which its samples alone do not say.
//!
//! The system asks its user before the first use, and ends a program whose bundle does not say what
//! it wants the camera for (`NSCameraUsageDescription` in its `Info.plist`). So that is looked for
//! before the question is put.
//!
//! An iPhone is held any way round, so there the session is told how the screen is turned, and turns
//! the pictures by itself. The camera that faces its user comes first.

use std::ptr::{self, NonNull};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput,
    AVCaptureOutput, AVCaptureSession, AVCaptureSessionPreset640x480,
    AVCaptureSessionPreset1280x720, AVCaptureSessionPreset1920x1080,
    AVCaptureSessionPreset3840x2160, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaType, AVMediaTypeVideo,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSBundle, NSDictionary, NSNumber, NSString, ns_string};
use selkies_client_core::camera::{Matrix, RawFormat, RawPicture};

use super::latest::{Latest, MOST_BYTES, Taken};
use super::{Camera, CameraError, CameraInfo, Cameras, Mode, RATE, Wish};

/// How long its user may take to answer the system's question.
const ANSWER: Duration = Duration::from_secs(120);

fn failed(why: impl std::fmt::Display) -> CameraError {
    CameraError::Failed(why.to_string())
}

fn video() -> Result<&'static AVMediaType, CameraError> {
    // SAFETY: a constant of the framework.
    unsafe { AVMediaTypeVideo }.ok_or_else(|| failed("no video on this system"))
}

/// Whether the program may use the camera, which the system asks its user where nobody has.
fn allowed() -> Result<(), CameraError> {
    let refused = || {
        let place = if cfg!(target_os = "ios") {
            "it is turned off for Selkies in Settings, Privacy & Security, Camera"
        } else {
            "it is turned off for Selkies in System Settings, Privacy & Security, Camera"
        };
        CameraError::Denied(place.to_owned())
    };
    let video = video()?;
    // SAFETY: the media type is one of the two this takes.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(video) };
    if status == AVAuthorizationStatus::Authorized {
        return Ok(());
    }
    if status != AVAuthorizationStatus::NotDetermined {
        return Err(refused());
    }
    // A program started from a terminal has no bundle, and asks in the terminal's name.
    let bundle = NSBundle::mainBundle();
    let says_why = bundle.objectForInfoDictionaryKey(ns_string!("NSCameraUsageDescription"));
    if bundle.bundleIdentifier().is_some() && says_why.is_none() {
        let why = "this build does not tell the system what it uses the camera for";
        return Err(CameraError::Denied(why.to_owned()));
    }
    let (tx, answer) = mpsc::channel();
    let answered = RcBlock::new(move |granted: Bool| {
        let _ = tx.send(granted.as_bool());
    });
    // SAFETY: as above; the block may be called on any thread, and what it holds may go there.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &answered) };
    match answer.recv_timeout(ANSWER) {
        Ok(true) => Ok(()),
        _ => Err(refused()),
    }
}

define_class!(
    // SAFETY: `NSObject` asks nothing of its subclasses, and this has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "SelkiesCameraTap"]
    #[ivars = Arc<Latest>]
    struct Tap;

    unsafe impl NSObjectProtocol for Tap {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Tap {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn came(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            // SAFETY: the sample is the system's, and valid while this runs.
            if let Some(image) = unsafe { sample.image_buffer() }
                && let Some(picture) = copied(&image, self.ivars().spare())
            {
                self.ivars().put(picture);
            }
        }
    }
);

impl Tap {
    fn new(latest: Arc<Latest>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(latest);
        // SAFETY: `init` of `NSObject`.
        unsafe { msg_send![super(this), init] }
    }
}

/// Copies a picture out of the system's memory into `data`.
fn copied(image: &CVPixelBuffer, mut data: Vec<u8>) -> Option<Taken> {
    // SAFETY: locked before it is read and unlocked after, both to read alone.
    if unsafe { CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) }
        != kCVReturnSuccess
    {
        return None;
    }
    let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
    let stride = CVPixelBufferGetBytesPerRow(image);
    let from = NonNull::new(CVPixelBufferGetBaseAddress(image));
    let len = stride
        .checked_mul(height)
        .filter(|len| (1..=MOST_BYTES).contains(len));
    let taken = from.zip(len).and_then(|(from, len)| {
        data.clear();
        // SAFETY: while it is locked the buffer has its rows there, one `stride` after the other.
        data.extend_from_slice(unsafe {
            std::slice::from_raw_parts(from.as_ptr().cast::<u8>(), len)
        });
        Some(Taken {
            format: RawFormat::Bgra,
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            stride: u32::try_from(stride).ok()?,
            matrix: Matrix::Bt601,
            full_range: true,
            data,
        })
    });
    // SAFETY: locked above.
    unsafe { CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) };
    taken
}

/// The camera that is used where its user picked none.
fn preferred(video: &AVMediaType) -> Option<Retained<AVCaptureDevice>> {
    #[cfg(target_os = "ios")]
    {
        use objc2_av_foundation::{
            AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera,
        };
        // SAFETY: the media type and the kind of camera are constants of the framework.
        let front = unsafe {
            AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(
                AVCaptureDeviceTypeBuiltInWideAngleCamera,
                Some(video),
                AVCaptureDevicePosition::Front,
            )
        };
        if front.is_some() {
            return front;
        }
    }
    // SAFETY: as above.
    unsafe { AVCaptureDevice::defaultDeviceWithMediaType(video) }
}

/// The cameras AVFoundation knows.
pub struct Devices;

impl Cameras for Devices {
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
        let video = video()?;
        // SAFETY: the media type is a constant of the framework.
        let devices = unsafe {
            #[expect(
                deprecated,
                reason = "its successor is told every kind of camera by name"
            )]
            AVCaptureDevice::devicesWithMediaType(video)
        };
        let preferred = preferred(video);
        let known = |device: &AVCaptureDevice| {
            // SAFETY: properties that are read alone.
            let (id, name) = unsafe { (device.uniqueID(), device.localizedName()) };
            CameraInfo {
                id: id.to_string(),
                name: name.to_string(),
            }
        };
        let mut found: Vec<CameraInfo> = preferred.iter().map(|device| known(device)).collect();
        for device in devices.iter() {
            let device = known(&device);
            if !found.contains(&device) {
                found.push(device);
            }
        }
        Ok(found)
    }

    fn open(&self, id: Option<&str>, wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
        allowed()?;
        let device = match id {
            // SAFETY: an id that is none finds nothing.
            Some(id) => unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)) },
            None => preferred(video()?),
        };
        Ok(Box::new(Device::start(
            device.ok_or(CameraError::Missing)?,
            wish,
        )?))
    }
}

/// A camera that streams.
struct Device {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    device: Retained<AVCaptureDevice>,
    latest: Arc<Latest>,
    name: String,
    wish: Wish,
    read: Option<Taken>,
    /// How the session was told that the screen is turned.
    #[cfg(target_os = "ios")]
    held: isize,
    _tap: Retained<Tap>,
}

impl Device {
    fn start(device: Retained<AVCaptureDevice>, wish: Wish) -> Result<Self, CameraError> {
        let latest = Arc::new(Latest::default());
        let tap = Tap::new(Arc::clone(&latest));
        // SAFETY: a session is put together and started on this thread alone, each part is asked
        // for before it is added, and the format is a number under the key that takes one.
        unsafe {
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
                .map_err(|e| failed(e.localizedDescription()))?;
            let session = AVCaptureSession::new();
            if !session.canAddInput(&input) {
                return Err(CameraError::Busy);
            }
            session.addInput(&input);
            // A camera without either size gives the one the session starts from.
            let wanted = match wish.width.max(wish.height) {
                0..=640 => AVCaptureSessionPreset640x480,
                641..=1280 => AVCaptureSessionPreset1280x720,
                1281..=1920 => AVCaptureSessionPreset1920x1080,
                _ => AVCaptureSessionPreset3840x2160,
            };
            let sizes = [wanted, AVCaptureSessionPreset1280x720];
            if let Some(size) = sizes
                .into_iter()
                .find(|size| session.canSetSessionPreset(size))
            {
                session.setSessionPreset(size);
            }
            let output = AVCaptureVideoDataOutput::new();
            // The two frameworks' strings are the same objects.
            let key = &*ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<NSString>();
            let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
            let format: &AnyObject = format.as_ref();
            let settings = NSDictionary::from_slices(&[key], &[format]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let queue = DispatchQueue::new("selkies.camera", None);
            let delegate = ProtocolObject::from_ref(&*tap);
            output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
            if !session.canAddOutput(&output) {
                return Err(failed("its session takes no output"));
            }
            session.addOutput(&output);
            session.startRunning();
            if !session.isRunning() {
                return Err(failed("its session does not start"));
            }
            Ok(Self {
                session,
                output,
                name: device.localizedName().to_string(),
                device,
                wish,
                latest,
                read: None,
                #[cfg(target_os = "ios")]
                held: 0,
                _tap: tap,
            })
        }
    }
}

#[cfg(target_os = "ios")]
impl Device {
    /// Has the pictures stand upright as the phone is held now.
    #[expect(deprecated, reason = "its successor is there from iOS 17 on")]
    fn stand_upright(&mut self) {
        let held = crate::surface::turned();
        if held == self.held || held == 0 {
            return;
        }
        self.held = held;
        // SAFETY: the two orientations have the same numbers, and the connection says that it
        // turns its pictures before it is told how.
        unsafe {
            let Some(video) = AVMediaTypeVideo else {
                return;
            };
            if let Some(connection) = self.output.connectionWithMediaType(video)
                && connection.isVideoOrientationSupported()
            {
                connection
                    .setVideoOrientation(objc2_av_foundation::AVCaptureVideoOrientation(held));
            }
        }
    }
}

impl Camera for Device {
    fn name(&self) -> &str {
        &self.name
    }

    fn mode(&self) -> Mode {
        Mode {
            format: RawFormat::Bgra,
            width: self.wish.width,
            height: self.wish.height,
            rate: RATE,
        }
    }

    fn next(&mut self, wait: Duration) -> Result<Option<RawPicture<'_>>, CameraError> {
        #[cfg(target_os = "ios")]
        self.stand_upright();
        let Some(picture) = self.latest.take(self.read.take(), wait)? else {
            // SAFETY: a property that is read alone.
            if !unsafe { self.device.isConnected() } {
                return Err(CameraError::Gone);
            }
            return Ok(None);
        };
        Ok(Some(self.read.insert(picture).raw()))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: on the thread that started the session; it returns once the camera is closed.
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
    }
}
