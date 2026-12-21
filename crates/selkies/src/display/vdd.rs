/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The installed Virtual Display Driver control surface: its XML settings file and the
//! `\\.\pipe\MTTVirtualDisplayPipe` command channel. Only the operations the display manager
//! needs are exposed: virtual monitor count, the advertised resolution list, and the mode
//! source, applied by writing `vdd_settings.xml` and asking the driver to reload with
//! `SETDISPLAYCOUNT`. Any save that changes the resolution list or mode source also clears the
//! driver's `<global>` refresh-rate block so its rates are not multiplied across every entry
//! into more modes than the driver can advertise; a count-only save leaves the rest of the
//! driver's configuration untouched.

#[cfg(any(target_os = "windows", test))]
use std::path::Path;
#[cfg(target_os = "windows")]
use std::path::PathBuf;
#[cfg(any(target_os = "windows", test))]
use std::sync::LazyLock;

#[cfg(any(target_os = "windows", test))]
use regex::Regex;
use serde::{Deserialize, Serialize};

/// The Windows settings path of the installed Virtual Display Driver.
#[cfg(target_os = "windows")]
pub const SETTINGS_PATH: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml";

/// The driver's control pipe.
#[cfg(target_os = "windows")]
const PIPE_PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";

/// Bounds on the virtual monitor count the manager offers. The driver's XML loader treats a
/// configured count of zero as one monitor, so one is the smallest count the driver realizes.
pub const MIN_DISPLAYS: u32 = 1;
pub const MAX_DISPLAYS: u32 = 8;

/// The most resolution entries one settings save accepts.
#[cfg(any(target_os = "windows", test))]
const MAX_RESOLUTIONS: usize = 64;

/// The EDID profile path the driver reads relative to its settings folder.
pub const DEFAULT_EDID_PROFILE_PATH: &str = "EDID/monitor_profile.xml";

#[cfg(any(target_os = "windows", test))]
static COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)(<monitors\b[^>]*>.*?<count>)(\d+)(</count>)")
        .expect("valid virtual display count pattern")
});
#[cfg(any(target_os = "windows", test))]
static RESOLUTION_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ms)^([ \t]*)<resolutions\b[^>]*>.*?</resolutions>")
        .expect("valid virtual display resolution block pattern")
});
#[cfg(any(target_os = "windows", test))]
static RESOLUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)<resolution\b[^>]*>\s*<width>(\d+)</width>\s*<height>(\d+)</height>(.*?)</resolution>",
    )
    .expect("valid virtual display resolution pattern")
});
#[cfg(any(target_os = "windows", test))]
static REFRESH_RATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<refresh_rate>([0-9]+(?:\.[0-9]+)?)</refresh_rate>")
        .expect("valid virtual display refresh rate pattern")
});
#[cfg(any(target_os = "windows", test))]
static EDID_INTEGRATION_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<edid_integration\b[^>]*>.*?</edid_integration>")
        .expect("valid EDID integration block pattern")
});
#[cfg(any(target_os = "windows", test))]
static AUTO_RESOLUTIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<auto_resolutions\b[^>]*>.*?</auto_resolutions>")
        .expect("valid auto resolutions block pattern")
});
#[cfg(any(target_os = "windows", test))]
static MANUAL_RESOLUTIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ms)^([ \t]*)<selkies_manual_resolutions\b[^>]*>(.*?)</selkies_manual_resolutions>",
    )
    .expect("valid manual resolution block pattern")
});
#[cfg(any(target_os = "windows", test))]
static GLOBAL_REFRESH_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ms)^([ \t]*)<global\b[^>]*>.*?</global>")
        .expect("valid global refresh block pattern")
});
#[cfg(any(target_os = "windows", test))]
static PROFILE_MODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<MonitorMode\b[^>]*>.*?</MonitorMode>")
        .expect("valid EDID profile mode pattern")
});

/// One advertised virtual display mode.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VddResolution {
    pub width: u32,
    pub height: u32,
    /// One or more vertical refresh rates in Hz.
    pub refresh_rates: Vec<f64>,
}

/// How the Virtual Display Driver chooses its advertised modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VddMode {
    /// Use the manual `<resolutions>` list alone.
    #[default]
    Manual,
    /// Generate modes from the EDID profile alone.
    Edid,
    /// Combine the manual list with modes generated from the EDID profile.
    Combined,
}

impl VddMode {
    #[cfg(any(target_os = "windows", test))]
    fn as_str(self) -> &'static str {
        match self {
            VddMode::Manual => "manual",
            VddMode::Edid => "edid",
            VddMode::Combined => "combined",
        }
    }
}

/// The driver's EDID-generated mode state, present when the installed settings support it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VddEdidState {
    pub supported: bool,
    pub mode: VddMode,
    pub profile_path: String,
    pub profile_available: bool,
}

impl VddEdidState {
    fn unsupported() -> VddEdidState {
        VddEdidState {
            supported: false,
            mode: VddMode::Manual,
            profile_path: DEFAULT_EDID_PROFILE_PATH.to_string(),
            profile_available: false,
        }
    }
}

/// The Virtual Display Driver's state as the display manager shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VddState {
    pub supported: bool,
    pub installed: bool,
    pub online: bool,
    pub editable: bool,
    pub count: u32,
    pub min_count: u32,
    pub max_count: u32,
    pub resolutions: Vec<VddResolution>,
    pub edid: VddEdidState,
    pub message: Option<String>,
}

impl VddState {
    fn unsupported() -> VddState {
        VddState {
            supported: false,
            installed: false,
            online: false,
            editable: false,
            count: 0,
            min_count: MIN_DISPLAYS,
            max_count: MAX_DISPLAYS,
            resolutions: Vec::new(),
            edid: VddEdidState::unsupported(),
            message: None,
        }
    }
}

/// The parsed parts of `vdd_settings.xml` this manager reads and writes.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq)]
struct VddEdidConfig {
    supported: bool,
    mode: VddMode,
    profile_path: String,
}

#[cfg(any(target_os = "windows", test))]
impl VddEdidConfig {
    fn unsupported() -> VddEdidConfig {
        VddEdidConfig {
            supported: false,
            mode: VddMode::Manual,
            profile_path: DEFAULT_EDID_PROFILE_PATH.to_string(),
        }
    }
}

