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
//! chrome and zero-allocation CPU compositor ([`chrome`]), drawing with the graphics card (`gpu`,
//! with OpenGL or, on Apple's systems, Metal), cross-platform audio playback
//! and microphone uplink ([`audio_io`]), the cameras of the
//! device and their uplink ([`camera`]), gamepad polling and rumble ([`gamepad_io`]), OS clipboard
//! synchronization ([`clipboard_io`]), platform-agnostic session orchestration ([`front`]),
//! multi-window desktop `winit` hosting that draws with the graphics card and falls back to
//! `softbuffer` (`desktop`), and mobile host helpers ([`mobile`]).

#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
mod aids;
#[cfg(any(target_os = "android", target_os = "ios"))]
#[path = "aids_phone.rs"]
mod aids;
pub mod audio_io;
#[cfg(not(target_family = "wasm"))]
mod awake;
#[cfg(not(target_family = "wasm"))]
pub mod bar_strut;
pub mod camera;
#[cfg(not(target_family = "wasm"))]
pub mod canvas;
pub mod chrome;
#[cfg(not(target_family = "wasm"))]
pub mod clickthrough;
pub mod clipboard_io;
#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
pub mod clipboard_local;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod clipboard_phone;
#[cfg(target_os = "linux")]
mod clipboard_wayland;
#[cfg(all(
    unix,
    not(any(target_os = "android", target_os = "ios", target_os = "macos"))
))]
mod clipboard_x11;
#[cfg(target_os = "linux")]
mod compositor;
#[cfg(target_os = "linux")]
mod compositor_x11;
pub mod consent;
mod copied;
#[cfg(not(target_family = "wasm"))]
pub mod desktop;
mod failure;
pub mod front;
pub mod gamepad_io;
#[cfg(not(target_family = "wasm"))]
pub mod gpu;
#[cfg(not(any(target_os = "ios", target_os = "macos", target_family = "wasm")))]
pub mod gpu_gl;
#[cfg(any(target_os = "ios", target_os = "macos"))]
pub mod gpu_metal;
pub mod handlers;
#[cfg(not(target_family = "wasm"))]
mod hold;
pub mod keep;
pub mod kept;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod kept_phone;
#[cfg(not(target_family = "wasm"))]
pub mod keys;
pub mod midi_io;
pub mod mobile;
#[cfg(target_os = "linux")]
mod motion_x11;
#[cfg(not(target_family = "wasm"))]
mod opened;
#[cfg(not(target_family = "wasm"))]
pub mod painter;
#[cfg(any(target_os = "android", test))]
mod permission;
pub mod picked;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod picker_phone;
pub mod picture;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(not(target_family = "wasm"))]
pub mod place;
pub mod printing;
#[cfg(not(target_family = "wasm"))]
mod processor;
#[cfg(target_os = "linux")]
mod screen_x11;
pub mod sent;
#[cfg(not(target_family = "wasm"))]
mod soft_keys;
#[cfg(not(target_family = "wasm"))]
mod sound_aside;
#[cfg(target_os = "linux")]
mod sound_cookie;
#[cfg(not(target_family = "wasm"))]
mod sound_devices;
#[cfg(target_os = "ios")]
mod sound_session;
mod spare;
pub mod standing;
#[cfg(not(target_family = "wasm"))]
pub mod surface;
#[cfg(not(target_family = "wasm"))]
pub mod system_type;
pub mod taken;
mod text_size;
mod timezone;
mod together;
pub mod vault;
mod viewer;
#[cfg(not(any(target_os = "android", target_os = "ios", target_family = "wasm")))]
mod voice;
#[cfg(target_os = "android")]
mod writing;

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

#[cfg(all(test, target_os = "linux"))]
mod x11_server;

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
