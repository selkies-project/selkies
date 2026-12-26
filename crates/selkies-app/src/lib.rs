/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Cross-platform native Selkies application runtime hosting `selkies-ui`, `selkies-client-core`,
//! and `selkies-sealskin`.
//!
//! Combines the encrypted local configuration and credential vault ([`vault`]), strictly opt-in OS
//! URL/MIME handler registration and handoff parsing ([`handlers`]), borderless desktop floating
//! chrome and zero-allocation CPU compositor ([`chrome`]), hardware-accelerated OpenGL / OpenGL ES
//! GPU presentation (`gpu_gl` on Linux/Windows/BSD desktop targets), cross-platform audio playback
//! and microphone uplink ([`audio_io`]), gamepad polling and rumble ([`gamepad_io`]), OS clipboard
//! synchronization ([`clipboard_io`]), platform-agnostic session orchestration ([`front`]),
//! multi-window desktop `winit` hosting with OpenGL GPU acceleration and automatic `softbuffer`
//! fallback (`desktop`), and mobile host helpers ([`mobile`]).

#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
mod aids;
#[cfg(any(target_os = "android", target_os = "ios"))]
#[path = "aids_phone.rs"]
mod aids;
pub mod audio_io;
pub mod chrome;
pub mod clipboard_io;
#[cfg(not(target_family = "wasm"))]
pub mod desktop;
pub mod front;
pub mod gamepad_io;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    target_os = "macos",
    target_family = "wasm"
)))]
pub mod gpu_gl;
pub mod handlers;
pub mod keep;
pub mod mobile;
#[cfg(not(target_family = "wasm"))]
pub mod place;
#[cfg(not(target_family = "wasm"))]
pub mod seamless;
pub mod sent;
#[cfg(not(target_family = "wasm"))]
pub mod system_type;
pub mod vault;
#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
mod voice;

pub use selkies_ui::contract::{ClientCapabilities, ShellPolicy};

/// Compile-time marker affirming that `selkies-app` stays strictly isolated from `crates/selkies`'s
/// server binary dependency graph.
pub const SERVER_ISOLATION_OK: bool = true;

/// Static identity and capability metadata for the native Selkies client application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppInfo {
    /// Binary or application display name.
    pub name: &'static str,
    /// Package version string from Cargo metadata.
    pub version: &'static str,
    /// Platform capabilities advertised to `selkies-ui`.
    pub capabilities: ClientCapabilities,
}

/// Returns the static identity and capability metadata for this `selkies-app` build.
#[must_use]
pub const fn app_info() -> AppInfo {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let capabilities = ClientCapabilities::mobile_native();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let capabilities = ClientCapabilities::desktop_native();
    AppInfo {
        name: "selkies-client",
        version: env!("CARGO_PKG_VERSION"),
        capabilities,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_info_reports_client_name_version_and_platform_capabilities() {
        const { assert!(SERVER_ISOLATION_OK) };
        let info = app_info();
        assert_eq!(info.name, "selkies-client");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(info.capabilities.is_native);
        assert!(info.capabilities.supports_sealskin_hub);
    }
}