/// The parsed parts of `vdd_settings.xml` this manager reads and writes.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Debug, PartialEq)]
struct VddConfig {
    count: u32,
    /// The mode list currently written into `<resolutions>`, used by the driver.
    resolutions: Vec<VddResolution>,
    /// The Selkies-maintained manual list, restored when switching back from EDID mode.
    manual_resolutions: Vec<VddResolution>,
    edid: VddEdidConfig,
}

/// The trimmed text of the first `<tag>...</tag>` element inside a settings section.
#[cfg(any(target_os = "windows", test))]
fn element_text(block: &str, tag: &str) -> Option<String> {
    let pattern = format!(r"(?s)<{tag}\b[^>]*>\s*([^<]*?)\s*</{tag}>");
    let expression = Regex::new(&pattern).ok()?;
    let value = expression.captures(block)?.get(1)?.as_str().trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Replace the text of the `<tag>` element inside one settings section, keeping its layout.
#[cfg(any(target_os = "windows", test))]
fn set_element_text(block: &str, tag: &str, value: &str) -> Result<String, String> {
    let pattern = format!(r"(?s)(<{tag}\b[^>]*>\s*)[^<]*?(\s*</{tag}>)");
    let expression =
        Regex::new(&pattern).map_err(|error| format!("invalid <{tag}> pattern: {error}"))?;
    let mut replaced = false;
    let updated = expression
        .replacen(block, 1, |captures: &regex::Captures<'_>| {
            replaced = true;
            format!("{}{value}{}", &captures[1], &captures[2])
        })
        .into_owned();
    if replaced {
        Ok(updated)
    } else {
        Err(format!("vdd_settings.xml has no <{tag}> to update"))
    }
}

/// Rewrite one top-level XML section through `edit`.
#[cfg(any(target_os = "windows", test))]
fn edit_section(
    xml: &str,
    expression: &Regex,
    section: &str,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    let found = expression
        .find(xml)
        .ok_or_else(|| format!("vdd_settings.xml has no <{section}> section"))?;
    let updated = edit(found.as_str())?;
    let mut out = String::with_capacity(xml.len() + updated.len());
    out.push_str(&xml[..found.start()]);
    out.push_str(&updated);
    out.push_str(&xml[found.end()..]);
    Ok(out)
}

/// Parse the virtual monitor count and advertised resolutions from a VDD settings document.
#[cfg(any(target_os = "windows", test))]
fn parse_vdd_xml(xml: &str) -> Result<VddConfig, String> {
    let count = COUNT
        .captures(xml)
        .and_then(|captures| captures.get(2))
        .and_then(|value| value.as_str().parse::<u32>().ok())
        .ok_or_else(|| "vdd_settings.xml has no valid <monitors><count>".to_string())?
        .max(MIN_DISPLAYS);
    let edid = parse_vdd_edid(xml);
    let inner = RESOLUTION_BLOCK
        .captures(xml)
        .and_then(|captures| captures.get(0))
        .map(|value| value.as_str())
        .ok_or_else(|| "vdd_settings.xml has no <resolutions> block".to_string())?;
    let resolutions = parse_resolution_list(inner)?;
    let stored_manual = if edid.mode == VddMode::Manual {
        None
    } else {
        MANUAL_RESOLUTIONS_BLOCK
            .captures(xml)
            .and_then(|captures| captures.get(2))
            .map(|value| decode_manual_resolutions(value.as_str()))
            .transpose()?
    };
    let manual_resolutions = stored_manual.unwrap_or_else(|| resolutions.clone());
    Ok(VddConfig {
        count,
        resolutions,
        manual_resolutions,
        edid,
    })
}

