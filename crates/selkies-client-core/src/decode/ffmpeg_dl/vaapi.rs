/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The decoder of an Intel or AMD graphics card, through VA-API and the system's FFmpeg.
//!
//! VA-API decodes a frame whose headers somebody else has read, which FFmpeg does for every codec.
//! Its decoders are the ones the processor's path uses, handed the card as a device, and what they
//! give is a surface of the card's. OpenGL draws from it by the file descriptors of its memory
//! ([`Surface::layers`]), and [`Surface::read_back`] copies it for the others.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Arc, OnceLock};

use libloading::Library;
use parking_lot::Mutex;

use super::{
    AvCodecContext, AvFramePrefix, FfmpegApi, FfmpegDynamicDecoder, FfmpegLibrary, HeldFrame,
    load_sym,
};
use crate::decode::VideoDecoder;
use crate::decode::color::{Depth, PlaneBuffer, PlaneLayout};
use crate::decode::format::KeyFrame;
use crate::decode::frame::{DecodedFrame, DecoderBackend, HeldPlanes as _, Picture};
use crate::decode::hardware::CardPicture;
use crate::types::{ClientCoreError, Result, VideoCodec};

/// The surfaces a decoder has beyond those it predicts from, for the pictures that are drawn and
/// that wait to be.
pub(super) const EXTRA_SURFACES: &CStr = c"6";
/// `AV_HWFRAME_MAP_READ`
const MAP_READ: c_int = 1;
/// The vendor of NVIDIA's cards, which decode through their own driver.
const NVIDIA: &str = "0x10de";
/// The variable VA-API takes a driver's name from.
const DRIVER_NAMED: &str = "LIBVA_DRIVER_NAME";

/// FFmpeg's functions for a graphics card, which a library built without them lacks.
pub(super) struct CardApi {
    find_type: unsafe extern "C" fn(*const c_char) -> c_int,
    create:
        unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int,
    share: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    release: unsafe extern "C" fn(*mut *mut c_void),
    map: unsafe extern "C" fn(*mut AvFramePrefix, *const AvFramePrefix, c_int) -> c_int,
    transfer: unsafe extern "C" fn(*mut AvFramePrefix, *const AvFramePrefix, c_int) -> c_int,
    find_option: unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const c_char,
        c_int,
        c_int,
    ) -> *const OptionPrefix,
    /// The numbers of the pixel formats `vaapi` and `drm_prime`.
    surface: c_int,
    shared: c_int,
}

/// The start of `AVOption`, the same in libavutil 56 to 60.
#[repr(C)]
pub(super) struct OptionPrefix {
    name: *const c_char,
    help: *const c_char,
    offset: c_int,
}

impl CardApi {
    pub(super) fn load(avutil: &Library) -> Result<Self> {
        // SAFETY: the symbols have had these signatures since libavutil 56, and the library is
        // kept beside them.
        unsafe {
            let number: super::AvGetPixFmtFn = load_sym(avutil, b"av_get_pix_fmt\0")?;
            Ok(Self {
                find_type: load_sym(avutil, b"av_hwdevice_find_type_by_name\0")?,
                create: load_sym(avutil, b"av_hwdevice_ctx_create\0")?,
                share: load_sym(avutil, b"av_buffer_ref\0")?,
                release: load_sym(avutil, b"av_buffer_unref\0")?,
                map: load_sym(avutil, b"av_hwframe_map\0")?,
                transfer: load_sym(avutil, b"av_hwframe_transfer_data\0")?,
                find_option: load_sym(avutil, b"av_opt_find\0")?,
                surface: number(c"vaapi".as_ptr()),
                shared: number(c"drm_prime".as_ptr()),
            })
        }
    }
}

fn unsupported(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Unsupported(why.to_string())
}

fn card(api: &FfmpegApi) -> Result<&CardApi> {
    api.card
        .as_ref()
        .ok_or_else(|| unsupported("this FFmpeg has no part for graphics cards"))
}

/// A graphics card as FFmpeg's decoders take it.
pub(super) struct Device {
    api: Arc<FfmpegApi>,
    reference: NonNull<c_void>,
    path: PathBuf,
}

// SAFETY: the device is a counted reference that atomic operations keep, and VA-API locks its
// calls.
unsafe impl Send for Device {}
// SAFETY: as above.
unsafe impl Sync for Device {}

