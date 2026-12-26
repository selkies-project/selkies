/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cameras of Linux over V4L2, with the few structures of `linux/videodev2.h` this needs.
//!
//! The device is reached through the C library's `open`, `ioctl`, `mmap`, and `poll` and not by
//! system calls of its own, so that a camera a preloaded library presents is one like any other.
//! Its pictures are read where the driver writes them: the buffer of the newest is held until the
//! next is asked for, and those that came before it go straight back.

use std::ffi::CString;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::time::Duration;

use selkies_client_core::camera::{Matrix, RawFormat, RawPicture};

use super::{Camera, CameraError, CameraInfo, Cameras, Mode, RATE, Wish, best};

const CAPTURE: u32 = 1;
const MEMORY_MMAP: u32 = 1;
const CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const CAP_STREAMING: u32 = 0x0400_0000;
const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const CAP_TIMEPERFRAME: u32 = 0x1000;
const BUF_FLAG_ERROR: u32 = 0x40;
const SIZE_DISCRETE: u32 = 1;
const COLORSPACE_REC709: u32 = 3;
const COLORSPACE_JPEG: u32 = 7;
const YCBCR_DEFAULT: u32 = 0;
const YCBCR_709: u32 = 2;
const YCBCR_XV709: u32 = 4;
const QUANTIZATION_FULL: u32 = 1;
/// `/dev/video0` up to this one is looked at.
const DEVICES: u32 = 64;
/// The buffers a driver is asked for; it may give more or fewer.
const BUFFERS: u32 = 4;
/// The entries a driver's list is read to, since it ends where the driver says.
const ENTRIES: u32 = 256;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc<T>(dir: u32, number: u32) -> libc::Ioctl {
    let size = mem::size_of::<T>() as u32;
    ((dir << 30) | (size << 16) | ((b'V' as u32) << 8) | number) as libc::Ioctl
}

const QUERYCAP: libc::Ioctl = ioc::<Capability>(IOC_READ, 0);
const ENUM_FMT: libc::Ioctl = ioc::<FmtDesc>(IOC_READ | IOC_WRITE, 2);
const S_FMT: libc::Ioctl = ioc::<Format>(IOC_READ | IOC_WRITE, 5);
const REQBUFS: libc::Ioctl = ioc::<RequestBuffers>(IOC_READ | IOC_WRITE, 8);
const QUERYBUF: libc::Ioctl = ioc::<Buffer>(IOC_READ | IOC_WRITE, 9);
const QBUF: libc::Ioctl = ioc::<Buffer>(IOC_READ | IOC_WRITE, 15);
const DQBUF: libc::Ioctl = ioc::<Buffer>(IOC_READ | IOC_WRITE, 17);
const STREAMON: libc::Ioctl = ioc::<libc::c_int>(IOC_WRITE, 18);
const STREAMOFF: libc::Ioctl = ioc::<libc::c_int>(IOC_WRITE, 19);
const G_PARM: libc::Ioctl = ioc::<StreamParm>(IOC_READ | IOC_WRITE, 21);
const S_PARM: libc::Ioctl = ioc::<StreamParm>(IOC_READ | IOC_WRITE, 22);
const ENUM_FRAMESIZES: libc::Ioctl = ioc::<FrameSize>(IOC_READ | IOC_WRITE, 74);
const ENUM_FRAMEINTERVALS: libc::Ioctl = ioc::<FrameInterval>(IOC_READ | IOC_WRITE, 75);

#[repr(C)]
#[derive(Clone, Copy)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FmtDesc {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    pixelformat: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    private: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

