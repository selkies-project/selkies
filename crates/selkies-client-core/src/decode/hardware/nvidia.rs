/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The decoder of an NVIDIA graphics card, through its own library.
//!
//! `libnvcuvid` parses the stream and decodes it, and a picture is memory of the card's, which goes
//! to OpenGL's textures without leaving it ([`Textures`]). The parser is told that each frame is
//! whole and that none is to wait, so a frame's picture comes out of the call it goes in. Both
//! libraries come with NVIDIA's driver and are looked up as the program runs.

use std::ffi::{c_int, c_short, c_uint, c_ulong, c_ulonglong, c_void};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use libloading::Library;

use super::CardPicture;
use crate::decode::VideoDecoder;
use crate::decode::color::{Depth, PlaneBuffer, PlaneLayout, Planes};
use crate::decode::format::KeyFrame;
use crate::decode::frame::{DecodedFrame, DecoderBackend, Picture};
use crate::types::{ClientCoreError, EncodedVideoFrame, Result, VideoCodec};

/// The pictures that may be held at a time: the one that is drawn, the one that waits to be, the
/// one that is made, and one more. Past them a picture goes to memory.
const HELD: usize = 4;

type Handle = *mut c_void;
type DevicePointer = c_ulonglong;

const SURFACE_NV12: c_int = 0;
const SURFACE_P016: c_int = 1;
const SURFACE_YUV444: c_int = 2;
const SURFACE_YUV444_16: c_int = 3;
const CHROMA_420: c_int = 1;
const CHROMA_444: c_int = 3;
/// `cudaVideoCreate_PreferCUVID`: the decoder's own engine.
const CREATE_ON_ENGINE: c_ulong = 4;
/// `CUVID_PKT_ENDOFPICTURE`
const WHOLE_PICTURE: c_ulong = 8;
const MEMORY_HOST: c_int = 1;
const MEMORY_DEVICE: c_int = 2;
const MEMORY_ARRAY: c_int = 3;
/// `CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD`
const WRITTEN_WHOLE: c_uint = 2;
const GL_TEXTURE_2D: c_uint = 0x0de1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect<T> {
    left: T,
    top: T,
    right: T,
    bottom: T,
}

/// The start of `CUVIDEOFORMAT`, which is all that is read of it.
#[repr(C)]
struct VideoFormat {
    codec: c_int,
    frame_rate: [c_uint; 2],
    progressive: u8,
    luma_depth: u8,
    chroma_depth: u8,
    decode_surfaces: u8,
    coded_width: c_uint,
    coded_height: c_uint,
    shown: Rect<c_int>,
    chroma: c_int,
}

/// `CUVIDDECODECAPS`
#[repr(C)]
#[derive(Default)]
struct Caps {
    codec: c_int,
    chroma: c_int,
    depth: c_uint,
    reserved1: [c_uint; 3],
    supported: u8,
    engines: u8,
    outputs: u16,
    max_width: c_uint,
    max_height: c_uint,
    max_blocks: c_uint,
    min_width: u16,
    min_height: u16,
    histogram: [u8; 2],
    histogram_bins: u16,
    statistics: [u8; 4],
    reserved3: [c_uint; 9],
}

/// `CUVIDDECODECREATEINFO`
#[repr(C)]
struct DecoderInfo {
    width: c_ulong,
    height: c_ulong,
    decode_surfaces: c_ulong,
    codec: c_int,
    chroma: c_int,
    flags: c_ulong,
    depth: c_ulong,
    intra_only: c_ulong,
    max_width: c_ulong,
    max_height: c_ulong,
    reserved1: c_ulong,
    shown: Rect<c_short>,
    output: c_int,
    deinterlace: c_int,
    target_width: c_ulong,
    target_height: c_ulong,
    output_surfaces: c_ulong,
    lock: Handle,
    target: Rect<c_short>,
    histogram: c_ulong,
    features: c_ulong,
    reserved2: [c_ulong; 3],
}

/// `CUVIDPARSERPARAMS`
#[repr(C)]
struct ParserInfo {
    codec: c_int,
    decode_surfaces: c_uint,
    clock: c_uint,
    error_threshold: c_uint,
    display_delay: c_uint,
    flags: c_uint,
    reserved1: [c_uint; 4],
    user: Handle,
    sequence: Option<unsafe extern "C" fn(Handle, *mut VideoFormat) -> c_int>,
    decode: Option<unsafe extern "C" fn(Handle, Handle) -> c_int>,
    display: Option<unsafe extern "C" fn(Handle, *mut Shown) -> c_int>,
    operating_point: Handle,
    messages: Handle,
    reserved2: [Handle; 5],
    extended: Handle,
}

