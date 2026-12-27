/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A monitor through DXGI Desktop Duplication, where Windows.Graphics.Capture is missing or
//! refused.
//!
//! The duplication hands out the desktop's own surface and has no other until it is given back,
//! so each frame is copied on the GPU and given back at once: composition never waits for an
//! encode. It works on the monitor's own adapter alone, and ends with every mode change and
//! desktop switch.
//!
//! The surface comes as the monitor scans it and without the pointer, whose place and shape come
//! beside it. A turned monitor's is drawn upright, and the pointer over it where the picture is to
//! have one ([`Compose`]), as the picture is asked for: a pointer moves more often than frames are
//! coded.
//!
//! A duplication may begin with a black desktop: its first frame may hold the pointer alone, and a
//! monitor just switched on is black until its wallpaper is drawn. That is no picture yet
//! (`BLACK_FOR`).

use std::cell::Cell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION,
    DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
};
use windows::core::Interface;

use super::adapters::Gpu;
use super::draw::{Compose, texture};
use super::wait::Alarm;
use crate::capturer::duplicate::{Kind, Shape, Turn};
use crate::capturer::fit::Size;
use crate::capturer::{Area, Capturer, Facts, Lost, Payload, Picture};

/// How long the first frame of a new duplication is awaited.
const FIRST_FRAME: Duration = Duration::from_millis(100);

/// How long a desktop that is black from the start is waited out, after which that is what it
/// shows. Shorter than a capture waits for its first picture.
const BLACK_FOR: Duration = Duration::from_millis(1500);

/// The same where the stream has shown a picture: the desktop is drawn, and only the image a
/// duplication begins with may be black for nothing.
const BLACK_AGAIN_FOR: Duration = Duration::from_millis(250);

/// One duplicated output.
pub(super) struct Dda {
    gpu: Gpu,
    facts: Facts,
    /// The SDR white of an HDR desktop, and whether `facts` were handed out.
    white: Option<f32>,
    told: bool,
    duplication: IDXGIOutputDuplication,
    /// The newest desktop as the monitor scans it, the capture's own copy.
    copy: ID3D11Texture2D,
    /// The size of `copy`, and how it is turned.
    surface: Size,
    turn: Turn,
    pointer: Pointer,
    /// Draws the picture from `copy`, made the first time it takes that.
    compose: Option<Compose>,
    /// What `compose` drew is older than the desktop or the pointer.
    stale: Cell<bool>,
    /// When the desktop showed it; `None` before the first.
    captured_ns: Option<i64>,
    opened: Instant,
    black_for: Duration,
    /// `copy` holds a black desktop no picture was made of yet.
    black: bool,
    /// The picture changed without a frame of the desktop's.
    changed: bool,
    area: Area,
    alarm: Alarm,
}

/// The pointer on this monitor.
#[derive(Default)]
struct Pointer {
    /// The picture is to have it.
    drawn: bool,
    /// The system shows it here.
    visible: bool,
    /// Its top left, in the upright picture.
    place: (i32, i32),
    /// Its size; `None` before the system told its shape.
    size: Option<Size>,
}

impl Pointer {
    /// Where the picture has it, if it does.
    fn shown(&self) -> Option<((i32, i32), Size)> {
        self.size
            .filter(|_| self.drawn && self.visible)
            .map(|size| (self.place, size))
    }
}

/// How far a surface scanned at `rotation` is turned to stand upright.
fn turn_of(rotation: DXGI_MODE_ROTATION) -> Turn {
    match rotation {
        r if r == DXGI_MODE_ROTATION_ROTATE90 => Turn::Quarter,
        r if r == DXGI_MODE_ROTATION_ROTATE180 => Turn::Half,
        r if r == DXGI_MODE_ROTATION_ROTATE270 => Turn::ThreeQuarters,
        _ => Turn::None,
    }
}