/// Encode the saved manual list as text so the driver's XML reader does not mistake its
/// entries for a second set of `<width>`/`<height>`/`<refresh_rate>` modes.
#[cfg(any(target_os = "windows", test))]
fn encode_manual_resolutions(list: &[VddResolution]) -> String {
    list.iter()
        .map(|entry| {
            let rates = entry
                .refresh_rates
                .iter()
                .map(|rate| format_rate(*rate))
                .collect::<Vec<_>>()
                .join(",");
            format!("{}x{}@{}", entry.width, entry.height, rates)
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(any(target_os = "windows", test))]
fn decode_manual_resolutions(text: &str) -> Result<Vec<VddResolution>, String> {
    let mut list = Vec::new();
    for entry in text
        .trim()
        .split(';')
        .filter(|entry| !entry.trim().is_empty())
    {
        let (size, rates) = entry
            .trim()
            .split_once('@')
            .ok_or_else(|| "selkies_manual_resolutions has an invalid entry".to_string())?;
        let (width, height) = size
            .split_once('x')
            .ok_or_else(|| "selkies_manual_resolutions has an invalid size".to_string())?;
        let width = width
            .parse::<u32>()
            .map_err(|_| "selkies_manual_resolutions has an invalid width".to_string())?;
        let height = height
            .parse::<u32>()
            .map_err(|_| "selkies_manual_resolutions has an invalid height".to_string())?;
        let refresh_rates = rates
            .split(',')
            .map(|rate| {
                rate.trim().parse::<f64>().map_err(|_| {
                    "selkies_manual_resolutions has an invalid refresh rate".to_string()
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        list.push(VddResolution {
            width,
            height,
            refresh_rates,
        });
    }
    Ok(list)
}

/// Parse the `<resolution>` entries inside one resolution-list block.
#[cfg(any(target_os = "windows", test))]
fn parse_resolution_list(block: &str) -> Result<Vec<VddResolution>, String> {
    let mut resolutions = Vec::new();
    for captures in RESOLUTION.captures_iter(block) {
        let width = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<u32>().ok())
            .ok_or_else(|| "vdd_settings.xml has a resolution without a width".to_string())?;
        let height = captures
            .get(2)
            .and_then(|value| value.as_str().parse::<u32>().ok())
            .ok_or_else(|| "vdd_settings.xml has a resolution without a height".to_string())?;
        let body = captures.get(3).map_or("", |value| value.as_str());
        let mut refresh_rates: Vec<f64> = REFRESH_RATE
            .captures_iter(body)
            .filter_map(|capture| capture.get(1))
            .filter_map(|value| value.as_str().parse::<f64>().ok())
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .collect();
        if refresh_rates.is_empty() {
            refresh_rates.push(60.0);
        }
        resolutions.push(VddResolution {
            width,
            height,
            refresh_rates,
        });
    }
    Ok(resolutions)
}

/// Read the EDID mode-source sections; settings from a driver without them report unsupported.
/// Selkies keeps the driver's own auto-resolution toggle off and stores its selected mode in
/// `source_priority`, applying the generated list through the driver's working manual list.
#[cfg(any(target_os = "windows", test))]
fn parse_vdd_edid(xml: &str) -> VddEdidConfig {
    let Some(edid_block) = EDID_INTEGRATION_BLOCK.find(xml).map(|found| found.as_str()) else {
        return VddEdidConfig::unsupported();
    };
    let Some(auto_block) = AUTO_RESOLUTIONS_BLOCK.find(xml).map(|found| found.as_str()) else {
        return VddEdidConfig::unsupported();
    };
    let priority = element_text(auto_block, "source_priority").unwrap_or_default();
    let mode = match priority.as_str() {
        "edid" => VddMode::Edid,
        "combined" => VddMode::Combined,
        _ => VddMode::Manual,
    };
    let profile_path = element_text(edid_block, "edid_profile_path")
        .unwrap_or_else(|| DEFAULT_EDID_PROFILE_PATH.to_string());
    VddEdidConfig {
        supported: true,
        mode,
        profile_path,
    }
}

/// Validate a resolution list before it is written into the driver settings.
#[cfg(any(target_os = "windows", test))]
fn validate_resolutions(resolutions: &[VddResolution]) -> Result<(), String> {
    if resolutions.is_empty() {
        return Err("At least one resolution is required.".to_string());
    }
    if resolutions.len() > MAX_RESOLUTIONS {
        return Err(format!(
            "At most {MAX_RESOLUTIONS} resolutions may be configured."
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for resolution in resolutions {
        if resolution.width < 320
            || resolution.width > 7680
            || resolution.height < 240
            || resolution.height > 4320
            || resolution.width % 2 != 0
            || resolution.height % 2 != 0
        {
            return Err(format!(
                "Resolution {}x{} is out of range or not an even size.",
                resolution.width, resolution.height
            ));
        }
        if !seen.insert((resolution.width, resolution.height)) {
            return Err(format!(
                "Resolution {}x{} is listed twice.",
                resolution.width, resolution.height
            ));
        }
        if resolution.refresh_rates.is_empty() {
            return Err(format!(
                "Resolution {}x{} has no refresh rate.",
                resolution.width, resolution.height
            ));
        }
        for rate in &resolution.refresh_rates {
            if !rate.is_finite() || *rate < 24.0 || *rate > 240.0 {
                return Err(format!(
                    "Refresh rate {rate} on {}x{} is outside 24-240 Hz.",
                    resolution.width, resolution.height
                ));
            }
        }
    }
    Ok(())
}

/// Format a refresh rate without a trailing `.0`.
#[cfg(any(target_os = "windows", test))]
fn format_rate(rate: f64) -> String {
    let rounded = (rate * 1000.0).round() / 1000.0;
    if (rounded - rounded.round()).abs() < f64::EPSILON {
        format!("{}", rounded.round() as i64)
    } else {
        let mut text = format!("{rounded:.3}");
        while text.ends_with('0') {
            text.pop();
        }
        text
    }
}

/// Build the inner body of a `<resolutions>` block at `indent`.
#[cfg(any(target_os = "windows", test))]
fn render_resolutions(resolutions: &[VddResolution], indent: &str, newline: &str) -> String {
    let mut out = String::new();
    out.push_str(newline);
    for resolution in resolutions {
        out.push_str(indent);
        out.push_str("    <resolution>");
        out.push_str(newline);
        out.push_str(indent);
        out.push_str(&format!("        <width>{}</width>", resolution.width));
        out.push_str(newline);
        out.push_str(indent);
        out.push_str(&format!("        <height>{}</height>", resolution.height));
        out.push_str(newline);
        for rate in &resolution.refresh_rates {
            out.push_str(indent);
            out.push_str(&format!(
                "        <refresh_rate>{}</refresh_rate>",
                format_rate(*rate)
            ));
            out.push_str(newline);
        }
        out.push_str(indent);
        out.push_str("    </resolution>");
        out.push_str(newline);
    }
    out
}

/// Write Selkies' saved manual-list block before the settings document's closing tag.
#[cfg(any(target_os = "windows", test))]
fn set_manual_resolutions(
    xml: &str,
    list: &[VddResolution],
    newline: &str,
) -> Result<String, String> {
    let encoded = encode_manual_resolutions(list);
    let mut replaced = false;
    let updated = MANUAL_RESOLUTIONS_BLOCK
        .replacen(xml, 1, |captures: &regex::Captures<'_>| {
            replaced = true;
            let indent = captures.get(1).map_or("  ", |value| value.as_str());
            format!("{indent}<selkies_manual_resolutions>{encoded}</selkies_manual_resolutions>")
        })
        .into_owned();
    if replaced {
        return Ok(updated);
    }
    let Some(closing) = updated.rfind("</vdd_settings>") else {
        return Err("vdd_settings.xml has no closing </vdd_settings>".to_string());
    };
    let indent = "  ";
    let block = format!(
        "{indent}<selkies_manual_resolutions>{encoded}</selkies_manual_resolutions>{newline}"
    );
    let mut out = String::with_capacity(updated.len() + block.len());
    out.push_str(&updated[..closing]);
    out.push_str(&block);
    out.push_str(&updated[closing..]);
    Ok(out)
}

/// Rewrite the count, active resolution list, saved manual list, and mode marker of a VDD
/// settings document, leaving unrelated sections untouched. Writing a resolution list or mode
/// marker clears the driver's `<global>` refresh-rate block so the driver does not multiply
/// every entry by each global rate past its advertised-mode limit.
#[cfg(any(target_os = "windows", test))]
fn rewrite_vdd_xml(
    xml: &str,
    count: Option<u32>,
    resolutions: Option<&[VddResolution]>,
    manual_resolutions: Option<&[VddResolution]>,
    mode: Option<VddMode>,
) -> Result<String, String> {
    let current = parse_vdd_xml(xml)?;
    let new_count = count.unwrap_or(current.count);
    if !(MIN_DISPLAYS..=MAX_DISPLAYS).contains(&new_count) {
        return Err(format!(
            "Virtual display count {new_count} is outside {MIN_DISPLAYS}-{MAX_DISPLAYS}."
        ));
    }
    if let Some(list) = resolutions {
        validate_resolutions(list)?;
    }
    if let Some(list) = manual_resolutions {
        validate_resolutions(list)?;
    }
    let newline = if xml.contains("\r\n") { "\r\n" } else { "\n" };
    let mut updated = xml.to_string();
    if let Some(count) = count {
        let mut replaced = false;
        updated = COUNT
            .replacen(&updated, 1, |captures: &regex::Captures<'_>| {
                replaced = true;
                format!("{}{count}{}", &captures[1], &captures[3])
            })
            .into_owned();
        if !replaced {
            return Err("vdd_settings.xml has no <monitors><count> to update".to_string());
        }
    }
    if let Some(list) = resolutions {
        let mut replaced = false;
        updated = RESOLUTION_BLOCK
            .replacen(&updated, 1, |captures: &regex::Captures<'_>| {
                replaced = true;
                let indent = captures.get(1).map_or("", |value| value.as_str());
                let body = render_resolutions(list, indent, newline);
                format!("{indent}<resolutions>{body}{indent}</resolutions>")
            })
            .into_owned();
        if !replaced {
            return Err("vdd_settings.xml has no <resolutions> block to update".to_string());
        }
    }
    if let Some(list) = manual_resolutions {
        updated = set_manual_resolutions(&updated, list, newline)?;
    }
    if let Some(mode) = mode {
        updated = edit_section(
            &updated,
            &EDID_INTEGRATION_BLOCK,
            "edid_integration",
            |block| {
                let block = set_element_text(block, "enabled", "false")?;
                set_element_text(&block, "auto_configure_from_edid", "false")
            },
        )?;
        updated = edit_section(
            &updated,
            &AUTO_RESOLUTIONS_BLOCK,
            "auto_resolutions",
            |block| {
                let block = set_element_text(block, "enabled", "false")?;
                set_element_text(&block, "source_priority", mode.as_str())
            },
        )?;
    }
    if resolutions.is_some() || mode.is_some() {
        updated = GLOBAL_REFRESH_BLOCK
            .replacen(&updated, 1, |captures: &regex::Captures<'_>| {
                let indent = captures.get(1).map_or("  ", |value| value.as_str());
                format!("{indent}<global></global>")
            })
            .into_owned();
    }
    parse_vdd_xml(&updated)?;
    Ok(updated)
}

/// Resolve a configured EDID profile path under the fixed settings folder.
#[cfg(any(target_os = "windows", test))]
fn edid_profile_file(settings_path: &Path, profile_path: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let relative = Path::new(profile_path);
    if profile_path.is_empty()
        || relative.is_absolute()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    settings_path.parent().map(|folder| folder.join(relative))
}

/// Whether the configured EDID profile exists under the settings folder.
#[cfg(target_os = "windows")]
fn edid_profile_exists(settings_path: &Path, profile_path: &str) -> bool {
    edid_profile_file(settings_path, profile_path).is_some_and(|file| file.is_file())
}

/// Parse the modes an EDID profile describes into the driver's resolution-list model.
/// Modes outside the supported range are skipped; the preferred 1920x1080 size leads the list
/// so a new virtual display does not inherit a tiny default mode.
#[cfg(any(target_os = "windows", test))]
fn parse_profile_resolutions(xml: &str) -> Result<Vec<VddResolution>, String> {
    let mut grouped: Vec<(u32, u32, Vec<f64>)> = Vec::new();
    for found in PROFILE_MODE.find_iter(xml) {
        let block = found.as_str();
        let Some(width) = element_text(block, "Width").and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(height) =
            element_text(block, "Height").and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(rate) = element_text(block, "RefreshRate")
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|rate| rate.is_finite() && (24.0..=240.0).contains(rate))
        else {
            continue;
        };
        if !(320..=7680).contains(&width)
            || !(240..=4320).contains(&height)
            || width % 2 != 0
            || height % 2 != 0
        {
            continue;
        }
        if let Some(entry) = grouped
            .iter_mut()
            .find(|(w, h, _)| *w == width && *h == height)
        {
            if !entry
                .2
                .iter()
                .any(|existing| (existing - rate).abs() < 0.0005)
            {
                entry.2.push(rate);
            }
        } else {
            grouped.push((width, height, vec![rate]));
        }
    }
    if grouped.is_empty() {
        return Err("The EDID profile has no usable display modes.".to_string());
    }
    grouped.sort_by_key(|(width, height, _)| {
        let preferred = *width == 1920 && *height == 1080;
        let area = u64::from(*width) * u64::from(*height);
        (!preferred, std::cmp::Reverse(area), *width, *height)
    });
    let resolutions = grouped
        .into_iter()
        .map(|(width, height, mut refresh_rates)| {
            refresh_rates.sort_by(|a, b| b.total_cmp(a));
            VddResolution {
                width,
                height,
                refresh_rates,
            }
        })
        .collect::<Vec<_>>();
    validate_resolutions(&resolutions)?;
    Ok(resolutions)
}

/// Read the configured EDID profile and return its generated mode list.
#[cfg(any(target_os = "windows", test))]
fn profile_resolutions(
    settings_path: &Path,
    profile_path: &str,
) -> Result<Vec<VddResolution>, String> {
    let Some(path) = edid_profile_file(settings_path, profile_path) else {
        return Err(format!(
            "EDID profile path {profile_path} is outside the Virtual Display Driver settings folder."
        ));
    };
    let xml = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "Could not read the EDID profile at {}: {error}. Place monitor_profile.xml there before enabling EDID mode.",
            path.display()
        )
    })?;
    parse_profile_resolutions(&xml)
}