impl Drop for Device {
    fn drop(&mut self) {
        if let Some(card) = &self.api.card {
            let mut reference = self.reference.as_ptr();
            // SAFETY: the reference is this one's own and is let go of once.
            unsafe { (card.release)(&raw mut reference) };
        }
    }
}

/// The cards that can be asked: the one that draws first, and NVIDIA's only for a VA-API driver
/// that was named.
fn nodes(drawn_by: Option<&Path>) -> Vec<PathBuf> {
    let named = std::env::var_os(DRIVER_NAMED).is_some();
    let entries = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten();
    let mut nodes: Vec<PathBuf> = entries
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
        .filter(|entry| {
            let vendor = Path::new("/sys/class/drm")
                .join(entry.file_name())
                .join("device/vendor");
            named || std::fs::read_to_string(vendor).is_ok_and(|vendor| vendor.trim() != NVIDIA)
        })
        .map(|entry| entry.path())
        .collect();
    nodes.sort_by_key(|node| (Some(node.as_path()) != drawn_by, node.clone()));
    nodes
}

/// The cards asked so far, each opened once.
type Asked = Vec<(PathBuf, std::result::Result<Arc<Device>, String>)>;

impl Device {
    /// The first card a driver of VA-API takes.
    fn get(api: &Arc<FfmpegApi>, drawn_by: Option<&Path>) -> Result<Arc<Self>> {
        static ASKED: OnceLock<Mutex<Asked>> = OnceLock::new();
        let mut asked = ASKED.get_or_init(Mutex::default).lock();
        let mut why = "no graphics card for VA-API here".to_owned();
        for node in nodes(drawn_by) {
            let known = asked.iter().position(|(path, _)| *path == node);
            let at = known.unwrap_or_else(|| {
                let opened = Self::open(api, &node).map(Arc::new);
                asked.push((node, opened.map_err(|err| err.to_string())));
                asked.len() - 1
            });
            match &asked[at].1 {
                Ok(device) => return Ok(Arc::clone(device)),
                Err(err) => why.clone_from(err),
            }
        }
        Err(unsupported(why))
    }

    fn open(api: &Arc<FfmpegApi>, node: &Path) -> Result<Self> {
        let functions = card(api)?;
        let path = CString::new(node.to_string_lossy().as_bytes()).map_err(unsupported)?;
        let mut reference = ptr::null_mut();
        // SAFETY: the strings end in NUL, and the call writes the reference.
        let answer = unsafe {
            let kind = (functions.find_type)(c"vaapi".as_ptr());
            if kind == 0 {
                return Err(unsupported("this FFmpeg was built without VA-API"));
            }
            (functions.create)(&raw mut reference, kind, path.as_ptr(), ptr::null_mut(), 0)
        };
        let reference = NonNull::new(reference).filter(|_| answer >= 0);
        Ok(Self {
            api: Arc::clone(api),
            reference: reference.ok_or_else(|| {
                unsupported(format!(
                    "no driver of VA-API for {}: error {answer}",
                    node.display()
                ))
            })?,
            path: node.to_owned(),
        })
    }

    pub(super) fn label(&self) -> String {
        format!("VA-API on {}", self.path.display())
    }

    /// Hands the card to a decoder that is not open yet.
    pub(super) fn give(&self, decoder: NonNull<AvCodecContext>) -> Result<()> {
        let functions = card(&self.api)?;
        // `AVCodecContext::hw_device_ctx` has no fixed place, but it has always stood right before
        // `hwaccel_flags`, whose place FFmpeg tells.
        // SAFETY: the decoder's first field is its class, as this call wants, and it is not open,
        // so nothing uses the field that is written.
        unsafe {
            let decoder = decoder.as_ptr().cast::<c_void>();
            let name = c"hwaccel_flags".as_ptr();
            let flags = (functions.find_option)(decoder, name, ptr::null(), 0, 0);
            let place = flags.as_ref().map_or(0, |option| option.offset as usize);
            let size = size_of::<*mut c_void>();
            if place < 2 * size || !place.is_multiple_of(size) {
                return Err(unsupported(
                    "this FFmpeg does not say where its device goes",
                ));
            }
            let field = decoder.byte_add(place - size).cast::<*mut c_void>();
            if !field.read().is_null() {
                return Err(unsupported("this FFmpeg keeps its device elsewhere"));
            }
            field.write((functions.share)(self.reference.as_ptr()));
        }
        Ok(())
    }
}