/// `CUVIDPARSERDISPINFO`
#[repr(C)]
struct Shown {
    index: c_int,
    progressive: c_int,
    top_first: c_int,
    repeat: c_int,
    timestamp: i64,
}

/// `CUVIDSOURCEDATAPACKET`
#[repr(C)]
struct Packet {
    flags: c_ulong,
    size: c_ulong,
    payload: *const u8,
    timestamp: i64,
}

/// `CUVIDPROCPARAMS`
#[repr(C)]
struct Mapping {
    progressive: c_int,
    second_field: c_int,
    top_first: c_int,
    unpaired: c_int,
    reserved_flags: c_uint,
    reserved_zero: c_uint,
    raw_input: DevicePointer,
    raw_input_pitch: c_uint,
    raw_input_format: c_uint,
    raw_output: DevicePointer,
    raw_output_pitch: c_uint,
    reserved1: c_uint,
    stream: Handle,
    reserved: [c_uint; 46],
    histogram: Handle,
    extended: Handle,
}

/// `CUDA_MEMCPY2D`
#[repr(C)]
struct Copy2d {
    from_x: usize,
    from_y: usize,
    from_kind: c_int,
    from_host: *const c_void,
    from_device: DevicePointer,
    from_array: Handle,
    from_pitch: usize,
    to_x: usize,
    to_y: usize,
    to_kind: c_int,
    to_host: *mut c_void,
    to_device: DevicePointer,
    to_array: Handle,
    to_pitch: usize,
    width: usize,
    height: usize,
}

/// The functions of the driver's two libraries this calls, valid for the life of the process.
struct Functions {
    push: unsafe extern "C" fn(Handle) -> c_int,
    pop: unsafe extern "C" fn(*mut Handle) -> c_int,
    copy: unsafe extern "C" fn(*const Copy2d) -> c_int,
    register: unsafe extern "C" fn(*mut Handle, c_uint, c_uint, c_uint) -> c_int,
    unregister: unsafe extern "C" fn(Handle) -> c_int,
    map: unsafe extern "C" fn(c_uint, *mut Handle, Handle) -> c_int,
    unmap: unsafe extern "C" fn(c_uint, *mut Handle, Handle) -> c_int,
    array: unsafe extern "C" fn(*mut Handle, Handle, c_uint, c_uint) -> c_int,
    caps: unsafe extern "C" fn(*mut Caps) -> c_int,
    create_decoder: unsafe extern "C" fn(*mut Handle, *mut DecoderInfo) -> c_int,
    destroy_decoder: unsafe extern "C" fn(Handle) -> c_int,
    decode: unsafe extern "C" fn(Handle, Handle) -> c_int,
    map_frame:
        unsafe extern "C" fn(Handle, c_int, *mut DevicePointer, *mut c_uint, *mut Mapping) -> c_int,
    unmap_frame: unsafe extern "C" fn(Handle, DevicePointer) -> c_int,
    create_parser: unsafe extern "C" fn(*mut Handle, *mut ParserInfo) -> c_int,
    parse: unsafe extern "C" fn(Handle, *mut Packet) -> c_int,
    destroy_parser: unsafe extern "C" fn(Handle) -> c_int,
}

/// The first card, and its context, which lives as long as the process.
struct Nvidia {
    functions: Functions,
    context: Handle,
}

// SAFETY: the context is made current on a thread before it is used there, which the driver allows
// for any number of them.
unsafe impl Send for Nvidia {}
// SAFETY: as above.
unsafe impl Sync for Nvidia {}

/// The context on this thread, until this is dropped.
struct Current<'a>(&'a Nvidia);

impl Drop for Current<'_> {
    fn drop(&mut self) {
        let mut popped = ptr::null_mut();
        // SAFETY: the context was pushed on this thread as this was made.
        unsafe { (self.0.functions.pop)(&raw mut popped) };
    }
}