/// Combine a manual resolution list with the modes an EDID profile generates.
#[cfg(any(target_os = "windows", test))]
fn combine_resolutions(manual: &[VddResolution], profile: &[VddResolution]) -> Vec<VddResolution> {
    let mut combined = manual.to_vec();
    for mode in profile {
        if let Some(existing) = combined
            .iter_mut()
            .find(|entry| entry.width == mode.width && entry.height == mode.height)
        {
            for rate in &mode.refresh_rates {
                if !existing
                    .refresh_rates
                    .iter()
                    .any(|current| (current - rate).abs() < 0.0005)
                {
                    existing.refresh_rates.push(*rate);
                }
            }
        } else {
            combined.push(mode.clone());
        }
    }
    combined
}

/// A timestamped backup beside the settings file; older backups past the last ten are removed.
#[cfg(any(target_os = "windows", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "fixed Virtual Display Driver settings folder, not a request-named path"
)]
fn backup_settings(path: &Path, original: &str) -> Result<(), String> {
    let Some(folder) = path.parent() else {
        return Ok(());
    };
    let backups = folder.join("Backups");
    std::fs::create_dir_all(&backups)
        .map_err(|error| format!("Could not create VDD backup folder: {error}"))?;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let name = format!("vdd_settings_{millis}.xml");
    std::fs::write(backups.join(&name), original)
        .map_err(|error| format!("Could not back up vdd_settings.xml: {error}"))?;
    if let Ok(entries) = std::fs::read_dir(&backups) {
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with("vdd_settings_") && name.ends_with(".xml"))
            .collect();
        names.sort();
        while names.len() > 10 {
            let oldest = names.remove(0);
            let _ = std::fs::remove_file(backups.join(oldest));
        }
    }
    Ok(())
}