/// `AVDRMFrameDescriptor`: the memory of a picture, and where in it the planes are.
#[repr(C)]
struct Shared {
    objects: c_int,
    object: [Object; 4],
    layers: c_int,
    layer: [LayerPlanes; 4],
}

#[repr(C)]
struct Object {
    descriptor: c_int,
    size: usize,
    modifier: u64,
}

#[repr(C)]
struct LayerPlanes {
    format: u32,
    planes: c_int,
    plane: [Place; 4],
}

#[repr(C)]
struct Place {
    object: c_int,
    offset: isize,
    pitch: isize,
}

/// A plane of a picture in the card's memory, as other programs' interfaces take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    /// The format, in the four letters of the Linux graphics drivers. Drivers disagree on which of
    /// the two orders of red and green names a plane of color whose first byte is the first part.
    pub format: u32,
    /// The memory's descriptor, which is the picture's own.
    pub descriptor: i32,
    pub offset: u32,
    pub pitch: u32,
    /// How the memory is laid out, where the driver says.
    pub modifier: Option<u64>,
    pub size: (u32, u32),
}

/// `DRM_FORMAT_MOD_INVALID`
const NOT_SAID: u64 = 0x00ff_ffff_ffff_ffff;

/// A picture in a surface of the decoder's, which gets it back as this is dropped.
pub struct Surface {
    /// The picture's memory, which goes before the surface.
    shared: HeldFrame,
    surface: HeldFrame,
    size: (u32, u32),
    depth: Depth,
    layers: [Layer; 2],
}

impl Surface {
    /// Takes the surface a decoder gave.
    pub(super) fn new(surface: HeldFrame) -> Result<Self> {
        let api = Arc::clone(&surface.api);
        let functions = card(&api)?;
        // SAFETY: the decoder filled the frame.
        let header = unsafe { surface.frame.as_ref() };
        if header.format != functions.surface {
            return Err(unsupported("the card does not decode this format"));
        }
        let size = (header.width as c_uint, header.height as c_uint);
        let mut shared = HeldFrame::empty(&api)?;
        // SAFETY: the frame is empty and told the format it is to be of; the call waits for the
        // picture to be decoded and fills it with the description of its memory.
        let (answer, description) = unsafe {
            shared.frame.as_mut().format = functions.shared;
            let answer = (functions.map)(shared.frame.as_ptr(), surface.frame.as_ptr(), MAP_READ);
            let description = shared.frame.as_ref().data[0].cast::<Shared>();
            (answer, description.as_ref().filter(|_| answer >= 0))
        };
        let description = description.ok_or_else(|| {
            unsupported(format!(
                "VA-API's driver does not share its pictures: error {answer}"
            ))
        })?;
        let (depth, layers) = description.layers(size).ok_or_else(|| {
            unsupported("VA-API's driver shares its pictures in a layout unknown here")
        })?;
        Ok(Self {
            shared,
            surface,
            size,
            depth,
            layers,
        })
    }

    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The brightness and the color, each in memory of its own.
    #[must_use]
    pub const fn layers(&self) -> &[Layer; 2] {
        &self.layers
    }

    #[must_use]
    pub const fn layout(&self) -> PlaneLayout {
        PlaneLayout {
            full_color: false,
            interleaved: true,
            depth: self.depth,
        }
    }

    /// Copies the picture into memory, for who does not draw with the card.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the driver does not hand it out.
    pub fn read_back(&self) -> Result<PlaneBuffer> {
        let api = &self.shared.api;
        let copy = HeldFrame::empty(api)?;
        // SAFETY: the surface is held as long as this is, and the call makes the copy's buffers.
        let answer =
            unsafe { (card(api)?.transfer)(copy.frame.as_ptr(), self.surface.frame.as_ptr(), 0) };
        if answer < 0 {
            return Err(ClientCoreError::Codec(format!(
                "VA-API does not copy its picture: error {answer}"
            )));
        }
        PlaneBuffer::copy(&copy.checked()?.planes())
    }
}

