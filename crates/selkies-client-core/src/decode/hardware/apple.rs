/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The decoders of macOS and iOS, through VideoToolbox.
//!
//! The system decodes on the graphics chip where that takes the format, and on the processor
//! where not, as in a simulator. A frame is decoded before the call that hands it in returns, and
//! pictures come in the order of the stream, so none waits for another. A picture is a surface
//! that the chip and the processor both read where it is.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanTrue,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionCreate,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
    kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
    kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTSessionCopyProperty, VTSessionSetProperty,
    kVTDecompressionPropertyKey_RealTime,
    kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
};
use parking_lot::Mutex;

use super::packed::{self, Packed};
use crate::decode::VideoDecoder;
use crate::decode::color::{Depth, PlaneLayout, Planes};
use crate::decode::format::KeyFrame;
use crate::decode::frame::{DecodedFrame, DecoderBackend, HeldPlanes, Picture};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// `kVTInvalidSessionErr`: the system took the decoder, as from a program in the background.
const TAKEN: i32 = -12903;
/// `kVTVideoDecoderMalfunctionErr`, which also comes as a program goes to the background.
const MALFUNCTION: i32 = -12911;

fn unsupported(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Unsupported(why.to_string())
}

/// Turns the system's answer into a result.
fn checked(what: &str, answer: i32) -> Result<()> {
    if answer == 0 {
        Ok(())
    } else {
        Err(ClientCoreError::Codec(format!(
            "VideoToolbox: {what}: error {answer}"
        )))
    }
}

/// The object a call wrote, whose one reference is now ours.
fn made<T: objc2_core_foundation::Type>(
    what: &str,
    answer: i32,
    object: *mut T,
) -> Result<CFRetained<T>> {
    checked(what, answer)?;
    let object = NonNull::new(object).ok_or_else(|| unsupported(format!("no {what}")))?;
    // SAFETY: a call that creates hands over one reference to what it wrote.
    Ok(unsafe { CFRetained::from_raw(object) })
}

/// The four letters of a codec, and the name of the record that describes a stream of it.
fn letters(codec: VideoCodec) -> Option<(u32, &'static str)> {
    match codec {
        VideoCodec::Vp9 => Some((u32::from_be_bytes(*b"vp09"), "vpcC")),
        VideoCodec::Av1 => Some((u32::from_be_bytes(*b"av01"), "av1C")),
        _ => None,
    }
}

/// The description of a stream, from its parameter sets or its record.
fn describe(key: &KeyFrame, head: &[Vec<u8>]) -> Result<CFRetained<CMFormatDescription>> {
    let mut described: *const CMFormatDescription = ptr::null();
    let out = NonNull::from(&mut described);
    let what = "the stream's description";
    if let Some((codec, record)) = letters(key.format.codec) {
        let data = head.first().ok_or_else(|| unsupported("no record of it"))?;
        let atoms = CFDictionary::from_slices(
            &[&*CFString::from_str(record)],
            &[&*CFData::from_bytes(data)],
        );
        // SAFETY: the name is a constant of the system's.
        let name = unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms };
        let extensions = CFDictionary::from_slices(&[name], &[&*atoms]);
        let side = |n: u32| i32::try_from(n).unwrap_or(0);
        // SAFETY: the call reads what it is handed and writes the description.
        let answer = unsafe {
            let extensions = Some(extensions.as_opaque());
            let (width, height) = (side(key.width), side(key.height));
            CMVideoFormatDescriptionCreate(None, codec, width, height, extensions, out)
        };
        return made(what, answer, described.cast_mut());
    }
    let mut starts: Vec<NonNull<u8>> = head
        .iter()
        .filter_map(|set| NonNull::new(set.as_ptr().cast_mut()))
        .collect();
    let mut sizes: Vec<usize> = head.iter().map(Vec::len).collect();
    let (Some(first), Some(size)) = (starts.first_mut(), sizes.first_mut()) else {
        return Err(unsupported("a stream without parameter sets"));
    };
    let (first, size) = (NonNull::from(first), NonNull::from(size));
    // SAFETY: the lists are as long as they are said to be, and the call writes the description.
    let answer = unsafe {
        if key.format.codec == VideoCodec::H264 {
            let count = head.len();
            CMVideoFormatDescriptionCreateFromH264ParameterSets(None, count, first, size, 4, out)
        } else {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                head.len(),
                first,
                size,
                4,
                None,
                out,
            )
        }
    };
    made(what, answer, described.cast_mut())
}