/// Turns the driver's answer into a result.
fn checked(what: &str, answer: c_int) -> Result<()> {
    if answer == 0 {
        Ok(())
    } else {
        Err(ClientCoreError::Codec(format!(
            "NVIDIA's driver: {what}: error {answer}"
        )))
    }
}

fn unsupported(why: impl std::fmt::Display) -> ClientCoreError {
    ClientCoreError::Unsupported(why.to_string())
}

impl Nvidia {
    fn get() -> Result<&'static Self> {
        static LOADED: OnceLock<std::result::Result<Nvidia, String>> = OnceLock::new();
        LOADED.get_or_init(Self::load).as_ref().map_err(unsupported)
    }

    fn load() -> std::result::Result<Self, String> {
        let open = |name: &str| {
            // SAFETY: a library of the graphics driver's, which does nothing as it is loaded.
            unsafe { Library::new(name) }.map_err(|err| format!("no {name} here: {err}"))
        };
        let (cuda, cuvid) = (open("libcuda.so.1")?, open("libnvcuvid.so.1")?);
        macro_rules! function {
            ($library:ident, $name:literal) => {
                // SAFETY: the field it is kept in has the signature the driver's interface has.
                *unsafe { $library.get(concat!($name, "\0").as_bytes()) }
                    .map_err(|err| format!("the driver has no {}: {err}", $name))?
            };
        }
        let init: unsafe extern "C" fn(c_uint) -> c_int = function!(cuda, "cuInit");
        let first: unsafe extern "C" fn(*mut c_int, c_int) -> c_int =
            function!(cuda, "cuDeviceGet");
        let retain: unsafe extern "C" fn(*mut Handle, c_int) -> c_int =
            function!(cuda, "cuDevicePrimaryCtxRetain");
        let functions = Functions {
            push: function!(cuda, "cuCtxPushCurrent_v2"),
            pop: function!(cuda, "cuCtxPopCurrent_v2"),
            copy: function!(cuda, "cuMemcpy2D_v2"),
            register: function!(cuda, "cuGraphicsGLRegisterImage"),
            unregister: function!(cuda, "cuGraphicsUnregisterResource"),
            map: function!(cuda, "cuGraphicsMapResources"),
            unmap: function!(cuda, "cuGraphicsUnmapResources"),
            array: function!(cuda, "cuGraphicsSubResourceGetMappedArray"),
            caps: function!(cuvid, "cuvidGetDecoderCaps"),
            create_decoder: function!(cuvid, "cuvidCreateDecoder"),
            destroy_decoder: function!(cuvid, "cuvidDestroyDecoder"),
            decode: function!(cuvid, "cuvidDecodePicture"),
            map_frame: function!(cuvid, "cuvidMapVideoFrame64"),
            unmap_frame: function!(cuvid, "cuvidUnmapVideoFrame64"),
            create_parser: function!(cuvid, "cuvidCreateVideoParser"),
            parse: function!(cuvid, "cuvidParseVideoData"),
            destroy_parser: function!(cuvid, "cuvidDestroyVideoParser"),
        };
        let (mut device, mut context) = (0, ptr::null_mut());
        // SAFETY: the calls write the two they are handed, each after the one before succeeded.
        let answer = unsafe {
            match init(0) {
                0 => match first(&raw mut device, 0) {
                    0 => retain(&raw mut context, device),
                    answer => answer,
                },
                answer => answer,
            }
        };
        if answer != 0 {
            return Err(format!("no NVIDIA card to decode with: error {answer}"));
        }
        std::mem::forget((cuda, cuvid));
        Ok(Self { functions, context })
    }

    fn enter(&self) -> Result<Current<'_>> {
        // SAFETY: the context lives as long as the process.
        checked("its context", unsafe {
            (self.functions.push)(self.context)
        })?;
        Ok(Current(self))
    }
}

/// The decoder of one size of stream, which its pictures keep.
struct Engine {
    nvidia: &'static Nvidia,
    handle: Handle,
    size: (u32, u32),
    /// The rows of brightness in a picture's memory, which the color lies behind.
    rows: usize,
    layout: PlaneLayout,
    held: AtomicUsize,
}

// SAFETY: the driver locks a decoder's calls, and each is made with the context current.
unsafe impl Send for Engine {}
// SAFETY: as above.
unsafe impl Sync for Engine {}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Ok(_current) = self.nvidia.enter() {
            // SAFETY: no picture is mapped any more, as each keeps the decoder.
            unsafe { (self.nvidia.functions.destroy_decoder)(self.handle) };
        }
    }
}