/// Write `contents` to `path` through a same-folder temporary file, after backing up the
/// current contents.
#[cfg(any(target_os = "windows", test))]
#[expect(
    clippy::disallowed_methods,
    reason = "fixed Virtual Display Driver settings file, not a request-named path"
)]
fn write_settings_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let original = std::fs::read_to_string(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    backup_settings(path, &original)?;
    let folder = path
        .parent()
        .ok_or_else(|| "vdd_settings.xml has no parent folder".to_string())?;
    let temporary = folder.join(format!("vdd_settings.{}.tmp", std::process::id()));
    std::fs::write(&temporary, contents)
        .map_err(|error| format!("Could not write VDD settings: {error}"))?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!(
            "Could not replace {} (is the driver settings file writable?): {error}",
            path.display()
        ));
    }
    Ok(())
}

/// Read and write the VDD settings at `path`; tests drive temporary copies of the XML.
#[cfg(any(target_os = "windows", test))]
fn apply_settings_at(
    path: &Path,
    count: Option<u32>,
    resolutions: Option<&[VddResolution]>,
    mode: Option<VddMode>,
) -> Result<VddConfig, String> {
    let current_xml = std::fs::read_to_string(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let current = parse_vdd_xml(&current_xml)?;
    let rewritten = if resolutions.is_none() && mode.is_none() {
        rewrite_vdd_xml(&current_xml, count, None, None, None)?
    } else {
        let target_mode = mode.unwrap_or(current.edid.mode);
        let manual = resolutions
            .map(<[VddResolution]>::to_vec)
            .unwrap_or_else(|| current.manual_resolutions.clone());
        validate_resolutions(&manual)?;
        let effective = match target_mode {
            VddMode::Manual => manual.clone(),
            VddMode::Edid => {
                if !current.edid.supported && mode.is_none() {
                    manual.clone()
                } else {
                    profile_resolutions(path, &current.edid.profile_path)?
                }
            }
            VddMode::Combined => {
                let profile = profile_resolutions(path, &current.edid.profile_path)?;
                combine_resolutions(&manual, &profile)
            }
        };
        let mode_update = if current.edid.supported || mode.is_some() {
            Some(target_mode)
        } else {
            None
        };
        let stored_manual =
            (target_mode != VddMode::Manual && current.edid.supported).then_some(manual.as_slice());
        rewrite_vdd_xml(
            &current_xml,
            count,
            Some(&effective),
            stored_manual,
            mode_update,
        )?
    };
    let next = parse_vdd_xml(&rewritten)?;
    write_settings_atomic(path, &rewritten)?;
    Ok(next)
}

/// Open the control pipe, retrying while the single-instance driver serves the previous command.
#[cfg(target_os = "windows")]
#[expect(
    clippy::disallowed_methods,
    reason = "the fixed Virtual Display Driver named pipe, not a request-named path"
)]
fn open_pipe() -> Result<std::fs::File, String> {
    let mut last_error = None;
    for attempt in 0..20u32 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(PIPE_PATH)
        {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.raw_os_error() == Some(231) && attempt < 19 => {
                last_error = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(format!("Virtual Display Driver pipe unavailable: {error}")),
        }
    }
    Err(format!(
        "Virtual Display Driver pipe stayed busy: {}",
        last_error.map_or_else(|| "unknown error".to_string(), |error| error.to_string())
    ))
}

