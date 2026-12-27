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
    /// What was told. It is told only until the reset is over, and the context is lost for good.
    told: Option<u32>,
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
            told: None,
        }
    }

    /// Says that the card was reset, where that is known. The context has to be current.
    pub fn check(&mut self) -> Result<(), String> {
        let is_due = self.told.is_none() && self.asked.elapsed() >= ASK;
        if let Some(status) = self.status.filter(|_| is_due) {
            self.asked = Instant::now();
            // SAFETY: the context the call is of is current.
            self.told = Some(unsafe { status() }).filter(|told| *told != glow::NO_ERROR);
        }
        self.told.map_or(Ok(()), |why| {
            Err(format!("the graphics card was reset ({why:#x})"))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    static SAYS: AtomicU32 = AtomicU32::new(glow::NO_ERROR);

    extern "system" fn says() -> u32 {
        SAYS.load(Ordering::Relaxed)
    }

    #[test]
    fn a_context_that_was_lost_stays_so_when_the_reset_is_over() {
        let long_ago = Instant::now().checked_sub(ASK).expect("a while ago");
        let mut reset = Reset {
            status: Some(says),
            asked: long_ago,
            told: None,
        };
        assert_eq!(reset.check(), Ok(()));
        SAYS.store(glow::INNOCENT_CONTEXT_RESET, Ordering::Relaxed);
        assert_eq!(reset.check(), Ok(()), "it is not asked at every frame");
        reset.asked = long_ago;
        assert!(reset.check().is_err());
        SAYS.store(glow::NO_ERROR, Ordering::Relaxed);
        reset.asked = long_ago;
        assert!(
            reset.check().is_err(),
            "the card is back, the context is not"
        );
    }
}
