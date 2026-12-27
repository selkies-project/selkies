/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Windows backend: a monitor captured as Direct3D 11 textures, which the adapter's encoder
//! codes without a pixel of them read into memory, through NVENC on an NVIDIA adapter and Media
//! Foundation on any other. The software encoders read them from memory.
//!
//! | Module | Purpose |
//! |--------|---------|
//! | `capture` | [`ScreenCapture`], the handle a consumer holds |
//! | `run` | The thread of one capture, from its start to its stop |
//! | `source` | One open capture of a monitor: which way in, on which adapter |
//! | `wgc`, `dda`, `gdi` | The ways in, each a `capturer::Capturer` |
//! | `secure` | The desktop Windows keeps for itself, captured by another process |
//! | `stage`, `draw` | A texture on its way to the encoder: scaled, mapped to 8 bits, read back |
//! | `adapters`, `monitors` | What the machine has |
//! | `awake` | The machine kept up while it streams |
//! | `cursor` | The pointer's image as it changes |
//! | `recording` | The recorder's commands (`recorder`) |
//! | `thrown` | A call of the system's that can throw a C++ exception |
//! | `urgency` | What the process asks of the system's schedulers while it captures |
//! | `wait` | Waits finer than the system's tick |

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};

pub(crate) mod adapters;
pub(crate) mod awake;
mod capture;
mod cursor;
mod dda;
mod draw;
pub(crate) mod gdi;
pub(crate) mod monitors;
mod recording;
mod run;
pub mod secure;
mod source;
mod stage;
mod thrown;
mod urgency;
mod wait;
mod wgc;

pub use adapters::gpu_present;
pub(crate) use adapters::{open_media_foundation, open_texture_encoder, probe as probe_adapter};
pub use capture::{ScreenCapture, screenshot_png, shutdown};
pub(crate) use draw::texture;
pub use monitors::{Display, OutputDesc, displays};
pub use recording::{recording_status, start_recording, start_recording_screens, stop_recording};
pub use wgc::known;

/// The text of a structure's fixed field, up to its first zero.
pub(crate) fn text(field: &[u16]) -> String {
    let end = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    String::from_utf16_lossy(&field[..end])
}

/// Multithreaded COM for the calling thread until the guard drops. A thread that already has
/// another apartment keeps it.
struct Apartment {
    entered: bool,
}

impl Apartment {
    fn enter() -> Self {
        // SAFETY: balanced by `Drop` where it took.
        let entered = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { entered }
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.entered {
            // SAFETY: entered on this thread, which the guard never leaves.
            unsafe { CoUninitialize() };
        }
    }
}

/// The desktop in the monitors' own pixels for the calling thread until the guard drops, whatever
/// scale the process is told of.
pub(crate) struct Physical(DPI_AWARENESS_CONTEXT);

impl Physical {
    pub(crate) fn enter() -> Self {
        // SAFETY: a setting of the calling thread's, put back by `Drop`.
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for Physical {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: the context this thread had.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}