/// Encode a command as the UTF-16LE bytes the driver pipe reads.
#[cfg(target_os = "windows")]
fn pipe_bytes(command: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(command.len() * 2);
    for unit in command.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Send one UTF-16LE command and drain the pipe until the driver disconnects it. Keeping the
/// client handle open while the driver handles a reload avoids the user-mode driver crash a
/// closed handle triggers on older Virtual Display Driver builds. The drain polls with
/// `PeekNamedPipe` so a driver holding the pipe open cannot block the caller past `timeout`.
#[cfg(target_os = "windows")]
fn pipe_exchange(command: &str, timeout: std::time::Duration) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::PeekNamedPipe;

    let mut pipe = open_pipe()?;
    pipe.write_all(&pipe_bytes(command))
        .map_err(|error| format!("Virtual Display Driver pipe write failed: {error}"))?;
    pipe.flush()
        .map_err(|error| format!("Virtual Display Driver pipe flush failed: {error}"))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 1024];
    loop {
        let mut available = 0u32;
        let peeked = unsafe {
            PeekNamedPipe(
                HANDLE(pipe.as_raw_handle().cast()),
                None,
                0,
                None,
                Some(&mut available),
                None,
            )
        };
        if peeked.is_err() {
            return Ok(());
        }
        if available > 0 {
            let want = usize::try_from(available)
                .unwrap_or(buf.len())
                .min(buf.len());
            match pipe.read(&mut buf[..want]) {
                Ok(0) => return Ok(()),
                Ok(_) => continue,
                Err(error) if matches!(error.raw_os_error(), Some(109) | Some(232) | Some(233)) => {
                    return Ok(());
                }
                Err(error) => {
                    return Err(format!("Virtual Display Driver pipe read failed: {error}"));
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "The Virtual Display Driver did not finish the pipe command in {} s.",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Send one command and drain the pipe until the driver disconnects it, bounded so a hung
/// driver cannot block the display-manager route.
#[cfg(target_os = "windows")]
fn pipe_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, std::time::Duration::from_secs(2))
}

/// Send a reload-triggering command and wait for the driver to disconnect it, bounded so a
/// hung driver cannot hold up the route forever.
#[cfg(target_os = "windows")]
fn pipe_reload_command(command: &str) -> Result<(), String> {
    pipe_exchange(command, std::time::Duration::from_secs(45))
}

/// Find the installed Virtual Display Driver's PnP instance id through `pnputil`'s display list.
#[cfg(target_os = "windows")]
#[expect(
    clippy::disallowed_methods,
    reason = "fixed pnputil program reads the installed display devices"
)]
fn virtual_display_instance() -> Result<String, String> {
    let output = std::process::Command::new("pnputil")
        .args(["/enum-devices", "/class", "Display"])
        .output()
        .map_err(|error| format!("pnputil could not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "pnputil enum-devices exited with {}",
            output.status
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut id: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Instance ID:") {
            id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Device Description:")
            && rest.trim().eq_ignore_ascii_case("Virtual Display Driver")
            && let Some(found) = id.take()
        {
            return Ok(found);
        }
    }
    Err("no Virtual Display Driver device is installed".to_string())
}

/// Restart the installed Virtual Display Driver's device so it rereads `vdd_settings.xml`.
/// `pnputil` restarts the device cleanly under an elevated server; where it cannot, the
/// driver's `SETDISPLAYCOUNT` pipe command is the fallback.
#[cfg(target_os = "windows")]
#[expect(
    clippy::disallowed_methods,
    reason = "fixed pnputil program restarts the installed Virtual Display Driver device"
)]
fn reload_driver(count: u32) -> Result<(), String> {
    match virtual_display_instance() {
        Ok(instance) => match std::process::Command::new("pnputil")
            .args(["/restart-device", instance.as_str()])
            .output()
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let detail = if detail.is_empty() {
                    String::from_utf8_lossy(&output.stderr).trim().to_string()
                } else {
                    detail
                };
                log::warn!(
                    target: "display",
                    "pnputil could not restart the Virtual Display Driver ({detail}); using SETDISPLAYCOUNT."
                );
            }
            Err(error) => log::warn!(
                target: "display",
                "pnputil could not run ({error}); using SETDISPLAYCOUNT."
            ),
        },
        Err(error) => log::warn!(
            target: "display",
            "pnputil could not enumerate the Virtual Display Driver ({error}); using SETDISPLAYCOUNT."
        ),
    }
    pipe_reload_command(&format!("SETDISPLAYCOUNT {count}"))
}

/// Whether the driver pipe answers.
#[cfg(target_os = "windows")]
fn pipe_online() -> bool {
    pipe_command("PING").is_ok()
}

/// The current VDD state, read from its settings file and a live pipe probe.
fn read_state() -> VddState {
    #[cfg(target_os = "windows")]
    {
        let mut state = VddState::unsupported();
        state.supported = true;
        let path = Path::new(SETTINGS_PATH);
        let text = std::fs::read_to_string(path);
        let offline_or_missing = text.is_err();
        state.online = pipe_online();
        state.installed = state.online || !offline_or_missing;
        match text {
            Ok(xml) => match parse_vdd_xml(&xml) {
                Ok(config) => {
                    state.count = config.count;
                    state.resolutions = config.manual_resolutions;
                    state.edid = VddEdidState {
                        supported: config.edid.supported,
                        mode: config.edid.mode,
                        profile_available: config.edid.supported
                            && edid_profile_exists(path, &config.edid.profile_path),
                        profile_path: config.edid.profile_path,
                    };
                    state.editable = true;
                }
                Err(error) => {
                    state.editable = false;
                    state.message = Some(error);
                }
            },
            Err(error) => {
                state.editable = false;
                if state.online {
                    state.message = Some(format!("Could not read {SETTINGS_PATH}: {error}"));
                }
            }
        }
        state
    }
    #[cfg(not(target_os = "windows"))]
    {
        VddState::unsupported()
    }
}

/// The VDD state on a blocking thread, for the HTTP display-manager route.
pub async fn snapshot() -> VddState {
    tokio::task::spawn_blocking(read_state)
        .await
        .unwrap_or_else(|error| VddState {
            message: Some(format!(
                "Virtual Display Driver state query failed: {error}"
            )),
            ..VddState::unsupported()
        })
}