impl Shared {
    /// The two planes of a picture with the color at every second pixel.
    fn layers(&self, (width, height): (u32, u32)) -> Option<(Depth, [Layer; 2])> {
        let layer = |index: usize, size| {
            let layer = self.layer.get(index).filter(|layer| layer.planes == 1)?;
            let place = &layer.plane[0];
            let object = self.object.get(usize::try_from(place.object).ok()?)?;
            Some(Layer {
                format: layer.format,
                descriptor: object.descriptor,
                offset: u32::try_from(place.offset).ok()?,
                pitch: u32::try_from(place.pitch).ok()?,
                modifier: Some(object.modifier).filter(|modifier| *modifier != NOT_SAID),
                size,
            })
        };
        if self.layers != 2 {
            return None;
        }
        let first = layer(0, (width, height))?;
        let second = layer(1, (width.div_ceil(2), height.div_ceil(2)))?;
        let depth = match (&first.format.to_le_bytes(), &second.format.to_le_bytes()) {
            (b"R8  ", b"GR88" | b"RG88") => Depth::Eight,
            (b"R16 ", b"GR32" | b"RG32") => Depth::TenHigh,
            _ => return None,
        };
        Some((depth, [first, second]))
    }
}

/// Opens the card's decoder for the stream `key` begins, on `drawn_by` where it can.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] without FFmpeg or a card with VA-API; what the card
/// does not decode shows with the first frame.
pub(in crate::decode) fn open(
    key: &KeyFrame,
    drawn_by: Option<&Path>,
) -> Result<Box<dyn VideoDecoder>> {
    if key.format.full_color || key.format.codec == VideoCodec::Jpeg {
        return Err(unsupported(format!(
            "{} is not taken from VA-API",
            key.format
        )));
    }
    let library = FfmpegLibrary::load()?;
    let device = Device::get(&library.api, drawn_by)?;
    let decoder = FfmpegDynamicDecoder::on(library, key.format.codec, Some(device))?;
    Ok(Box::new(decoder))
}

/// A surface of the card's as a picture.
pub(super) fn picture(frame: HeldFrame, frame_id: u16) -> Result<DecodedFrame> {
    let surface = Surface::new(frame)?;
    let (size, backend) = (surface.size, DecoderBackend::HardwareVaapi);
    let picture = Picture::Card(CardPicture::Vaapi(surface));
    DecodedFrame::new(size, frame_id, backend, picture)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letters(name: [u8; 4]) -> u32 {
        u32::from_le_bytes(name)
    }

    fn shared(formats: [[u8; 4]; 2]) -> Shared {
        let place = |object, offset| Place {
            object,
            offset,
            pitch: 256,
        };
        let layer = |format, object, offset| LayerPlanes {
            format: letters(format),
            planes: 1,
            plane: [place(object, offset), place(0, 0), place(0, 0), place(0, 0)],
        };
        let object = |descriptor, modifier| Object {
            descriptor,
            size: 0,
            modifier,
        };
        Shared {
            objects: 1,
            object: [
                object(7, 5),
                object(8, NOT_SAID),
                object(0, 0),
                object(0, 0),
            ],
            layers: 2,
            layer: [
                layer(formats[0], 0, 0),
                layer(formats[1], 1, 4096),
                layer(formats[0], 0, 0),
                layer(formats[0], 0, 0),
            ],
        }
    }

    #[test]
    fn a_shared_picture_is_its_two_planes() {
        let (depth, [first, second]) = shared([*b"R8  ", *b"RG88"]).layers((101, 51)).unwrap();
        assert_eq!(depth, Depth::Eight);
        assert_eq!((first.descriptor, first.modifier), (7, Some(5)));
        assert_eq!((first.size, second.size), ((101, 51), (51, 26)));
        assert_eq!((second.descriptor, second.modifier), (8, None));
        assert_eq!((second.offset, second.pitch), (4096, 256));
        assert_eq!(second.format, letters(*b"RG88"));
        let (depth, _) = shared([*b"R16 ", *b"GR32"]).layers((2, 2)).unwrap();
        assert_eq!(depth, Depth::TenHigh);
    }

    #[test]
    fn a_picture_in_one_layer_is_not_taken() {
        assert!(shared([*b"NV12", *b"GR88"]).layers((2, 2)).is_none());
        let mut one = shared([*b"R8  ", *b"GR88"]);
        one.layers = 1;
        assert!(one.layers((2, 2)).is_none());
    }
}
