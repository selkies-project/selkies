/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Whether the graphics card was reset, by a fault of any program's or as its driver was renewed.
//!
//! What a program had on the card is gone then, and OpenGL goes on without a word: the calls
//! succeed, and nothing comes to the screen. A context that was made to be told is asked.

use std::ffi::{CStr, c_void};
use std::time::{Duration, Instant};

use glow::HasContext as _;

/// How often it is asked: some drivers ask the kernel for it.
const ASK: Duration = Duration::from_millis(500);

/// What OpenGL calls what a context does at a reset, and that it is lost then.
const STRATEGY: u32 = 0x8256;
const LOSES_CONTEXT: i32 = 0x8252;

type Status = unsafe extern "system" fn() -> u32;

/// What asks.
pub struct Reset {
    status: Option<Status>,
    asked: Instant,
}

impl Reset {
    /// `find` finds the calls of `gl`, whose context is current.
    pub fn of(gl: &glow::Context, find: impl Fn(&CStr) -> *const c_void) -> Self {
        let known = gl.supported_extensions();
        let name = if known.contains("GL_KHR_robustness") {
            Some(c"glGetGraphicsResetStatus")
        } else if known.contains("GL_ARB_robustness") {
            Some(c"glGetGraphicsResetStatusARB")
        } else {
            None
        };
        // SAFETY: the context is current, and one of these extensions knows the parameter.
        let is_told = name.is_some() && unsafe { gl.get_parameter_i32(STRATEGY) } == LOSES_CONTEXT;
        let call = name.filter(|_| is_told).map(find);
        // SAFETY: the extension has this call, which takes nothing and returns a number.
        let status = call
            .filter(|call| !call.is_null())
            .map(|call| unsafe { std::mem::transmute::<*const c_void, Status>(call) });
        Self {
            status,
            asked: Instant::now(),
        }
    }

    /// Says that the card was reset, where that is known. The context has to be current.
    pub fn check(&mut self) -> Result<(), String> {
        let Some(status) = self.status.filter(|_| self.asked.elapsed() >= ASK) else {
            return Ok(());
        };
        self.asked = Instant::now();
        // SAFETY: the context the call is of is current.
        match unsafe { status() } {
            glow::NO_ERROR => Ok(()),
            why => Err(format!("the graphics card was reset ({why:#x})")),
        }
    }
}