/// A picture in the card's memory, which the decoder gets back as this is dropped.
pub struct Surface {
    engine: Arc<Engine>,
    start: DevicePointer,
    pitch: usize,
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Ok(_current) = self.engine.nvidia.enter() {
            // SAFETY: the picture was mapped as this was made, and is let go of once.
            unsafe { (self.engine.nvidia.functions.unmap_frame)(self.engine.handle, self.start) };
        }
        self.engine.held.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The place, the bytes across, and the rows of each plane of a picture.
type Places = [(DevicePointer, usize, usize); 3];

impl Surface {
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.engine.size
    }

    #[must_use]
    pub fn layout(&self) -> PlaneLayout {
        self.engine.layout
    }

    fn places(&self) -> Places {
        let (width, height) = self.engine.size;
        let layout = self.engine.layout;
        let shape = Planes {
            width,
            height,
            layout,
            planes: [(&[], 0); 3],
        };
        let plane = (self.pitch * self.engine.rows) as DevicePointer;
        let mut places = [(0, 0, 0); 3];
        for (index, place) in places.iter_mut().enumerate() {
            let (across, down) = shape.extent(index);
            let start = self.start + index as DevicePointer * plane;
            *place = (start, across as usize * layout.depth.bytes(), down as usize);
        }
        places
    }

    /// Copies a plane to where `to` says.
    fn copy(&self, (start, width, height): (DevicePointer, usize, usize), to: To) -> Result<()> {
        let (kind, host, array, pitch) = match to {
            To::Memory(start, pitch) => (MEMORY_HOST, start.cast(), ptr::null_mut(), pitch),
            To::Array(array) => (MEMORY_ARRAY, ptr::null_mut(), array, 0),
        };
        let copy = Copy2d {
            from_x: 0,
            from_y: 0,
            from_kind: MEMORY_DEVICE,
            from_host: ptr::null(),
            from_device: start,
            from_array: ptr::null_mut(),
            from_pitch: self.pitch,
            to_x: 0,
            to_y: 0,
            to_kind: kind,
            to_host: host,
            to_device: 0,
            to_array: array,
            to_pitch: pitch,
            width,
            height,
        };
        // SAFETY: the picture is mapped as long as this is, and `to` has room for the plane.
        let answer = unsafe { (self.engine.nvidia.functions.copy)(&raw const copy) };
        checked("a copy of a picture", answer)
    }

    /// Copies the picture into memory, for who does not draw with the card.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the driver does not hand it out.
    pub fn read_back(&self) -> Result<PlaneBuffer> {
        let _current = self.engine.nvidia.enter()?;
        let places = self.places();
        let layout = self.engine.layout;
        PlaneBuffer::filled(self.engine.size, layout, |index, plane, stride| {
            self.copy(places[index], To::Memory(plane.as_mut_ptr(), stride))
        })
    }
}

/// Where a plane is copied to.
#[derive(Clone, Copy)]
enum To {
    Memory(*mut u8, usize),
    Array(Handle),
}

/// Three textures of OpenGL's that pictures are copied into on the card.
pub struct Textures {
    nvidia: &'static Nvidia,
    lent: Vec<Handle>,
}

impl Textures {
    /// Lends the textures of the planes to the card's side. There are as many as the layout of the
    /// pictures has planes, each of its plane's size with samples of 8 or 16 bits.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where OpenGL runs on another card.
    ///
    /// # Safety
    /// The context the textures are of must be current on the calling thread, there and wherever
    /// this is used and dropped, and the textures must outlive this unchanged.
    pub unsafe fn lend(names: &[u32]) -> Result<Self> {
        let nvidia = Nvidia::get()?;
        let _current = nvidia.enter()?;
        let mut textures = Self {
            nvidia,
            lent: Vec::with_capacity(names.len()),
        };
        for name in names {
            let mut lent = ptr::null_mut();
            // SAFETY: the caller vouches for the texture and the context.
            let answer = unsafe {
                (nvidia.functions.register)(&raw mut lent, *name, GL_TEXTURE_2D, WRITTEN_WHOLE)
            };
            checked("a texture of OpenGL's", answer)?;
            textures.lent.push(lent);
        }
        Ok(textures)
    }