/// The pixel format the pictures are to have: the stream's own, which nothing is converted for.
const fn wanted(key: &KeyFrame) -> u32 {
    match (
        key.format.full_color,
        key.format.ten_bit,
        key.colors.full_range,
    ) {
        (false, false, false) => kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        (false, false, true) => kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        (false, true, false) => kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        (false, true, true) => kCVPixelFormatType_420YpCbCr10BiPlanarFullRange,
        (true, false, false) => kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange,
        (true, false, true) => kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
        (true, true, false) => kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange,
        (true, true, true) => kCVPixelFormatType_444YpCbCr10BiPlanarFullRange,
    }
}

/// A picture in a surface of the system's, which its pool gets back as this is dropped.
pub struct CardPicture {
    buffer: CFRetained<CVPixelBuffer>,
    size: (u32, u32),
    layout: PlaneLayout,
}

// SAFETY: a pixel buffer is counted with atomic operations and nothing writes to one the decoder
// has given.
unsafe impl Send for CardPicture {}
// SAFETY: as above; the calls that lock it may come from any thread.
unsafe impl Sync for CardPicture {}

impl CardPicture {
    #[must_use]
    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.buffer
    }

    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    #[must_use]
    pub const fn layout(&self) -> PlaneLayout {
        self.layout
    }

    /// The picture's planes where they are, for who does not draw with the graphics chip.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the system does not hand them out.
    pub fn read_back(&self) -> Result<Box<dyn HeldPlanes + '_>> {
        // SAFETY: the buffer is there, and is unlocked as the planes are dropped.
        let answer =
            unsafe { CVPixelBufferLockBaseAddress(&self.buffer, CVPixelBufferLockFlags::ReadOnly) };
        checked("a picture's memory", answer)?;
        let locked = Locked(self);
        locked.planes().check()?;
        Ok(Box::new(locked))
    }
}

/// A picture whose memory is there to be read.
struct Locked<'a>(&'a CardPicture);

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: it was locked as this was made.
        unsafe { CVPixelBufferUnlockBaseAddress(&self.0.buffer, CVPixelBufferLockFlags::ReadOnly) };
    }
}

impl HeldPlanes for Locked<'_> {
    fn planes(&self) -> Planes<'_> {
        let buffer = &*self.0.buffer;
        let mut planes = Planes {
            width: self.0.size.0,
            height: self.0.size.1,
            layout: self.0.layout,
            planes: [(&[], 0); 3],
        };
        let count = CVPixelBufferGetPlaneCount(buffer).min(2);
        for (index, slot) in planes.planes.iter_mut().enumerate().take(count) {
            let start = CVPixelBufferGetBaseAddressOfPlane(buffer, index).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
            let length = stride * CVPixelBufferGetHeightOfPlane(buffer, index);
            if !start.is_null() {
                // SAFETY: a locked plane is its rows of `stride` bytes until it is unlocked.
                let bytes = unsafe { std::slice::from_raw_parts(start, length) };
                *slot = (bytes, stride);
            }
        }
        planes
    }
}

/// What the decoder said of the last frame.
#[derive(Default)]
struct Said {
    status: i32,
    buffer: Option<CFRetained<CVPixelBuffer>>,
}

// SAFETY: as of `CardPicture`.
unsafe impl Send for Said {}

