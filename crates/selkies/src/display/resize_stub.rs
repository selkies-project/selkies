/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The resize and layout names. On Windows they address displays Win32 offers -- including
//! monitors a virtual display driver created -- through [`super::win32_display`]. Only the
//! user-installed Virtual Display Driver's outputs may be resized, snapped to an advertised
//! mode; a browser's primary resize otherwise changes no output's mode, reports the current
//! mode, and the client aspect-fits the complete picture.
//! Dynamic resizing here owns only that primary-target case;
//! arbitrary multi-monitor dynamic layouts are not synthesized. Where no display system runs at
//! all the old answers remain: a resize that cannot be made and a layout the caller falls back
//! from, so the transports keep their shape.

use super::Layouts;

/// Current and fitted resolution information for the first connected output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolutionInfo {
    /// The display's current size as `WxH`.
    pub current: String,
    /// The request echoed back, or the current size where no request was parsed.
    pub fitted: String,
    /// The modes the display offers.
    pub modes: Vec<String>,
    /// The largest mode as `WxH`.
    pub max: String,
    /// The Win32 device name of the display.
    pub output: Option<String>,
}

/// Current/fitted resolution info.
#[cfg(target_os = "windows")]
pub async fn get_new_res(res_str: &str) -> ResolutionInfo {
    let res_str = res_str.to_string();
    let requested = res_str.clone();
    tokio::task::spawn_blocking(move || {
        let outputs = super::win32_display::outputs();
        let first = outputs.first();
        let current = first
            .map(|o| format!("{}x{}", o.width, o.height))
            .unwrap_or_default();
        let name = first.map(|o| o.name.as_str()).unwrap_or("");
        let modes = super::win32_display::modes(Some(name));
        let max = modes
            .iter()
            .filter_map(|m| super::win32_display::parse_res(m))
            .max_by_key(|(w, h)| w * h)
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| current.clone());
        ResolutionInfo {
            current,
            fitted: super::win32_display::parse_res(&res_str)
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or(res_str),
            modes,
            max,
            output: first.map(|o| o.name.clone()),
        }
    })
    .await
    .unwrap_or_else(|error| {
        log::warn!(target: "display", "Windows display modes could not be read: {error}");
        ResolutionInfo {
            current: String::new(),
            fitted: requested.clone(),
            modes: Vec::new(),
            max: requested,
            output: None,
        }
    })
}

#[cfg(not(target_os = "windows"))]
pub async fn get_new_res(res_str: &str) -> ResolutionInfo {
    ResolutionInfo {
        current: String::new(),
        fitted: res_str.to_string(),
        modes: Vec::new(),
        max: res_str.to_string(),
        output: None,
    }
}