/// `struct v4l2_format`, whose union of 200 bytes is aligned as a pointer is.
#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    _align: [usize; 0],
    pix: PixFormat,
    _rest: [u8; 200 - mem::size_of::<PixFormat>()],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameSize {
    index: u32,
    pixel_format: u32,
    kind: u32,
    /// Width and height, or the least, most, and step of the width and then of the height.
    size: [u32; 6],
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameInterval {
    index: u32,
    pixel_format: u32,
    width: u32,
    height: u32,
    kind: u32,
    /// Seconds as a fraction, or the shortest, longest, and step of them.
    interval: [[u32; 2]; 3],
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    flags: u32,
}

/// `struct v4l2_buffer`, its union as the offset it holds for mapped memory.
#[repr(C)]
#[derive(Clone, Copy)]
struct Buffer {
    index: u32,
    kind: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: libc::timeval,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: Offset,
    length: u32,
    reserved: u32,
    request_fd: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union Offset {
    offset: u32,
    _pointer: libc::c_ulong,
}

/// `struct v4l2_streamparm`, its union as that of a capture.
#[repr(C)]
#[derive(Clone, Copy)]
struct StreamParm {
    kind: u32,
    capability: u32,
    capturemode: u32,
    interval: [u32; 2],
    extendedmode: u32,
    readbuffers: u32,
    _rest: [u8; 176],
}

/// Structures the kernel reads and writes, for which any bytes are a value.
trait Plain: Copy {}
impl Plain for Capability {}
impl Plain for FmtDesc {}
impl Plain for Format {}
impl Plain for FrameSize {}
impl Plain for FrameInterval {}
impl Plain for RequestBuffers {}
impl Plain for Buffer {}
impl Plain for StreamParm {}
impl Plain for libc::c_int {}

fn zeroed<T: Plain>() -> T {
    // SAFETY: `Plain` types hold integers alone.
    unsafe { mem::zeroed() }
}

/// Asks the driver, again where a signal came between.
fn ask<T: Plain>(fd: &OwnedFd, request: libc::Ioctl, with: &mut T) -> io::Result<()> {
    debug_assert_eq!((request >> 16) & 0x3fff, mem::size_of::<T>() as libc::Ioctl);
    loop {
        // SAFETY: the request carries the size of `T`, which is what it reads and writes.
        if unsafe { libc::ioctl(fd.as_raw_fd(), request, ptr::from_mut(with)) } >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

const fn fourcc(name: [u8; 4]) -> u32 {
    u32::from_le_bytes(name)
}

const FORMATS: [(u32, RawFormat); 5] = [
    (fourcc(*b"NV12"), RawFormat::Nv12),
    (fourcc(*b"YU12"), RawFormat::I420),
    (fourcc(*b"YUYV"), RawFormat::Yuyv),
    (fourcc(*b"MJPG"), RawFormat::Mjpeg),
    (fourcc(*b"JPEG"), RawFormat::Mjpeg),
];

fn format_of(pixelformat: u32) -> Option<RawFormat> {
    let known = FORMATS.iter().find(|(code, _)| *code == pixelformat);
    known.map(|(_, format)| *format)
}

fn text(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_owned()
}

/// What an error of the system means for the camera at `path`.
fn meaning(path: &str, what: &str, error: &io::Error) -> CameraError {
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) => {
            CameraError::Denied(format!("{path} is not yours to open"))
        }
        Some(libc::EBUSY) => CameraError::Busy,
        Some(libc::ENODEV | libc::ENXIO | libc::ENOENT) => CameraError::Gone,
        _ => CameraError::Failed(format!("{path}, {what}: {error}")),
    }
}

fn open(path: &str) -> io::Result<OwnedFd> {
    let path = CString::new(path)?;
    let flags = libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: the path ends in a zero, and the descriptor is this one's alone.
    unsafe {
        match libc::open(path.as_ptr(), flags) {
            fd if fd < 0 => Err(io::Error::last_os_error()),
            fd => Ok(OwnedFd::from_raw_fd(fd)),
        }
    }
}

/// The name of the device where it is a camera, which the second node of one that only gives its
/// metadata is not.
fn camera_name(fd: &OwnedFd) -> Option<String> {
    let mut capability: Capability = zeroed();
    ask(fd, QUERYCAP, &mut capability).ok()?;
    let has = if capability.capabilities & CAP_DEVICE_CAPS != 0 {
        capability.device_caps
    } else {
        capability.capabilities
    };
    let needs = CAP_VIDEO_CAPTURE | CAP_STREAMING;
    (has & needs == needs).then(|| text(&capability.card))
}

fn rate_of([numerator, denominator]: [u32; 2]) -> Option<f32> {
    (numerator > 0 && denominator > 0).then(|| denominator as f32 / numerator as f32)
}

/// The rate of a size nearest the one that is asked for; a driver that names none has that one.
fn rate(fd: &OwnedFd, pixel_format: u32, width: u32, height: u32) -> f32 {
    let mut nearest: Option<f32> = None;
    for index in 0..ENTRIES {
        let mut entry = FrameInterval {
            index,
            pixel_format,
            width,
            height,
            ..zeroed()
        };
        if ask(fd, ENUM_FRAMEINTERVALS, &mut entry).is_err() {
            break;
        }
        let rates = if entry.kind == SIZE_DISCRETE {
            rate_of(entry.interval[0])
        } else {
            let (fast, slow) = (rate_of(entry.interval[0]), rate_of(entry.interval[1]));
            fast.map(|fast| RATE.min(fast).max(slow.unwrap_or(0.0).min(fast)))
        };
        let closer = |rate: &f32| nearest.is_none_or(|n| (rate - RATE).abs() < (n - RATE).abs());
        nearest = rates.filter(closer).or(nearest);
        if entry.kind != SIZE_DISCRETE {
            break;
        }
    }
    nearest.unwrap_or(RATE)
}

/// The size within a range nearest `wanted`.
fn step_to(wanted: u32, [least, most, step]: [u32; 3]) -> u32 {
    let step = step.max(1);
    let within = wanted.clamp(least, most.max(least));
    least + (within - least) / step * step
}

/// What the camera can do, with the format's code beside each.
fn modes(fd: &OwnedFd, wish: Wish) -> Vec<(u32, Mode)> {
    let mut modes = Vec::new();
    for index in 0..ENTRIES {
        let mut described = FmtDesc {
            index,
            kind: CAPTURE,
            ..zeroed()
        };
        if ask(fd, ENUM_FMT, &mut described).is_err() {
            break;
        }
        let code = described.pixelformat;
        let Some(format) = format_of(code) else {
            continue;
        };
        let mut add = |width, height| {
            let rate = rate(fd, code, width, height);
            modes.push((
                code,
                Mode {
                    format,
                    width,
                    height,
                    rate,
                },
            ));
        };
        let mut named = false;
        for index in 0..ENTRIES {
            let mut entry = FrameSize {
                index,
                pixel_format: code,
                ..zeroed()
            };
            if ask(fd, ENUM_FRAMESIZES, &mut entry).is_err() {
                break;
            }
            named = true;
            let [a, b, c, d, e, f] = entry.size;
            if entry.kind != SIZE_DISCRETE {
                add(
                    step_to(wish.width, [a, b, c]),
                    step_to(wish.height, [d, e, f]),
                );
                break;
            }
            add(a, b);
        }
        // A driver that names no sizes takes what it is asked for, or says what it has instead.
        if !named {
            add(wish.width, wish.height);
        }
    }
    modes
}

/// The matrix and the range the driver says its samples have.
fn color(pix: &PixFormat) -> (Matrix, bool) {
    let matrix = match pix.ycbcr_enc {
        YCBCR_709 | YCBCR_XV709 => Matrix::Bt709,
        YCBCR_DEFAULT if pix.colorspace == COLORSPACE_REC709 => Matrix::Bt709,
        _ => Matrix::Bt601,
    };
    let full = pix.quantization == QUANTIZATION_FULL
        || (pix.quantization == 0 && pix.colorspace == COLORSPACE_JPEG);
    (matrix, full)
}

/// The devices of `/dev`.
pub struct Devices;

impl Devices {
    /// The camera at each path that is one, and the first refusal among those that would not say.
    fn look() -> (Vec<CameraInfo>, Option<CameraError>) {
        let (mut found, mut refused) = (Vec::new(), None);
        for number in 0..DEVICES {
            let id = format!("/dev/video{number}");
            match open(&id) {
                Ok(fd) => {
                    let name = camera_name(&fd);
                    found.extend(name.map(|name| CameraInfo { id, name }));
                }
                Err(error) => match meaning(&id, "opening it", &error) {
                    CameraError::Gone => {}
                    why => refused = refused.or(Some(why)),
                },
            }
        }
        (found, refused)
    }
}

impl Cameras for Devices {
    fn list(&self) -> Result<Vec<CameraInfo>, CameraError> {
        match Self::look() {
            (found, Some(why)) if found.is_empty() => Err(why),
            (found, _) => Ok(found),
        }
    }

    fn open(&self, id: Option<&str>, wish: Wish) -> Result<Box<dyn Camera>, CameraError> {
        if let Some(id) = id {
            let known = self.list()?.into_iter().find(|camera| camera.id == id);
            let name = known.map_or_else(|| id.to_owned(), |camera| camera.name);
            return Ok(Box::new(Device::start(id, name, wish)?));
        }
        let mut why = CameraError::Missing;
        for (at, camera) in self.list()?.iter().enumerate() {
            match Device::start(&camera.id, camera.name.clone(), wish) {
                Ok(device) => return Ok(Box::new(device)),
                Err(e) => {
                    log::debug!(target: "camera", "{} ({}): {e}", camera.name, camera.id);
                    if at == 0 {
                        why = e;
                    }
                }
            }
        }
        Err(why)
    }
}

/// One of the driver's buffers in this program's memory.
struct Mapped {
    at: *mut libc::c_void,
    len: usize,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: mapped by `Device::start` with this length, and nobody reads it any more.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// A camera that streams.
struct Device {
    buffers: Vec<Mapped>,
    /// The buffer whose picture was handed over last.
    held: Option<u32>,
    pix: PixFormat,
    mode: Mode,
    path: String,
    name: String,
    fd: OwnedFd,
}

impl Device {
    fn start(path: &str, name: String, wish: Wish) -> Result<Self, CameraError> {
        let fails = |what: &str, e: &io::Error| meaning(path, what, e);
        let fd = open(path).map_err(|e| fails("opening it", &e))?;
        let modes = modes(&fd, wish);
        let only: Vec<Mode> = modes.iter().map(|(_, mode)| *mode).collect();
        let (code, wanted) = best(&only, wish)
            .map(|at| modes[at])
            .ok_or_else(|| CameraError::Failed(format!("{path} has no picture that is known")))?;

        let mut format = Format {
            kind: CAPTURE,
            ..zeroed()
        };
        (format.pix.width, format.pix.height) = (wanted.width, wanted.height);
        format.pix.pixelformat = code;
        ask(&fd, S_FMT, &mut format).map_err(|e| fails("its format", &e))?;
        let mut pix = format.pix;
        let format = format_of(pix.pixelformat)
            .ok_or_else(|| CameraError::Failed(format!("{path} changed its format")))?;
        let row = match format {
            RawFormat::Mjpeg => 0,
            RawFormat::Yuyv => pix.width.saturating_mul(2),
            _ => pix.width,
        };
        pix.bytesperline = pix.bytesperline.max(row);

        let mut parm = StreamParm {
            kind: CAPTURE,
            ..zeroed()
        };
        // Its rate is the driver's own where it cannot be asked for one.
        if ask(&fd, G_PARM, &mut parm).is_ok() && parm.capability & CAP_TIMEPERFRAME != 0 {
            parm.interval = [1000, (wanted.rate * 1000.0) as u32];
            let _ = ask(&fd, S_PARM, &mut parm);
        }
        let mode = Mode {
            format,
            width: pix.width,
            height: pix.height,
            rate: rate_of(parm.interval).unwrap_or(wanted.rate),
        };

        let mut asked = RequestBuffers {
            count: BUFFERS,
            kind: CAPTURE,
            memory: MEMORY_MMAP,
            ..zeroed()
        };
        ask(&fd, REQBUFS, &mut asked).map_err(|e| fails("its buffers", &e))?;
        let mut device = Self {
            buffers: Vec::new(),
            held: None,
            pix,
            mode,
            path: path.to_owned(),
            name,
            fd,
        };
        for index in 0..asked.count {
            let mut buffer = Buffer {
                index,
                kind: CAPTURE,
                memory: MEMORY_MMAP,
                ..zeroed()
            };
            ask(&device.fd, QUERYBUF, &mut buffer).map_err(|e| fails("a buffer", &e))?;
            let len = buffer.length as usize;
            // SAFETY: the driver filled the offset in, and maps `length` bytes there.
            let at = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    device.fd.as_raw_fd(),
                    libc::off_t::from(buffer.offset.offset),
                )
            };
            if at == libc::MAP_FAILED {
                return Err(fails("its memory", &io::Error::last_os_error()));
            }
            device.buffers.push(Mapped { at, len });
            device.give_back(index)?;
        }
        if device.buffers.len() < 2 {
            return Err(CameraError::Failed(format!("{path} has no buffers")));
        }
        let mut kind = CAPTURE as libc::c_int;
        ask(&device.fd, STREAMON, &mut kind).map_err(|e| fails("starting it", &e))?;
        Ok(device)
    }

    fn fails(&self, what: &str, error: &io::Error) -> CameraError {
        meaning(&self.path, what, error)
    }

    /// Lets the driver write into a buffer again.
    fn give_back(&self, index: u32) -> Result<(), CameraError> {
        let mut buffer = Buffer {
            index,
            kind: CAPTURE,
            memory: MEMORY_MMAP,
            ..zeroed()
        };
        ask(&self.fd, QBUF, &mut buffer).map_err(|e| self.fails("a buffer", &e))
    }

    /// The next buffer the driver has written, if one is there.
    fn written(&self) -> Result<Option<Buffer>, CameraError> {
        let mut buffer = Buffer {
            kind: CAPTURE,
            memory: MEMORY_MMAP,
            ..zeroed()
        };
        match ask(&self.fd, DQBUF, &mut buffer) {
            Ok(()) if (buffer.index as usize) < self.buffers.len() => Ok(Some(buffer)),
            Ok(()) => Err(CameraError::Failed(format!("{} is confused", self.path))),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(self.fails("a picture", &e)),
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
        if let Some(read) = self.held.take() {
            self.give_back(read)?;
        }
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one descriptor, which lives as long as this one does.
        if unsafe { libc::poll(&raw mut poll, 1, wait) } <= 0 {
            return Ok(None);
        }
        let mut newest: Option<Buffer> = None;
        for _ in 0..self.buffers.len() {
            let Some(buffer) = self.written()? else {
                break;
            };
            // What was cut short on its way from the camera is no picture.
            if buffer.flags & BUF_FLAG_ERROR != 0 || buffer.bytesused == 0 {
                self.give_back(buffer.index)?;
            } else if let Some(older) = newest.replace(buffer) {
                self.give_back(older.index)?;
            }
        }
        let Some(buffer) = newest else {
            // Ready without a picture is how a device that is gone looks.
            if poll.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                return Err(CameraError::Gone);
            }
            return Ok(None);
        };
        self.held = Some(buffer.index);
        let mapped = &self.buffers[buffer.index as usize];
        let len = mapped.len.min(buffer.bytesused as usize);
        // SAFETY: the memory is mapped for as long as `self` is, and the driver leaves it alone
        // until the buffer is given back, which needs `self` anew.
        let data = unsafe { std::slice::from_raw_parts(mapped.at.cast::<u8>(), len) };
        let (matrix, full_range) = color(&self.pix);
        Ok(Some(RawPicture {
            format: self.mode.format,
            width: self.mode.width,
            height: self.mode.height,
            stride: self.pix.bytesperline,
            matrix,
            full_range,
            data,
        }))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let mut kind = CAPTURE as libc::c_int;
        let _ = ask(&self.fd, STREAMOFF, &mut kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As `linux/videodev2.h` of a 64-bit kernel has them.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn the_requests_are_the_kernels() {
        let requests = [
            (QUERYCAP, 0x8068_5600),
            (ENUM_FMT, 0xc040_5602),
            (S_FMT, 0xc0d0_5605),
            (REQBUFS, 0xc014_5608),
            (QUERYBUF, 0xc058_5609),
            (QBUF, 0xc058_560f),
            (DQBUF, 0xc058_5611),
            (STREAMON, 0x4004_5612),
            (STREAMOFF, 0x4004_5613),
            (G_PARM, 0xc0cc_5615),
            (S_PARM, 0xc0cc_5616),
            (ENUM_FRAMESIZES, 0xc02c_564a),
            (ENUM_FRAMEINTERVALS, 0xc034_564b),
        ];
        for (ours, theirs) in requests {
            assert_eq!(ours, theirs, "{ours:#x} is not {theirs:#x}");
        }
    }

    #[test]
    fn a_range_of_sizes_is_stepped_through() {
        assert_eq!(step_to(1280, [16, 1920, 16]), 1280);
        assert_eq!(step_to(1280, [160, 640, 8]), 640);
        assert_eq!(step_to(720, [1080, 2160, 2]), 1080);
        assert_eq!(step_to(1280, [10, 5000, 100]), 1210);
        assert_eq!(step_to(720, [5, 0, 0]), 5, "a range that is none");
    }

    #[test]
    fn what_the_driver_says_of_its_colors_is_read() {
        let of = |colorspace, ycbcr_enc, quantization| {
            color(&PixFormat {
                colorspace,
                ycbcr_enc,
                quantization,
                ..zeroed::<Format>().pix
            })
        };
        assert_eq!(of(1, 0, 0), (Matrix::Bt601, false));
        assert_eq!(of(8, 0, 0), (Matrix::Bt601, false), "sRGB, as most are");
        assert_eq!(of(COLORSPACE_REC709, 0, 0), (Matrix::Bt709, false));
        assert_eq!(of(COLORSPACE_REC709, 1, 1), (Matrix::Bt601, true));
        assert_eq!(of(COLORSPACE_JPEG, 0, 0), (Matrix::Bt601, true));
    }

    #[test]
    fn a_failure_is_named_for_its_user() {
        let named = |code| meaning("/dev/video0", "x", &io::Error::from_raw_os_error(code));
        assert!(named(libc::EACCES).is_refusal());
        assert_eq!(named(libc::EBUSY), CameraError::Busy);
        assert_eq!(named(libc::ENODEV), CameraError::Gone);
        assert!(matches!(named(libc::EIO), CameraError::Failed(_)));
        let path = "/dev/video-that-is-not-there";
        let start = |path| Device::start(path, String::new(), Wish::default());
        assert!(matches!(start(path), Err(CameraError::Gone)));
        assert!(start("/dev/null").is_err());
    }
}