/// Why a call to the duplication ends it.
fn lost(gpu: &Gpu, what: &str, e: &windows::core::Error) -> Lost {
    let device = matches!(
        e.code(),
        DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
    ) || gpu.standing().is_err();
    let reason = if e.code() == DXGI_ERROR_ACCESS_LOST {
        "the display's mode or the desktop changed".into()
    } else {
        format!("{what}: {e}")
    };
    Lost { device, reason }
}

/// Whether an acquired frame shows a new desktop: one that says when it was presented does, and
/// the `first` of a duplication does without, which on a still desktop comes with no time and is
/// the only one there is until something changes.
fn shows_desktop(first: bool, presented: i64) -> bool {
    first || presented != 0
}

/// Every how manieth row is looked at for something that shows: a taskbar is higher.
const ROWS: usize = 8;

/// Whether no pixel of `row`, each `pixel` bytes with the alpha last, has any color.
fn is_black(row: &[u8], pixel: usize) -> bool {
    row.chunks_exact(pixel)
        .all(|p| p[..pixel / 4 * 3].iter().all(|&byte| byte == 0))
}

impl Dda {
    /// Duplicate `output`, whose adapter `gpu` is on, in linear floats where `white` tells an HDR
    /// desktop's SDR white, the pointer in the picture where `cursor`. Where the system gives
    /// floats to no one, it maps the picture to 8 bits itself. `shown` says that the stream has
    /// had a picture before.
    pub fn open(
        gpu: &Gpu,
        output: &IDXGIOutput,
        white: Option<f32>,
        cursor: bool,
        shown: bool,
    ) -> Result<Self, String> {
        let refused = |e: windows::core::Error| format!("the output cannot be duplicated: {e}");
        let formats: &[_] = if white.is_some() {
            &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]
        } else {
            &[DXGI_FORMAT_B8G8R8A8_UNORM]
        };
        // SAFETY: the calls ask the output for a duplication and its description.
        let (duplication, desc) = unsafe {
            let duplication = output
                .cast::<IDXGIOutput5>()
                .and_then(|output| output.DuplicateOutput1(&gpu.device, 0, formats))
                .or_else(|_| {
                    output
                        .cast::<IDXGIOutput1>()
                        .and_then(|output| output.DuplicateOutput(&gpu.device))
                })
                .map_err(refused)?;
            let desc = duplication.GetDesc();
            (duplication, desc)
        };
        let turn = turn_of(desc.Rotation);
        let upright = if turn == Turn::None {
            Size {
                width: desc.ModeDesc.Width,
                height: desc.ModeDesc.Height,
            }
        } else {
            // SAFETY: the call fills the description it returns.
            let place = unsafe { output.GetDesc() }
                .map_err(refused)?
                .DesktopCoordinates;
            Size {
                width: (place.right - place.left).max(0) as u32,
                height: (place.bottom - place.top).max(0) as u32,
            }
        };
        let surface = turn.upright(upright);
        let copy = texture(
            &gpu.device,
            surface,
            desc.ModeDesc.Format,
            D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
        )?;
        let mut dda = Self {
            gpu: gpu.clone(),
            facts: Facts {
                path: "Desktop Duplication",
                width: upright.width,
                height: upright.height,
                hdr_white: white.filter(|_| desc.ModeDesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT),
            },
            white,
            told: false,
            duplication,
            copy,
            surface,
            turn,
            pointer: Pointer {
                drawn: cursor,
                ..Default::default()
            },
            compose: None,
            stale: Cell::new(true),
            captured_ns: None,
            opened: Instant::now(),
            black_for: if shown { BLACK_AGAIN_FOR } else { BLACK_FOR },
            black: false,
            changed: false,
            area: Area::default(),
            alarm: Alarm::new()?,
        };
        // The desktop as it stands is there at once and tells what the frames are like. A
        // duplication lost already says so again when it is polled.
        dda.changed = dda.poll(FIRST_FRAME).unwrap_or(false);
        dda.told = true;
        if turn != Turn::None {
            dda.compose()?;
        }
        Ok(dda)
    }

    /// Note where the acquired frame differs from the one before it.
    fn note(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        let room = info.TotalMetadataBufferSize as usize;
        if room == 0 {
            self.area.add_unknown();
            return;
        }
        let mut moved =
            vec![DXGI_OUTDUPL_MOVE_RECT::default(); room / size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1];
        let mut dirty = vec![RECT::default(); room / size_of::<RECT>() + 1];
        let (mut moved_bytes, mut dirty_bytes) = (0, 0);
        // SAFETY: each call writes no more than the bytes it is told there is room for.
        let told = unsafe {
            self.duplication
                .GetFrameMoveRects(
                    size_of_val(&moved[..]) as u32,
                    moved.as_mut_ptr(),
                    &mut moved_bytes,
                )
                .and_then(|()| {
                    self.duplication.GetFrameDirtyRects(
                        size_of_val(&dirty[..]) as u32,
                        dirty.as_mut_ptr(),
                        &mut dirty_bytes,
                    )
                })
        };
        if told.is_err() {
            self.area.add_unknown();
            return;
        }
        moved.truncate(moved_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>());
        dirty.truncate(dirty_bytes as usize / size_of::<RECT>());
        for r in moved.iter().map(|m| &m.DestinationRect).chain(&dirty) {
            let place = (r.left, r.top, r.right - r.left, r.bottom - r.top);
            let (x, y, width, height) = self.turn.place(self.surface, place);
            self.area.add(x, y, width, height);
        }
    }

    /// The picture changes where it has the pointer now.
    fn note_pointer(&mut self) {
        let Some(((x, y), size)) = self.pointer.shown() else {
            return;
        };
        let (right, bottom) = (
            (x + size.width as i32).min(self.facts.width as i32),
            (y + size.height as i32).min(self.facts.height as i32),
        );
        let (x, y) = (x.max(0), y.max(0));
        self.area.add(x, y, right - x, bottom - y);
        self.stale.set(true);
        self.changed = true;
    }

    /// Follow the pointer to where the acquired frame has it, and to what it looks like there.
    fn follow_pointer(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Result<(), String> {
        if info.LastMouseUpdateTime == 0 {
            return Ok(());
        }
        let (visible, at) = (
            info.PointerPosition.Visible.as_bool(),
            info.PointerPosition.Position,
        );
        let moved = (visible, (at.x, at.y)) != (self.pointer.visible, self.pointer.place);
        if !moved && info.PointerShapeBufferSize == 0 {
            return Ok(());
        }
        self.note_pointer();
        (self.pointer.visible, self.pointer.place) = (visible, (at.x, at.y));
        let read = if info.PointerShapeBufferSize == 0 {
            Ok(())
        } else {
            self.read_shape(info.PointerShapeBufferSize)
        };
        self.note_pointer();
        read
    }

    /// Take the pointer's new shape, `bytes` long, from the acquired frame.
    fn read_shape(&mut self, bytes: u32) -> Result<(), String> {
        self.pointer.size = None;
        let mut data = vec![0u8; bytes as usize];
        let (mut told, mut info) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
        // SAFETY: the call writes no more than the bytes it is told there is room for.
        unsafe {
            self.duplication.GetFramePointerShape(
                bytes,
                data.as_mut_ptr().cast(),
                &mut told,
                &mut info,
            )
        }
        .map_err(|e| format!("the pointer's shape cannot be read: {e}"))?;
        let is = |kind: i32| info.Type == kind as u32;
        let (kind, rows) = if is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0) {
            (Kind::Monochrome, info.Height / 2)
        } else if is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0) {
            (Kind::Color, info.Height)
        } else if is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0) {
            (Kind::Masked, info.Height)
        } else {
            return Err(format!("the pointer's shape is of kind {}", info.Type));
        };
        let shape = Shape::read(kind, (info.Width, rows), info.Pitch as usize, &data)
            .ok_or("the pointer's shape is shorter than it says")?;
        self.compose()?.shape(&shape)?;
        self.pointer.size = Some(shape.size);
        Ok(())
    }

    /// What draws the picture.
    fn compose(&mut self) -> Result<&mut Compose, String> {
        if self.compose.is_none() {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: the call fills the description.
            unsafe { self.copy.GetDesc(&mut desc) };
            self.compose = Some(Compose::new(
                &self.gpu,
                Size {
                    width: self.facts.width,
                    height: self.facts.height,
                },
                self.turn,
                desc.Format,
                self.facts.hdr_white,
            )?);
        }
        self.compose
            .as_mut()
            .ok_or_else(|| "nothing draws the picture".into())
    }

    /// The newest picture: the desktop's copy where that is one, else what is drawn from it.
    fn shown(&self) -> &ID3D11Texture2D {
        let pointer = self.pointer.shown().map(|(place, _)| place);
        let Some(compose) = &self.compose else {
            return &self.copy;
        };
        if self.turn == Turn::None && pointer.is_none() {
            return &self.copy;
        }
        if self.stale.replace(false)
            && let Err(e) = compose.draw(&self.copy, pointer)
        {
            crate::log::debug!("[Windows] The duplicated desktop is not drawn: {e}.");
        }
        compose.target()
    }

    /// Have the copy in `format`, in which the frames come: the duplication's description tells the
    /// format the desktop is scanned out in, which the system may have converted, and a copy
    /// between two formats copies nothing, without an error.
    ///
    /// # Errors
    /// The picture was linear and is no longer, or the other way round, once its facts are told.
    fn remake(&mut self, format: DXGI_FORMAT, before: DXGI_FORMAT) -> Result<(), String> {
        let hdr_white = self
            .white
            .filter(|_| format == DXGI_FORMAT_R16G16B16A16_FLOAT);
        if self.told && hdr_white != self.facts.hdr_white {
            return Err(format!(
                "the desktop came in format {}, not {}",
                format.0, before.0
            ));
        }
        self.copy = texture(
            &self.gpu.device,
            self.surface,
            format,
            D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
        )?;
        self.facts.hdr_white = hdr_white;
        self.compose = None;
        Ok(())
    }

    /// Whether nothing at all shows in the copy, which `desc` describes.
    fn is_black(&self, desc: D3D11_TEXTURE2D_DESC) -> windows::core::Result<bool> {
        let desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            MiscFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let mut texture = None;
        // SAFETY: the call reads the description and writes the object.
        unsafe {
            self.gpu
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
        }?;
        let Some(texture) = texture else {
            return Ok(false);
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the two textures have one size and format.
        unsafe {
            self.gpu.context.CopyResource(&texture, &self.copy);
            self.gpu
                .context
                .Map(&texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }?;
        let pixel = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            8
        } else {
            4
        };
        let row = desc.Width as usize * pixel;
        let black = (0..desc.Height as usize).step_by(ROWS).all(|y| {
            // SAFETY: the row lies inside the mapping, which stands until it is given back below.
            is_black(
                unsafe {
                    std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                        row,
                    )
                },
                pixel,
            )
        });
        // SAFETY: mapped above, and no slice of it is left.
        unsafe { self.gpu.context.Unmap(&texture, 0) };
        Ok(black)
    }

    /// Copy the acquired frame, unless only the pointer moved in it, or it is black and may be so
    /// for not being drawn yet.
    ///
    /// # Errors
    /// It has another size than the duplication said, or [`Self::remake`] fails.
    fn take(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        desktop: Option<ID3D11Texture2D>,
    ) -> Result<bool, String> {
        let shows = shows_desktop(self.captured_ns.is_none(), info.LastPresentTime);
        let Some(desktop) = desktop.filter(|_| shows) else {
            return Ok(false);
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the call fills the description.
        unsafe { desktop.GetDesc(&mut desc) };
        let Size { width, height } = self.surface;
        if (desc.Width, desc.Height) != (width, height) {
            return Err(format!(
                "the desktop came at {}x{}, not {width}x{height}",
                desc.Width, desc.Height
            ));
        }
        let mut copy = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: as above.
        unsafe { self.copy.GetDesc(&mut copy) };
        if desc.Format != copy.Format {
            self.remake(desc.Format, copy.Format)?;
        }
        if self.captured_ns.is_none() {
            self.area.add_unknown();
        }
        self.note(info);
        self.stale.set(true);
        // SAFETY: the two textures have one size and one format.
        unsafe { self.gpu.context.CopyResource(&self.copy, &desktop) };
        if self.captured_ns.is_none() && self.opened.elapsed() < self.black_for {
            self.black = self.is_black(desc).unwrap_or(false);
            if self.black {
                return Ok(false);
            }
        }
        self.captured_ns = Some(match info.LastPresentTime {
            0 => crate::clock::now_ns(),
            shown => crate::clock::from_counter(shown),
        });
        Ok(true)
    }
}

