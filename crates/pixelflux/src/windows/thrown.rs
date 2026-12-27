/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A function of the system's that can throw a C++ exception out of the call, though it returns an
//! `HRESULT`. Rust has nothing that catches one, and the process ends with it.

use std::arch::global_asm;
use std::ffi::c_void;

use windows::Win32::Foundation::RPC_E_SERVERFAULT;
use windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS;
use windows::core::HRESULT;

/// The code of an exception that C++ throws.
const THROWN: u32 = 0xE06D_7363;

unsafe extern "C" {
    /// What `call` returns for its four arguments, or `RPC_E_SERVERFAULT` where it throws.
    ///
    /// # Safety
    /// `call` is a function that takes these arguments.
    #[link_name = "pixelflux_thrown_or"]
    pub(super) fn thrown_or(
        first: *const c_void,
        second: *const c_void,
        third: *const c_void,
        fourth: *const c_void,
        call: *const c_void,
    ) -> HRESULT;

    /// The system's handler for a function with a table of guarded places.
    fn __C_specific_handler();
}

/// Whether an exception is one that C++ threw. Any other, such as a fault of memory, goes on.
unsafe extern "C" fn is_thrown(raised: *const EXCEPTION_POINTERS, _frame: *const c_void) -> i32 {
    // SAFETY: the system asks about an exception that is there.
    let code = unsafe { (*(*raised).ExceptionRecord).ExceptionCode };
    i32::from(code.0 == THROWN as i32)
}

// The table has one guarded place, from label 2 to label 3, which goes on at label 4 where the filter
// takes the exception.
global_asm!(
    ".globl pixelflux_thrown_or",
    ".def pixelflux_thrown_or",
    ".scl 2",
    ".type 32",
    ".endef",
    ".seh_proc pixelflux_thrown_or",
    "pixelflux_thrown_or:",
    "sub rsp, 40",
    ".seh_stackalloc 40",
    ".seh_endprologue",
    "2:",
    "call qword ptr [rsp + 80]",
    "nop",
    "3:",
    "add rsp, 40",
    "ret",
    "4:",
    "mov eax, {answer}",
    "jmp 3b",
    ".seh_handler {handler}, @except",
    ".seh_handlerdata",
    ".long 1",
    ".long 2b@IMGREL, 3b@IMGREL, {filter}@IMGREL, 4b@IMGREL",
    ".text",
    ".seh_endproc",
    answer = const RPC_E_SERVERFAULT.0,
    handler = sym __C_specific_handler,
    filter = sym is_thrown,
);

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "system" {
        fn RaiseException();
    }

    #[test]
    fn a_thrown_exception_is_an_error() {
        let code = std::ptr::without_provenance(THROWN as usize);
        let none = std::ptr::null();
        // SAFETY: the function raises its first argument, with no flags and no arguments of its own.
        let answer = unsafe { thrown_or(code, none, none, none, RaiseException as *const c_void) };
        assert_eq!(answer, RPC_E_SERVERFAULT);
    }
}