/// Wait until the driver pipe answers again and the expected number of virtual outputs
/// enumerates, up to `timeout`.
#[cfg(target_os = "windows")]
async fn wait_for_reload(expected_count: u32, timeout: std::time::Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let online = match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(pipe_online),
        )
        .await
        {
            Ok(Ok(online)) => online,
            _ => false,
        };
        if online {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("The Virtual Display Driver did not come back after reload.".to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    loop {
        let count = tokio::task::spawn_blocking(|| {
            super::win32_display::outputs()
                .iter()
                .filter(|output| super::win32_display::is_dynamic_output(&output.name))
                .count() as u32
        })
        .await
        .unwrap_or(0);
        if count == expected_count {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "The driver reloaded but Windows reports {count} virtual output(s), expected {expected_count}."
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// Apply a virtual monitor count and/or resolution list: back up and rewrite the settings file,
/// send `SETDISPLAYCOUNT` so the driver reloads safely, then wait for the driver to return.
/// Saves are serialized so concurrent controller tabs cannot race on the settings file or its
/// temporary file.
pub async fn apply(
    count: Option<u32>,
    resolutions: Option<Vec<VddResolution>>,
    mode: Option<VddMode>,
) -> Result<VddState, String> {
    if count.is_none() && resolutions.is_none() && mode.is_none() {
        return Err("No Virtual Display Driver change was requested.".to_string());
    }
    static APPLY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = APPLY_LOCK.lock().await;
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (count, resolutions, mode);
        Err("Virtual Display Driver control is only available on Windows.".to_string())
    }
    #[cfg(target_os = "windows")]
    {
        let path = PathBuf::from(SETTINGS_PATH);
        let prepared = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                let next = apply_settings_at(&path, count, resolutions.as_deref(), mode)?;
                reload_driver(next.count)?;
                Ok::<_, String>(next)
            })
            .await
            .map_err(|error| format!("VDD settings task failed: {error}"))??
        };
        if let Err(error) =
            wait_for_reload(prepared.count, std::time::Duration::from_secs(30)).await
        {
            log::warn!(
                target: "display",
                "Virtual Display Driver reload did not finish cleanly: {error}"
            );
            return Err(error);
        }
        log::info!(
            target: "display",
            "Virtual Display Driver updated: {} virtual display(s), {} resolution(s), {} mode.",
            prepared.count,
            prepared.resolutions.len(),
            prepared.edid.mode.as_str()
        );
        let mut state = snapshot().await;
        state.online = true;
        state.editable = true;
        state.count = prepared.count;
        state.resolutions = prepared.resolutions;
        state.edid = VddEdidState {
            supported: prepared.edid.supported,
            mode: prepared.edid.mode,
            profile_available: prepared.edid.supported
                && edid_profile_exists(&path, &prepared.edid.profile_path),
            profile_path: prepared.edid.profile_path,
        };
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<vdd_settings>
  <monitors>
    <count>2</count>
  </monitors>
  <gpu>
    <friendlyname>default</friendlyname>
  </gpu>
  <resolutions>
    <resolution>
      <width>1280</width>
      <height>800</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
      <refresh_rate>59.94</refresh_rate>
    </resolution>
  </resolutions>
  <options>
    <HardwareCursor>true</HardwareCursor>
  </options>
</vdd_settings>
"#;

    #[test]
    fn parses_count_and_resolutions_preserving_multiple_refresh_rates() {
        let config = parse_vdd_xml(SAMPLE).expect("sample parses");
        assert_eq!(config.count, 2);
        assert_eq!(config.resolutions.len(), 2);
        assert_eq!(config.resolutions[0].width, 1280);
        assert_eq!(config.resolutions[0].refresh_rates, vec![60.0]);
        assert_eq!(config.resolutions[1].refresh_rates, vec![60.0, 59.94]);
        assert!(!config.edid.supported);
        assert_eq!(config.edid.mode, VddMode::Manual);
    }

    const EDID_SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<vdd_settings>
  <monitors><count>2</count></monitors>
  <resolutions>
    <resolution><width>1280</width><height>800</height><refresh_rate>60</refresh_rate></resolution>
  </resolutions>
  <edid_integration>
    <enabled>false</enabled>
    <auto_configure_from_edid>false</auto_configure_from_edid>
    <edid_profile_path>EDID/monitor_profile.xml</edid_profile_path>
  </edid_integration>
  <auto_resolutions>
    <enabled>false</enabled>
    <source_priority>manual</source_priority>
  </auto_resolutions>
</vdd_settings>
"#;

    #[test]
    fn edid_mode_rewrites_the_edid_sections_and_reads_back() {
        let initial = parse_vdd_xml(EDID_SAMPLE).expect("edid sample parses");
        assert!(initial.edid.supported);
        assert_eq!(initial.edid.mode, VddMode::Manual);
        assert_eq!(initial.edid.profile_path, "EDID/monitor_profile.xml");
        let edid = rewrite_vdd_xml(EDID_SAMPLE, None, None, None, Some(VddMode::Edid))
            .expect("edid mode rewrites");
        let parsed = parse_vdd_xml(&edid).expect("still parses");
        assert_eq!(parsed.edid.mode, VddMode::Edid);
        assert!(edid.contains("<source_priority>edid</source_priority>"));
        assert!(edid.contains("<enabled>false</enabled>"));
        let combined = rewrite_vdd_xml(&edid, None, None, None, Some(VddMode::Combined))
            .expect("combined mode rewrites");
        assert_eq!(
            parse_vdd_xml(&combined).expect("still parses").edid.mode,
            VddMode::Combined
        );
        let manual = rewrite_vdd_xml(&combined, None, None, None, Some(VddMode::Manual))
            .expect("manual mode rewrites");
        let parsed = parse_vdd_xml(&manual).expect("still parses");
        assert_eq!(parsed.edid.mode, VddMode::Manual);
        assert!(manual.contains("<source_priority>manual</source_priority>"));
    }

    #[test]
    fn edid_mode_is_refused_when_the_settings_have_no_edid_sections() {
        assert!(rewrite_vdd_xml(SAMPLE, None, None, None, Some(VddMode::Edid)).is_err());
    }

    #[test]
    fn a_configured_zero_count_reads_as_the_drivers_single_monitor() {
        let zero = SAMPLE.replace("<count>2</count>", "<count>0</count>");
        let config = parse_vdd_xml(&zero).expect("zero-count settings parse");
        assert_eq!(config.count, MIN_DISPLAYS);
        assert_eq!(config.count, 1);
        let rewritten = rewrite_vdd_xml(&zero, None, Some(&config.resolutions), None, None)
            .expect("resolutions-only save works with a stale zero count");
        assert_eq!(parse_vdd_xml(&rewritten).expect("still parses").count, 1);
    }

    #[test]
    fn rewriting_changes_only_count_and_resolutions() {
        let updated = rewrite_vdd_xml(
            SAMPLE,
            Some(3),
            Some(&[VddResolution {
                width: 1440,
                height: 900,
                refresh_rates: vec![60.0],
            }]),
            None,
            None,
        )
        .expect("rewrites");
        let config = parse_vdd_xml(&updated).expect("still parses");
        assert_eq!(config.count, 3);
        assert_eq!(
            config.resolutions,
            vec![VddResolution {
                width: 1440,
                height: 900,
                refresh_rates: vec![60.0],
            }]
        );
        assert!(updated.contains("<friendlyname>default</friendlyname>"));
        assert!(updated.contains("<HardwareCursor>true</HardwareCursor>"));
    }

    #[test]
    fn invalid_resolutions_and_counts_are_refused() {
        assert!(validate_resolutions(&[]).is_err());
        assert!(
            validate_resolutions(&[VddResolution {
                width: 1367,
                height: 768,
                refresh_rates: vec![60.0],
            }])
            .is_err()
        );
        assert!(
            validate_resolutions(&[
                VddResolution {
                    width: 1280,
                    height: 800,
                    refresh_rates: vec![60.0],
                },
                VddResolution {
                    width: 1280,
                    height: 800,
                    refresh_rates: vec![90.0],
                },
            ])
            .is_err()
        );
        assert!(rewrite_vdd_xml(SAMPLE, Some(0), None, None, None).is_err());
        assert!(rewrite_vdd_xml(SAMPLE, Some(99), None, None, None).is_err());
        assert!(
            rewrite_vdd_xml(
                SAMPLE,
                None,
                Some(&[VddResolution {
                    width: 1280,
                    height: 800,
                    refresh_rates: vec![300.0],
                }]),
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn settings_apply_backs_up_and_rewrites_a_temporary_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("vdd_settings.xml");
        std::fs::write(&path, SAMPLE).expect("write sample");
        let next = apply_settings_at(
            &path,
            Some(1),
            Some(&[VddResolution {
                width: 1920,
                height: 1080,
                refresh_rates: vec![60.0],
            }]),
            None,
        )
        .expect("apply");
        assert_eq!(next.count, 1);
        let written = std::fs::read_to_string(&path).expect("read rewritten");
        assert_eq!(parse_vdd_xml(&written).expect("parse").count, 1);
        let backups = std::fs::read_dir(dir.path().join("Backups"))
            .expect("backup directory")
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn edid_profile_modes_generate_the_driver_list_and_manual_list_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("vdd_settings.xml");
        std::fs::write(&path, EDID_SAMPLE).expect("write settings");
        std::fs::create_dir_all(dir.path().join("EDID")).expect("create EDID folder");
        let profile = dir.path().join("EDID/monitor_profile.xml");
        let original_profile = r#"<?xml version="1.0" encoding="utf-8"?>
<IddCxMonitorConfig>
  <MonitorModes>
    <MonitorMode><Width>640</Width><Height>480</Height><RefreshRate>60.000</RefreshRate><RefreshRateMultiplier>1000</RefreshRateMultiplier><NominalRefreshRate>60</NominalRefreshRate></MonitorMode>
    <MonitorMode><Width>1600</Width><Height>900</Height><RefreshRate>60.000</RefreshRate><RefreshRateMultiplier>1000</RefreshRateMultiplier><NominalRefreshRate>60</NominalRefreshRate></MonitorMode>
    <MonitorMode><Width>1920</Width><Height>1080</Height><RefreshRate>59.940</RefreshRate><RefreshRateMultiplier>999</RefreshRateMultiplier><NominalRefreshRate>60</NominalRefreshRate></MonitorMode>
    <MonitorMode><Width>1920</Width><Height>1080</Height><RefreshRate>50.000</RefreshRate><RefreshRateMultiplier>1000</RefreshRateMultiplier><NominalRefreshRate>50</NominalRefreshRate></MonitorMode>
    <MonitorMode><Width>3840</Width><Height>2160</Height><RefreshRate>7.000</RefreshRate><RefreshRateMultiplier>1000</RefreshRateMultiplier><NominalRefreshRate>7</NominalRefreshRate></MonitorMode>
  </MonitorModes>
</IddCxMonitorConfig>
"#;
        std::fs::write(&profile, original_profile).expect("write profile");
        let next = apply_settings_at(&path, None, None, Some(VddMode::Edid))
            .expect("enabling EDID generates the driver list");
        assert_eq!(next.edid.mode, VddMode::Edid);
        assert_eq!(next.resolutions[0].width, 1920);
        assert_eq!(next.resolutions[0].height, 1080);
        assert_eq!(next.resolutions[0].refresh_rates, vec![59.94, 50.0]);
        assert_eq!(
            next.resolutions
                .iter()
                .map(|entry| (entry.width, entry.height))
                .collect::<Vec<_>>(),
            vec![(1920, 1080), (1600, 900), (640, 480)]
        );
        assert_eq!(next.manual_resolutions[0].width, 1280);
        let written = std::fs::read_to_string(&path).expect("read settings");
        assert!(
            written
                .contains("<selkies_manual_resolutions>1280x800@60</selkies_manual_resolutions>")
        );
        assert!(written.contains("<source_priority>edid</source_priority>"));
        assert!(written.contains("<auto_configure_from_edid>false</auto_configure_from_edid>"));
        assert_eq!(
            std::fs::read_to_string(&profile).expect("read profile"),
            original_profile
        );
        let manual = apply_settings_at(&path, None, None, Some(VddMode::Manual))
            .expect("switching back restores the manual list");
        assert_eq!(manual.edid.mode, VddMode::Manual);
        assert_eq!(manual.resolutions.len(), 1);
        assert_eq!(manual.resolutions[0].width, 1280);
        let edited = std::fs::read_to_string(&path)
            .expect("read settings")
            .replace("<width>1280</width>", "<width>1440</width>")
            .replace("<height>800</height>", "<height>900</height>");
        std::fs::write(&path, edited).expect("edit manual resolutions");
        let again = apply_settings_at(&path, None, None, Some(VddMode::Edid))
            .expect("manual edits survive the stale saved marker");
        assert_eq!(again.manual_resolutions[0].width, 1440);
        assert_eq!(again.manual_resolutions[0].height, 900);
    }

    #[test]
    fn count_only_save_leaves_resolutions_modes_and_global_refresh_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("vdd_settings.xml");
        let xml = EDID_SAMPLE.replace(
            "<resolutions>",
            "<global><g_refresh_rate>120</g_refresh_rate></global>\n  <resolutions>",
        );
        std::fs::write(&path, xml).expect("write settings");
        let next = apply_settings_at(&path, Some(3), None, None).expect("count-only apply");
        assert_eq!(next.count, 3);
        assert_eq!(next.resolutions[0].width, 1280);
        let written = std::fs::read_to_string(&path).expect("read settings");
        assert!(written.contains("<g_refresh_rate>120</g_refresh_rate>"));
        assert!(written.contains("<width>1280</width>"));
        assert!(written.contains("<source_priority>manual</source_priority>"));
    }

    #[test]
    fn manual_resolution_save_does_not_write_the_edid_manual_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("vdd_settings.xml");
        std::fs::write(&path, EDID_SAMPLE).expect("write settings");
        let next = apply_settings_at(
            &path,
            None,
            Some(&[VddResolution {
                width: 1440,
                height: 900,
                refresh_rates: vec![60.0],
            }]),
            None,
        )
        .expect("manual save");
        assert_eq!(next.resolutions[0].width, 1440);
        let written = std::fs::read_to_string(&path).expect("read settings");
        assert!(!written.contains("selkies_manual_resolutions"));
    }

    #[test]
    fn enabling_edid_refuses_a_missing_profile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("vdd_settings.xml");
        std::fs::write(&path, EDID_SAMPLE).expect("write settings");
        assert!(apply_settings_at(&path, None, None, Some(VddMode::Edid)).is_err());
        let written = std::fs::read_to_string(&path).expect("read settings");
        assert!(written.contains("<source_priority>manual</source_priority>"));
    }
}
