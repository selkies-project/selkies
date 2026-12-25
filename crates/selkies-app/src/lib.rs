/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native client application shell hosting `selkies-ui`.
//!
//! Phase 0 skeleton: exposes application identity metadata and will integrate platform windowing,
//! event dispatch, and GPU surface presentation around the shared pure-Rust UI.

pub use selkies_ui::contract::{ClientCapabilities, ShellPolicy};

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
        let info = app_info();
        assert_eq!(info.name, "selkies-client");
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(info.capabilities.is_native);
        assert!(info.capabilities.supports_sealskin_hub);
    }
}