    /// Copies a picture into the textures.
    ///
    /// # Errors
    ///
    /// Returns [`ClientCoreError::Codec`] where the driver fails at it.
    pub fn fill(&mut self, surface: &Surface) -> Result<()> {
        let _current = self.nvidia.enter()?;
        let functions = &self.nvidia.functions;
        let count = self.lent.len() as c_uint;
        let lent = self.lent.as_mut_ptr();
        // SAFETY: the textures were lent as this was made, and OpenGL does not use them meanwhile.
        checked("OpenGL's textures", unsafe {
            (functions.map)(count, lent, ptr::null_mut())
        })?;
        let copied = self
            .lent
            .iter()
            .zip(surface.places())
            .try_for_each(|(lent, place)| {
                let mut array = ptr::null_mut();
                // SAFETY: the texture is mapped, and the call writes its array.
                let answer = unsafe { (functions.array)(&raw mut array, *lent, 0, 0) };
                checked("a texture's memory", answer)?;
                surface.copy(place, To::Array(array))
            });
        // SAFETY: the textures were mapped above.
        let answer = unsafe { (functions.unmap)(count, self.lent.as_mut_ptr(), ptr::null_mut()) };
        copied.and(checked("OpenGL's textures", answer))
    }
}

impl Drop for Textures {
    fn drop(&mut self) {
        if let Ok(_current) = self.nvidia.enter() {
            for lent in &self.lent {
                // SAFETY: each was lent once and is taken back once.
                unsafe { (self.nvidia.functions.unregister)(*lent) };
            }
        }
    }
}

/// What the parser's calls work on.
struct Work {
    nvidia: &'static Nvidia,
    key: KeyFrame,
    codec: c_int,
    engine: Option<Arc<Engine>>,
    /// The coded size and the surfaces the engine was made for.
    made_for: (c_uint, c_uint, u8),
    picture: Option<Picture>,
    failure: Option<ClientCoreError>,
}

impl Work {
    /// Makes the decoder for a stream the parser read the head of; returns its surfaces.
    fn begin(&mut self, format: &VideoFormat) -> Result<c_int> {
        let wanted = (
            format.coded_width,
            format.coded_height,
            format.decode_surfaces.max(1),
        );
        if self.engine.is_some() && self.made_for == wanted {
            return Ok(c_int::from(wanted.2));
        }
        let functions = &self.nvidia.functions;
        let (full_color, ten_bit) = (self.key.format.full_color, self.key.format.ten_bit);
        let chroma = if full_color { CHROMA_444 } else { CHROMA_420 };
        let depth = if ten_bit { 2 } else { 0 };
        if format.chroma != chroma || c_uint::from(format.luma_depth) != depth {
            return Err(unsupported("a stream of another format than its head says"));
        }
        let output = match (full_color, ten_bit) {
            (false, false) => SURFACE_NV12,
            (false, true) => SURFACE_P016,
            (true, false) => SURFACE_YUV444,
            (true, true) => SURFACE_YUV444_16,
        };
        let mut caps = Caps {
            codec: self.codec,
            chroma,
            depth,
            ..Caps::default()
        };
        // SAFETY: the call reads and writes the structure it is handed.
        checked("what it decodes", unsafe {
            (functions.caps)(&raw mut caps)
        })?;
        let (width, height) = (format.coded_width, format.coded_height);
        if caps.supported == 0
            || caps.outputs & 1 << output == 0
            || width > caps.max_width
            || height > caps.max_height
            || width < c_uint::from(caps.min_width)
            || height < c_uint::from(caps.min_height)
            || width / 16 * (height / 16) > caps.max_blocks
        {
            let what = self.key.format;
            return Err(unsupported(format!(
                "this NVIDIA card does not decode {what} at {width}x{height}"
            )));
        }
        // The driver wants an even size, which every coded one is.
        let even = |n: u32| n.next_multiple_of(2);
        let (across, down) = (even(self.key.width), even(self.key.height));
        let edge = |n: i64| {
            c_short::try_from(n).map_err(|_| unsupported("a picture larger than the driver takes"))
        };
        let (left, top) = (format.shown.left, format.shown.top);
        let mut info = DecoderInfo {
            width: width.into(),
            height: height.into(),
            decode_surfaces: wanted.2.into(),
            codec: self.codec,
            chroma,
            flags: CREATE_ON_ENGINE,
            depth: depth.into(),
            intra_only: 0,
            max_width: width.into(),
            max_height: height.into(),
            reserved1: 0,
            shown: Rect {
                left: edge(left.into())?,
                top: edge(top.into())?,
                right: edge(i64::from(left) + i64::from(across))?,
                bottom: edge(i64::from(top) + i64::from(down))?,
            },
            output,
            deinterlace: 0,
            target_width: across.into(),
            target_height: down.into(),
            output_surfaces: HELD as c_ulong,
            lock: ptr::null_mut(),
            target: Rect::default(),
            histogram: 0,
            features: 0,
            reserved2: [0; 3],
        };
        self.engine = None;
        let mut handle = ptr::null_mut();
        // SAFETY: the call reads the description and writes the decoder.
        checked("a decoder", unsafe {
            (functions.create_decoder)(&raw mut handle, &raw mut info)
        })?;
        self.engine = Some(Arc::new(Engine {
            nvidia: self.nvidia,
            handle,
            size: (self.key.width, self.key.height),
            rows: down as usize,
            layout: PlaneLayout {
                full_color,
                interleaved: !full_color,
                depth: if ten_bit {
                    Depth::TenHigh
                } else {
                    Depth::Eight
                },
            },
            held: AtomicUsize::new(0),
        }));
        self.made_for = wanted;
        Ok(c_int::from(wanted.2))
    }

