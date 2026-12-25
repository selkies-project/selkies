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
//! encode. It works on the monitor's own adapter alone, ends with every mode change and desktop
//! switch, and leaves the pointer out of the picture.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, IDXGIOutput,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
};
use windows::core::Interface;

use super::adapters::Gpu;
use super::draw::texture;
use super::wait::Alarm;
use crate::capturer::fit::Size;
use crate::capturer::{Area, Capturer, Facts, Lost, Payload, Picture};

/// One duplicated output.
pub(super) struct Dda {
    gpu: Gpu,
    facts: Facts,
    duplication: IDXGIOutputDuplication,
    /// The newest picture, the capture's own copy.
    copy: ID3D11Texture2D,
    /// When the desktop showed it; `None` before the first.
    captured_ns: Option<i64>,
    area: Area,
    alarm: Alarm,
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

impl Dda {
    /// Duplicate `output`, whose adapter `gpu` is on, in linear floats where `white` tells an HDR
    /// desktop's SDR white. Where the system gives floats to no one, it maps the picture to 8
    /// bits itself.
    pub fn open(gpu: &Gpu, output: &IDXGIOutput, white: Option<f32>) -> Result<Self, String> {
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
        if !matches!(
            desc.Rotation,
            DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
        ) {
            return Err("the monitor is rotated, and the duplication is not".into());
        }
        let size = Size {
            width: desc.ModeDesc.Width,
            height: desc.ModeDesc.Height,
        };
        let copy = texture(
            &gpu.device,
            size,
            desc.ModeDesc.Format,
            D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET,
        )?;
        Ok(Self {
            gpu: gpu.clone(),
            facts: Facts {
                path: "Desktop Duplication",
                width: size.width,
                height: size.height,
                hdr_white: white.filter(|_| desc.ModeDesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT),
            },
            duplication,
            copy,
            captured_ns: None,
            area: Area::default(),
            alarm: Alarm::new()?,
        })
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
            self.area
                .add(r.left, r.top, r.right - r.left, r.bottom - r.top);
        }
    }

    /// Copy the acquired frame, unless only the pointer moved in it.
    fn take(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO, desktop: Option<ID3D11Texture2D>) -> bool {
        let shows = shows_desktop(self.captured_ns.is_none(), info.LastPresentTime);
        let Some(desktop) = desktop.filter(|_| shows) else {
            return false;
        };
        if self.captured_ns.is_none() {
            self.area.add_unknown();
        }
        self.note(info);
        // SAFETY: the two textures have the duplication's size and format.
        unsafe { self.gpu.context.CopyResource(&self.copy, &desktop) };
        self.captured_ns = Some(match info.LastPresentTime {
            0 => crate::clock::now_ns(),
            shown => crate::clock::from_counter(shown),
        });
        true
    }
}

impl Capturer for Dda {
    fn facts(&self) -> &Facts {
        &self.facts
    }

    fn poll(&mut self, wait: Duration) -> Result<bool, Lost> {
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
                    // SAFETY: the frame acquired above, whose copy is on its way.
                    unsafe { self.duplication.ReleaseFrame() }
                        .map_err(|e| lost(&self.gpu, "ReleaseFrame", &e))?;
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
            payload: Payload::Texture(&self.copy),
            changed: self.area.changed(),
            captured_ns: self.captured_ns?,
        })
    }

    fn coded(&mut self) {
        self.area.clear();
    }

    fn show_cursor(&mut self, shown: bool) {
        if shown {
            eprintln!("[Windows] Desktop Duplication leaves the pointer out of the picture.");
        }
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
}