impl Capturer for Dda {
    fn facts(&self) -> &Facts {
        &self.facts
    }

    fn poll(&mut self, wait: Duration) -> Result<bool, Lost> {
        if std::mem::take(&mut self.changed) && self.captured_ns.is_some() {
            return Ok(true);
        }
        if self.black && self.opened.elapsed() >= self.black_for {
            self.black = false;
            self.captured_ns = Some(crate::clock::now_ns());
            return Ok(true);
        }
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            // SAFETY: the call writes the two it is handed; the frame is given back below.
            let acquired = unsafe {
                self.duplication
                    .AcquireNextFrame(left.as_millis() as u32, &mut info, &mut resource)
            };
            match acquired {
                Ok(()) => {
                    let taken = self.take(&info, resource.and_then(|r| r.cast().ok()));
                    let followed = self.follow_pointer(&info);
                    // SAFETY: the frame acquired above, whose copy is on its way.
                    unsafe { self.duplication.ReleaseFrame() }
                        .map_err(|e| lost(&self.gpu, "ReleaseFrame", &e))?;
                    let taken = taken.map_err(Lost::source)?;
                    if let Err(e) = followed {
                        crate::log::debug!("[Windows] {e}.");
                    }
                    if std::mem::take(&mut self.changed) && !taken && self.captured_ns.is_some() {
                        self.captured_ns =
                            Some(crate::clock::from_counter(info.LastMouseUpdateTime));
                        return Ok(true);
                    }
                    if taken {
                        return Ok(true);
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    // The duplication waits whole milliseconds; the rest is slept.
                    let left = until.saturating_duration_since(Instant::now());
                    if left < Duration::from_millis(1) {
                        if !left.is_zero() {
                            self.alarm.wait(None, left);
                        }
                        return Ok(false);
                    }
                }
                Err(e) => return Err(lost(&self.gpu, "AcquireNextFrame", &e)),
            }
            if Instant::now() >= until {
                return Ok(false);
            }
        }
    }

