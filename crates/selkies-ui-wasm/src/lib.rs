/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! WebAssembly ABI bridge for `selkies-ui`.
//!
//! Phase 0 skeleton: exposes a minimal C-ABI version probe so the crate compiles as both a
//! `cdylib` and an `rlib` while the browser bridge and canvas bindings are built out.

use selkies_ui::contract::UI_ABI_VERSION;

/// The current C-ABI version exported by the `selkies-ui-wasm` module.
pub const ABI_VERSION: u32 = UI_ABI_VERSION;

/// Returns the ABI version implemented by this WebAssembly bridge.
#[unsafe(no_mangle)]
pub extern "C" fn selkies_ui_abi_version() -> u32 {
    ABI_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_version_matches_constant() {
        assert_eq!(selkies_ui_abi_version(), ABI_VERSION);
    }
}
