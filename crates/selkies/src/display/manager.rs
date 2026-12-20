/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The display manager's snapshot and Virtual Display Driver operations: the detected
//! Windows outputs with their stable display ids, plus the driver's control state. The HTTP
//! route answers this shape and, after a driver change, asks the active transport to refresh
//! its display count and layouts.

use serde::Serialize;

use super::vdd::{self, VddResolution, VddState};

/// One host output as the display manager lists it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedDisplay {
    pub id: String,
    pub number: u32,
    pub name: String,
    /// The adapter description Windows reports for this output.
    pub adapter: String,
    pub virtual_display: bool,
    pub basic_display: bool,
    pub primary: bool,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

/// The full answer of `GET /api/displays` and `POST /api/displays/vdd`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayManagerState {
    pub supported: bool,
    pub displays: Vec<ManagedDisplay>,
    pub driver: VddState,
}

/// Read the host outputs and the Virtual Display Driver state.
pub async fn snapshot() -> DisplayManagerState {
    let displays = tokio::task::spawn_blocking(detected_displays)
        .await
        .unwrap_or_default();
    let driver = vdd::snapshot().await;
    DisplayManagerState {
        supported: cfg!(target_os = "windows"),
        displays,
        driver,
    }
}

#[cfg(target_os = "windows")]
fn detected_displays() -> Vec<ManagedDisplay> {
    super::win32_display::outputs()
        .into_iter()
        .enumerate()
        .map(|(index, output)| {
            let number = index as u32 + 1;
            ManagedDisplay {
                id: if number == 1 {
                    "primary".to_string()
                } else {
                    format!("display{number}")
                },
                number,
                adapter: output.adapter,
                virtual_display: super::win32_display::is_dynamic_output(&output.name),
                basic_display: super::win32_display::is_basic_display_output(&output.name),
                name: output.name,
                primary: output.primary,
                width: output.width,
                height: output.height,
                x: output.x,
                y: output.y,
            }
        })
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn detected_displays() -> Vec<ManagedDisplay> {
    Vec::new()
}

/// Apply VDD changes and return the new snapshot. The caller refreshes the active transport
/// after this succeeds.
pub async fn apply_vdd(
    count: Option<u32>,
    resolutions: Option<Vec<VddResolution>>,
    mode: Option<vdd::VddMode>,
) -> Result<DisplayManagerState, String> {
    vdd::apply(count, resolutions, mode).await?;
    #[cfg(target_os = "windows")]
    let _ = tokio::task::spawn_blocking(super::win32_display::default_dynamic_outputs).await;
    Ok(snapshot().await)
}