    fn decode(&self, picture: Handle) -> Result<()> {
        let engine = self.engine.as_ref();
        let engine = engine.ok_or_else(|| unsupported("a picture before its stream's head"))?;
        // SAFETY: the description is the parser's own, for this decoder.
        checked("a frame", unsafe {
            (self.nvidia.functions.decode)(engine.handle, picture)
        })
    }

    /// Takes the picture the parser says is to be shown.
    fn take(&mut self, shown: &Shown) -> Result<()> {
        // One that nobody took goes back first.
        self.picture = None;
        let engine = self.engine.as_ref();
        let engine = engine.ok_or_else(|| unsupported("a picture before its stream's head"))?;
        let mut mapping = Mapping {
            progressive: shown.progressive,
            second_field: 0,
            top_first: shown.top_first,
            unpaired: c_int::from(shown.repeat < 0),
            reserved_flags: 0,
            reserved_zero: 0,
            raw_input: 0,
            raw_input_pitch: 0,
            raw_input_format: 0,
            raw_output: 0,
            raw_output_pitch: 0,
            reserved1: 0,
            stream: ptr::null_mut(),
            reserved: [0; 46],
            histogram: ptr::null_mut(),
            extended: ptr::null_mut(),
        };
        let (mut start, mut pitch) = (0, 0);
        // SAFETY: the call writes the two, and the index is one the parser gave for this decoder.
        checked("a picture", unsafe {
            (self.nvidia.functions.map_frame)(
                engine.handle,
                shown.index,
                &raw mut start,
                &raw mut pitch,
                &raw mut mapping,
            )
        })?;
        let held = engine.held.fetch_add(1, Ordering::AcqRel);
        let surface = Surface {
            engine: Arc::clone(engine),
            start,
            pitch: pitch as usize,
        };
        // The last one is kept free for the next picture.
        self.picture = Some(if held + 1 < HELD {
            Picture::Card(CardPicture::Nvidia(surface))
        } else {
            Picture::Planes(Box::new(surface.read_back()?))
        });
        Ok(())
    }

    /// Keeps a failure for who fed the parser; returns what tells the parser of it.
    fn told<T>(&mut self, done: Result<T>) -> Option<T> {
        done.map_err(|err| self.failure = Some(err)).ok()
    }
}

/// The parser's call for the head of a stream; 0 fails it, and above 1 are the surfaces to use.
unsafe extern "C" fn on_sequence(user: Handle, format: *mut VideoFormat) -> c_int {
    // SAFETY: the parser hands back what it was made with, inside the one call that feeds it, and
    // a format that is there as long as this runs.
    let (work, format) = unsafe { (&mut *user.cast::<Work>(), &*format) };
    let begun = work.begin(format);
    work.told(begun).unwrap_or(0)
}

/// The parser's call for a frame to decode.
unsafe extern "C" fn on_decode(user: Handle, picture: Handle) -> c_int {
    // SAFETY: as in `on_sequence`.
    let work = unsafe { &mut *user.cast::<Work>() };
    let done = work.decode(picture);
    c_int::from(work.told(done).is_some())
}