/// The decoder's call with a picture, or with why there is none.
unsafe extern "C-unwind" fn on_picture(
    said: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _info: VTDecodeInfoFlags,
    buffer: *mut CVImageBuffer,
    _shown_at: CMTime,
    _shown_for: CMTime,
) {
    // SAFETY: this is what the session was made with, which outlives it; the picture is there
    // during the call, and is kept by the reference taken here.
    let (said, buffer) = unsafe {
        let buffer = NonNull::new(buffer).map(|buffer| CFRetained::retain(buffer));
        (&*said.cast::<Mutex<Said>>(), buffer)
    };
    *said.lock() = Said { status, buffer };
}

/// A session of the system's decoder for one description of a stream.
struct Session {
    session: CFRetained<VTDecompressionSession>,
    described: CFRetained<CMFormatDescription>,
    head: Vec<Vec<u8>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: after this the session calls back no more.
        unsafe { self.session.invalidate() };
    }
}

/// A stream's decoder.
struct Decoder {
    key: KeyFrame,
    session: Option<Session>,
    on_chip: bool,
    taken: bool,
    /// Boxed, as the sessions have its address; it goes after them.
    said: Box<Mutex<Said>>,
}

// SAFETY: a session may be used from any thread, and one at a time uses this.
unsafe impl Send for Decoder {}

/// Opens the system's decoder for the stream `key` begins.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] for a codec the system has none for; which formats of
/// one it lacks shows with the first frame.
pub(super) fn open(key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
    if matches!(key.format.codec, VideoCodec::Vp8 | VideoCodec::Jpeg) {
        let what = key.format;
        return Err(unsupported(format!("VideoToolbox does not decode {what}")));
    }
    if cfg!(target_os = "macos")
        && let Some((codec, _)) = letters(key.format.codec)
    {
        register(codec);
    }
    Ok(Box::new(Decoder {
        key: *key,
        session: None,
        on_chip: false,
        taken: false,
        said: Box::default(),
    }))
}

/// Has macOS load a decoder that is not there for programs that do not ask. The call is looked up,
/// as older systems lack it.
fn register(codec: u32) {
    let this = libloading::os::unix::Library::this();
    // SAFETY: the call has had this signature since it exists, and takes a number alone.
    unsafe {
        if let Ok(register) = this
            .get::<unsafe extern "C" fn(u32)>(b"VTRegisterSupplementalVideoDecoderIfAvailable\0")
        {
            register(codec);
        }
    }
}