    fn picture(&self) -> Option<Picture<'_>> {
        Some(Picture {
            payload: Payload::Texture(self.shown()),
            changed: self.area.changed(),
            captured_ns: self.captured_ns?,
        })
    }

    fn coded(&mut self) {
        self.area.clear();
    }

    fn show_cursor(&mut self, shown: bool) {
        self.note_pointer();
        self.pointer.drawn = shown;
        self.note_pointer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first frame is the desktop as it stands, whether or not it says when it was presented;
    /// after it, one without a time moved the pointer alone.
    #[test]
    fn the_first_frame_of_a_still_desktop_is_kept() {
        assert!(shows_desktop(true, 0));
        assert!(shows_desktop(true, 7));
        assert!(shows_desktop(false, 7));
        assert!(!shows_desktop(false, 0));
    }

    /// The alpha says nothing, and the least color anywhere does, in 8 bits and in floats.
    #[test]
    fn a_black_row_has_no_color() {
        let mut row = [0, 0, 0, 255].repeat(5);
        assert!(is_black(&row, 4));
        row[18] = 1;
        assert!(!is_black(&row, 4));
        let mut row = [0, 0, 0, 0, 0, 0, 0, 0x3c].repeat(5);
        assert!(is_black(&row, 8));
        row[37] = 1;
        assert!(!is_black(&row, 8));
    }
}