/// The parser's call for a picture to show.
unsafe extern "C" fn on_display(user: Handle, shown: *mut Shown) -> c_int {
    if shown.is_null() {
        return 1;
    }
    // SAFETY: as in `on_sequence`.
    let (work, shown) = unsafe { (&mut *user.cast::<Work>(), &*shown) };
    let done = work.take(shown);
    c_int::from(work.told(done).is_some())
}

/// A stream's parser and its decoder.
struct Decoder {
    nvidia: &'static Nvidia,
    parser: Handle,
    /// Made from a box, which the parser has the address of.
    work: *mut Work,
}

// SAFETY: one thread at a time feeds the parser, which calls back on that thread alone.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        let current = self.nvidia.enter();
        // SAFETY: the parser is gone before what it calls back with, each once.
        unsafe {
            if !self.parser.is_null() {
                (self.nvidia.functions.destroy_parser)(self.parser);
            }
            drop(Box::from_raw(self.work));
        }
        drop(current);
    }
}

/// Opens the card's decoder for the stream `key` begins.
///
/// # Errors
///
/// Returns [`ClientCoreError::Unsupported`] without an NVIDIA card; what a card does not decode
/// shows with the first frame.
pub(super) fn open(key: &KeyFrame) -> Result<Box<dyn VideoDecoder>> {
    let codec = match key.format.codec {
        VideoCodec::H264 => 4,
        VideoCodec::H265 => 8,
        VideoCodec::Vp9 => 10,
        VideoCodec::Av1 => 11,
        // The driver turns its colors from BT.601 to BT.709 by itself.
        VideoCodec::Vp8 => return Err(unsupported("NVIDIA's driver changes the colors of VP8")),
        VideoCodec::Jpeg => return Err(unsupported("stripes are not the card's to decode")),
    };
    let nvidia = Nvidia::get()?;
    let _current = nvidia.enter()?;
    let mut decoder = Decoder {
        nvidia,
        parser: ptr::null_mut(),
        work: Box::into_raw(Box::new(Work {
            nvidia,
            key: *key,
            codec,
            engine: None,
            made_for: (0, 0, 0),
            picture: None,
            failure: None,
        })),
    };
    let mut info = ParserInfo {
        codec,
        decode_surfaces: 1,
        clock: 0,
        error_threshold: 0,
        display_delay: 0,
        flags: 0,
        reserved1: [0; 4],
        user: decoder.work.cast(),
        sequence: Some(on_sequence),
        decode: Some(on_decode),
        display: Some(on_display),
        operating_point: ptr::null_mut(),
        messages: ptr::null_mut(),
        reserved2: [ptr::null_mut(); 5],
        extended: ptr::null_mut(),
    };
    // SAFETY: the call reads the description and writes the parser, whose callbacks and what they
    // get live as long as it does.
    checked("a parser", unsafe {
        (nvidia.functions.create_parser)(&raw mut decoder.parser, &raw mut info)
    })?;
    Ok(Box::new(decoder))
}

impl VideoDecoder for Decoder {
    fn decode_video(&mut self, frame: &EncodedVideoFrame) -> Result<Option<DecodedFrame>> {
        let _current = self.nvidia.enter()?;
        let mut packet = Packet {
            flags: WHOLE_PICTURE,
            size: frame.payload.len() as c_ulong,
            payload: frame.payload.as_ptr(),
            timestamp: 0,
        };
        // SAFETY: the packet is there as long as the call, in which alone the parser calls back
        // with the work; it is looked at only afterwards.
        let (answer, work) = unsafe {
            let answer = (self.nvidia.functions.parse)(self.parser, &raw mut packet);
            (answer, &mut *self.work)
        };
        if let Some(failure) = work.failure.take() {
            work.picture = None;
            return Err(failure);
        }
        checked("a frame of the stream", answer)?;
        let size = (work.key.width, work.key.height);
        work.picture
            .take()
            .map(|picture| DecodedFrame::new(size, frame.frame_id, self.backend(), picture))
            .transpose()
    }

    fn backend(&self) -> DecoderBackend {
        DecoderBackend::HardwareNvdec
    }

    fn decoder_label(&self) -> String {
        "NVIDIA's decoder".to_owned()
    }

    fn reset(&mut self) {}
}