impl Decoder {
    /// Makes the session for the stream `head` describes, unless the one at work takes it.
    fn settle(&mut self, head: Vec<Vec<u8>>) -> Result<()> {
        if self
            .session
            .as_ref()
            .is_some_and(|at_work| at_work.head == head)
        {
            return Ok(());
        }
        let described = describe(&self.key, &head)?;
        if let Some(at_work) = &mut self.session
            // SAFETY: both are there.
            && unsafe { at_work.session.can_accept_format_description(&described) }
        {
            (at_work.described, at_work.head) = (described, head);
            return Ok(());
        }
        self.session = None;
        let format = CFNumber::new_i32(wanted(&self.key).cast_signed());
        let nothing = CFDictionary::<CFString, CFType>::empty();
        // SAFETY: constants of the system's.
        let (names, yes) = unsafe {
            let names = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ];
            (names, kCFBooleanTrue.ok_or_else(|| unsupported("no yes"))?)
        };
        let values: [&CFType; 3] = [&format, &nothing, yes];
        let pictures = CFDictionary::<CFString, CFType>::from_slices(&names, &values);
        let called = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(on_picture),
            decompressionOutputRefCon: (&raw const *self.said).cast_mut().cast(),
        };
        let mut session: *mut VTDecompressionSession = ptr::null_mut();
        // SAFETY: the call reads what it is handed and writes the session, and what it is to call
        // back with outlives it.
        let answer = unsafe {
            VTDecompressionSession::create(
                None,
                &described,
                None,
                Some(pictures.as_opaque()),
                &raw const called,
                NonNull::from(&mut session),
            )
        };
        let what = self.key.format;
        let session = made(&format!("a decoder for {what}"), answer, session)?;
        let mut on_chip: *const CFBoolean = ptr::null();
        // SAFETY: the calls take the session as the object it is, and the second writes a
        // reference of ours, or nothing.
        let on_chip = unsafe {
            VTSessionSetProperty(&session, kVTDecompressionPropertyKey_RealTime, Some(yes));
            VTSessionCopyProperty(
                &session,
                kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                None,
                (&raw mut on_chip).cast(),
            );
            NonNull::new(on_chip.cast_mut()).map(|yes| CFRetained::from_raw(yes))
        };
        self.on_chip = on_chip.is_some_and(|yes| yes.as_bool());
        self.session = Some(Session {
            session,
            described,
            head,
        });
        Ok(())
    }

    /// A frame as the system takes it.
    fn sample(data: &[u8], of: &CMFormatDescription) -> Result<CFRetained<CMSampleBuffer>> {
        let Some(start) = NonNull::new(data.as_ptr().cast_mut()) else {
            return Err(unsupported("an empty frame"));
        };
        let length = data.len();
        let mut block: *mut CMBlockBuffer = ptr::null_mut();
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        // SAFETY: the block is made with room of its own for the frame, which is copied in, and
        // the sample keeps the block and the description.
        unsafe {
            let answer = CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                length,
                None,
                ptr::null(),
                0,
                length,
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = made("room for a frame", answer, block)?;
            let copied = CMBlockBuffer::replace_data_bytes(start.cast(), &block, 0, length);
            checked("a frame's copy", copied)?;
            let answer = CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(of),
                1,
                0,
                ptr::null(),
                1,
                &raw const length,
                NonNull::from(&mut sample),
            );
            made("a frame", answer, sample)
        }
    }

    fn picture(&self, buffer: CFRetained<CVPixelBuffer>) -> Result<CardPicture> {
        let size = (self.key.width, self.key.height);
        let has = (
            CVPixelBufferGetWidth(&buffer) as u32,
            CVPixelBufferGetHeight(&buffer) as u32,
        );
        let format = CVPixelBufferGetPixelFormatType(&buffer);
        if has.0 < size.0 || has.1 < size.1 || format != wanted(&self.key) {
            return Err(unsupported(format!(
                "VideoToolbox gave {}x{} in {format:#x} for {}x{}",
                has.0, has.1, size.0, size.1
            )));
        }
        Ok(CardPicture {
            buffer,
            size,
            layout: PlaneLayout {
                full_color: self.key.format.full_color,
                interleaved: true,
                depth: if self.key.format.ten_bit {
                    Depth::TenHigh
                } else {
                    Depth::Eight
                },
            },
        })
    }
}

impl VideoDecoder for Decoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        let Packed { head, data } = packed::repack(&self.key, frame.is_keyframe, &frame.payload);
        if !head.is_empty() {
            self.settle(head)?;
        }
        let Some(at_work) = &self.session else {
            return Err(unsupported("a frame before its stream's description"));
        };
        if data.is_empty() {
            return Ok(None);
        }
        let sample = Self::sample(&data, &at_work.described)?;
        *self.said.lock() = Said::default();
        // SAFETY: the sample is there as long as the call, which without a flag calls back before
        // it returns.
        let answer = unsafe {
            at_work.session.decode_frame(
                &sample,
                VTDecodeFrameFlags(0),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        let said = std::mem::take(&mut *self.said.lock());
        let answer = if answer == 0 { said.status } else { answer };
        self.taken = matches!(answer, TAKEN | MALFUNCTION);
        checked("a frame of the stream", answer)?;
        let Some(buffer) = said.buffer else {
            return Ok(None);
        };
        let size = (self.key.width, self.key.height);
        let picture = Picture::Card(self.picture(buffer)?);
        DecodedFrame::new(size, frame.frame_id, self.backend(), picture).map(Some)
    }

    fn backend(&self) -> DecoderBackend {
        if self.on_chip {
            DecoderBackend::HardwareVideoToolbox
        } else {
            DecoderBackend::VideoToolbox
        }
    }

    fn decoder_label(&self) -> String {
        "VideoToolbox".to_owned()
    }

    fn was_taken(&self) -> bool {
        self.taken
    }

    fn reset(&mut self) {}
}