/// Ensure a `WxH` mode is attached to the compatible dynamic primary; a physical primary is left alone.
#[cfg(target_os = "windows")]
pub async fn ensure_mode(res_str: &str, refresh: Option<f64>) -> bool {
    let res_str = res_str.to_string();
    tokio::task::spawn_blocking(move || {
        let Some((w, h)) = super::win32_display::parse_res(&res_str) else {
            return false;
        };
        let Some(name) = super::win32_display::outputs()
            .first()
            .map(|o| o.name.clone())
        else {
            return false;
        };
        super::win32_display::set_mode(&name, w, h, refresh, None, None)
    })
    .await
    .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
pub async fn ensure_mode(_res_str: &str, _refresh: Option<f64>) -> bool {
    false
}

/// Keep every compatible dynamic output at the stream's refresh where one is named; physical
/// outputs are left at their existing refresh.
#[cfg(target_os = "windows")]
pub async fn refresh_output_mode(refresh: Option<f64>) {
    let result = tokio::task::spawn_blocking(move || {
        if let Some(hz) = refresh {
            for output in super::win32_display::outputs() {
                super::win32_display::set_mode(
                    &output.name,
                    output.width,
                    output.height,
                    Some(hz),
                    Some(output.x),
                    Some(output.y),
                );
            }
        }
    })
    .await;
    if let Err(error) = result {
        log::warn!(target: "display", "Windows display refresh failed to complete: {error}");
    }
}

#[cfg(not(target_os = "windows"))]
pub async fn refresh_output_mode(_refresh: Option<f64>) {}

/// Resize a Virtual Display Driver primary to a browser size, returning only geometry
/// actually realized.
///
/// A browser is never allowed to change the physical host's primary mode implicitly. Besides
/// taking over the operator's desktop, doing so resizes a browser on that desktop and feeds its
/// new viewport back as another request until the host reaches its smallest advertised mode.
/// The user-installed Virtual Display Driver's outputs are the only mutable ones: an exact
/// client mode the driver advertises is applied transiently, else the nearest advertised mode
/// the request fits. Any other primary keeps its mode, which is reported instead for the
/// client to aspect-fit; this creates no physical-output feedback loop.
#[cfg(target_os = "windows")]
pub async fn resize_display(
    res_str: &str,
    refresh: Option<f64>,
    _output_size: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    let res_str = res_str.to_string();
    tokio::task::spawn_blocking(move || {
        let (w, h) = super::win32_display::parse_res(&res_str)?;
        let outputs = super::win32_display::outputs();
        let current = outputs.first()?;
        if !super::win32_display::is_dynamic_output(&current.name) {
            log::debug!(target: "display", "Keeping primary at {}x{} rather than applying client size {w}x{h} without a dynamic display backend", current.width, current.height);
            return Some((current.width, current.height));
        }
        let name = current.name.clone();
        let realized = |name: &str| {
            super::win32_display::outputs()
                .iter()
                .find(|o| o.name.eq_ignore_ascii_case(name))
                .map(|o| (o.width, o.height))
        };
        if super::win32_display::set_client_mode_transient(&name, w, h, refresh) {
            return realized(&name);
        }
        let (fit_w, fit_h) = super::win32_display::fit_mode(&name, w, h, refresh)?;
        if super::win32_display::set_mode_transient(&name, fit_w, fit_h, refresh, None, None) {
            log::info!(target: "display", "Virtual Display Driver output {name} snapped browser size {w}x{h} to advertised mode {fit_w}x{fit_h}");
            return realized(&name);
        }
        Some((current.width, current.height))
    })
    .await
    .unwrap_or_else(|error| {
        log::warn!(target: "display", "Windows display resize failed to complete: {error}");
        None
    })
}

#[cfg(not(target_os = "windows"))]
pub async fn resize_display(
    _res_str: &str,
    _refresh: Option<f64>,
    _output_size: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    None
}

/// Grow-only framebuffer resize: succeeds only when the compatible dynamic output accepts the
/// exact requested mode; physical outputs return false without changing mode.
#[cfg(target_os = "windows")]
pub async fn grow_framebuffer(w: i32, h: i32) -> bool {
    tokio::task::spawn_blocking(move || {
        let Some(name) = super::win32_display::outputs()
            .first()
            .map(|o| o.name.clone())
        else {
            return false;
        };
        super::win32_display::set_mode(&name, w, h, None, None, None)
    })
    .await
    .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
pub async fn grow_framebuffer(_w: i32, _h: i32) -> bool {
    false
}

/// Windows has no framebuffer root separate from its outputs: the layout pass already
/// verified every output it moved or mode-set and reported each realized rectangle.
#[cfg(target_os = "windows")]
pub async fn read_realized_root(fallback: (i32, i32)) -> (i32, i32) {
    fallback
}

#[cfg(not(target_os = "windows"))]
pub async fn read_realized_root(fallback: (i32, i32)) -> (i32, i32) {
    fallback
}

/// Windows offers as many displays as the desktop enumerates, physical or virtual.
#[cfg(target_os = "windows")]
pub async fn has_pluggable_outputs() -> bool {
    tokio::task::spawn_blocking(|| super::win32_display::outputs().len() > 1)
        .await
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
pub async fn has_pluggable_outputs() -> bool {
    false
}

/// Lay every display out as its own output.
#[cfg(target_os = "windows")]
pub async fn apply_output_layout(
    layouts: &Layouts,
    _total_w: i32,
    _total_h: i32,
    refresh: Option<f64>,
) -> bool {
    let mut layouts = layouts.clone();
    tokio::task::spawn_blocking(move || super::win32_display::apply_layout(&mut layouts, refresh))
        .await
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
pub async fn apply_output_layout(
    _layouts: &Layouts,
    _total_w: i32,
    _total_h: i32,
    _refresh: Option<f64>,
) -> bool {
    false
}

/// Drive the desktop into an extended layout covering `layouts`.
///
/// A lone primary goes through `resize_display`: an owned dynamic mode, or its current verified
/// size when no such backend exists. Its desktop union may also contain an untouched physical
/// monitor, so success comes from that primary operation rather than the union's extent. Multiple
/// outputs accept placement only on compatible dynamic outputs; physical outputs never fill a
/// logical display key implicitly.
#[cfg(target_os = "windows")]
pub async fn apply_extended_layout(
    layouts: &mut Layouts,
    _total_w: i32,
    _total_h: i32,
    refresh: Option<f64>,
) -> bool {
    if crate::display::is_duplicate_layout(layouts) {
        let mut realized = layouts.clone();
        let result = tokio::task::spawn_blocking(move || {
            let applied = super::win32_display::apply_duplicate(&mut realized);
            (applied, realized)
        })
        .await;
        let Ok((applied, mut realized)) = result else {
            return false;
        };
        if !applied {
            realized.retain(|key, _| key == crate::core::PRIMARY_DISPLAY);
        }
        *layouts = realized;
        return applied;
    }
    if layouts.len() == 1
        && let Some(primary) = layouts.get("primary").copied()
    {
        let _ = tokio::task::spawn_blocking(super::win32_display::leave_clone_topology).await;
        let request = format!("{}x{}", primary.w, primary.h);
        let Some((width, height)) = resize_display(&request, refresh, None).await else {
            return false;
        };
        layouts.insert(
            "primary".to_string(),
            crate::display::Layout::new(0, 0, width, height),
        );
        return true;
    }

    let mut realized = layouts.clone();
    let applied = tokio::task::spawn_blocking(move || {
        let applied = super::win32_display::apply_layout(&mut realized, refresh);
        (applied, realized)
    })
    .await;
    let Ok((applied, realized)) = applied else {
        return false;
    };
    *layouts = realized;
    applied
}

#[cfg(not(target_os = "windows"))]
pub async fn apply_extended_layout(
    _layouts: &mut Layouts,
    _total_w: i32,
    _total_h: i32,
    _refresh: Option<f64>,
) -> bool {
    false
}

/// Retire dynamic resize ownership; ordinary Win32 and preexisting driver displays stay in place.
/// Modes a resize set are transient, so Windows restores the prior mode itself; a duplicate
/// topology is left for the extend layout, since clone is the session's own arrangement.
#[cfg(target_os = "windows")]
pub async fn retire_displays() {
    let _ = tokio::task::spawn_blocking(super::win32_display::leave_clone_topology).await;
}

#[cfg(not(target_os = "windows"))]
pub async fn retire_displays() {}

/// No retained connection on Windows.
pub fn drop_connection() {}
