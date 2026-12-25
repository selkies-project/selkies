/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Which GPU renders and encodes: the render nodes the process has, the one a setting names or
//! picks, and the hardware encoders on it.

use crate::encoders;

/// Read the kernel driver bound to a render node for encoder routing.
///
/// An `nvidia` driver name routes to NVENC; anything else routes to VA-API. The name is
/// lowercased for case-insensitive substring matching, and is empty when the node has no driver
/// link (treated as "no detectable GPU" by the selection logic).
///
/// sysfs lists every card the kernel sees, not the ones this process was given: a container
/// handed a single GPU still finds the host's others under `/sys/class/drm`. A driver read
/// from a node with no device file would route the encoder at hardware it cannot open, so an
/// absent node answers the same as an unknown one.
///
/// # Arguments
///
/// * `card_index` - DRM card index (maps to `/sys/class/drm/renderD{128 + card_index}`).
///
/// # Returns
///
/// Lowercased driver name, or an empty string if the node is unusable or has no driver link.
pub(crate) fn get_gpu_driver(card_index: i32) -> String {
    if !std::path::Path::new(&render_node_path(card_index)).exists() {
        return String::new();
    }
    let path = format!(
        "/sys/class/drm/{}/device/driver",
        render_node_name(card_index)
    );
    match std::fs::read_link(&path) {
        Ok(link_path) => link_path.to_string_lossy().to_lowercase(),
        Err(_) => String::new(),
    }
}

/// Whether an encode node's driver name routes to NVENC: NVIDIA, or unknown (no readable
/// render-node sysfs entry, the usual shape of an NVIDIA container without /dev/dri), so the
/// NVENC attempt runs before the CPU fallback. Any other named driver routes to VA-API. Shared
/// by the X11 and Wayland paths so both pick the same encoder for the same node.
pub(crate) fn driver_selects_nvenc(encode_driver: &str) -> bool {
    encode_driver.is_empty() || encode_driver.contains("nvidia")
}

/// A DRM card's identity as the kernel reports it, read from the device's
/// sysfs `uevent` (DRIVER=, PCI_ID=, OF_COMPATIBLE_n=) with per-file fallbacks
/// (`vendor`, `modalias`, the `driver` symlink). uevent is uniform across buses
/// (PCI, platform/devicetree, USB) and readable in unprivileged containers.
struct CardIdentity {
    driver: String,
    pci_vendor: Option<u32>,
    compatibles: Vec<String>,
}

/// Read a DRM card's `CardIdentity` from sysfs.
///
/// The device's `uevent` file is the primary source (`DRIVER=`, `PCI_ID=`, `OF_COMPATIBLE_n=`)
/// because it is uniform across buses and readable in unprivileged containers. Each field has a
/// fallback for cards whose `uevent` omits it: the `vendor` file for the PCI vendor, `modalias`
/// (`of:...C<compatible>`) for the devicetree compatibles, and the `driver` symlink for the name.
fn read_card_identity(device: &std::path::Path) -> CardIdentity {
    let mut id = CardIdentity {
        driver: String::new(),
        pci_vendor: None,
        compatibles: Vec::new(),
    };
    if let Ok(uevent) = std::fs::read_to_string(device.join("uevent")) {
        for line in uevent.lines() {
            if let Some(v) = line.strip_prefix("DRIVER=") {
                id.driver = v.trim().to_lowercase();
            } else if let Some(v) = line.strip_prefix("PCI_ID=") {
                id.pci_vendor = v
                    .split(':')
                    .next()
                    .and_then(|h| u32::from_str_radix(h, 16).ok());
            } else if line.starts_with("OF_COMPATIBLE_")
                && !line.starts_with("OF_COMPATIBLE_N")
                && let Some(v) = line.split_once('=').map(|x| x.1)
            {
                id.compatibles.push(v.trim().to_lowercase());
            }
        }
    }
    if id.pci_vendor.is_none() {
        id.pci_vendor = std::fs::read_to_string(device.join("vendor"))
            .ok()
            .and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
    }
    if id.compatibles.is_empty()
        && let Ok(modalias) = std::fs::read_to_string(device.join("modalias"))
    {
        let modalias = modalias.trim();
        if let Some(rest) = modalias.strip_prefix("of:") {
            id.compatibles
                .extend(rest.split('C').skip(1).map(|c| c.to_lowercase()));
        }
    }
    if id.driver.is_empty() {
        id.driver = std::fs::read_link(device.join("driver"))
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
    }
    id
}

/// Human vendor name -> PCI vendor IDs. The kernel has no such table (the
/// grouping is conventional), and pci.ids/hwdata is often absent in containers,
/// so this is the one mapping that must be embedded — kept to the names only.
const VENDOR_PCI_IDS: &[(&str, &[u32])] = &[
    ("nvidia", &[0x10de, 0x12d2]),
    ("amd", &[0x1002, 0x1022]),
    ("ati", &[0x1002]),
    ("intel", &[0x8086, 0x8087]),
    ("arm", &[0x13b5]),
    ("qualcomm", &[0x5143, 0x17cb]),
    ("broadcom", &[0x14e4]),
    ("apple", &[0x106b]),
    ("mediatek", &[0x14c3]),
    ("samsung", &[0x144d]),
    ("vmware", &[0x15ad]),
    ("microsoft", &[0x1414]),
    ("virtio", &[0x1af4]),
];

/// Human name -> devicetree vendor prefix, only where they differ (a token
/// equal to the prefix itself, e.g. "qcom" or "rockchip", matches directly).
const OF_PREFIX_ALIASES: &[(&str, &str)] = &[
    ("mali", "arm"),
    ("qualcomm", "qcom"),
    ("adreno", "qcom"),
    ("broadcom", "brcm"),
    ("videocore", "brcm"),
    ("imagination", "img"),
    ("powervr", "img"),
];

/// Does a card match the requested token? Accepted token forms, checked against
/// the identity the kernel itself reports: a kernel DRIVER name (exact, no
/// table), a raw PCI vendor ID ("0x10de"/"10de"), a devicetree vendor prefix
/// (literal first segment of any compatible), or a human vendor name resolved
/// through the small embedded alias maps above.
fn card_matches_token(token: &str, id: &CardIdentity) -> bool {
    if !id.driver.is_empty() && token == id.driver {
        return true;
    }
    if let Some(vid) = id.pci_vendor {
        if u32::from_str_radix(token.trim_start_matches("0x"), 16) == Ok(vid) {
            return true;
        }
        if let Some((_, ids)) = VENDOR_PCI_IDS.iter().find(|(n, _)| *n == token)
            && ids.contains(&vid)
        {
            return true;
        }
    }
    if !id.compatibles.is_empty() {
        let prefix = OF_PREFIX_ALIASES
            .iter()
            .find(|(n, _)| *n == token)
            .map(|(_, p)| *p)
            .unwrap_or(token);
        let want = format!("{prefix},");
        if id.compatibles.iter().any(|c| c.starts_with(&want)) {
            return true;
        }
    }
    false
}

/// Parse an auto-GPU request (the CaptureSettings `auto_gpu` field, which selkies
/// fills from --auto-gpu / SELKIES_AUTO_GPU). `None` = disabled; `Some(None)` =
/// pick the first GPU overall ("true"); `Some(Some(token))` = pick the first GPU
/// whose kernel identity matches the case-insensitive token (vendor name, kernel
/// driver name, devicetree vendor prefix, or raw PCI vendor id).
pub(crate) fn parse_auto_gpu(value: &str) -> Option<Option<String>> {
    let value = value.to_lowercase();
    match value.as_str() {
        "" | "false" | "0" | "off" | "no" => None,
        "true" | "1" | "on" | "yes" => Some(None),
        token => Some(Some(token.to_string())),
    }
}

/// The render node an `auto_gpu` request picks: None where the request is off or matches
/// no node.
pub(crate) fn auto_render_node(auto_gpu: &str) -> Option<String> {
    auto_select_render_node(parse_auto_gpu(auto_gpu)?.as_deref())
}

/// The device name of render node `index`, `renderD{128 + index}`. The minor is counted in
/// i64, so every index names a node, one the kernel never made as well, which then fails as
/// missing.
pub fn render_node_name(index: i32) -> String {
    format!("renderD{}", 128 + i64::from(index))
}

/// The device path of render node `index` (`render_node_name`).
pub fn render_node_path(index: i32) -> String {
    format!("/dev/dri/{}", render_node_name(index))
}

/// The index `encode_node_index` counts a render node path by (`render_node_path`).
pub(crate) fn render_node_index(path: &str) -> Option<i32> {
    let minor = path.strip_prefix("/dev/dri/renderD")?.parse::<i64>().ok()?;
    i32::try_from(minor.checked_sub(128)?).ok()
}

/// The index of the first render node present, which a capture that names none encodes on:
/// renderD128 need not exist, as in a container handed one GPU of several.
pub(crate) fn first_render_node_index() -> Option<i32> {
    render_node_index(&auto_select_render_node(None)?)
}

/// Resolve a usable `/dev/dri/renderD*` node, optionally matching a vendor/driver token.
///
/// Cards under `/sys/class/drm` are walked in numeric order, skipping cards with no render node
/// (e.g. IPMI/VGA). When `/sys/class/drm` is unreadable (container without `/sys`), falls
/// through to scanning `/dev/dri` directly — that fallback has no device identity so a `token`
/// request cannot be satisfied there.
///
/// # Arguments
///
/// * `token` - Optional vendor/driver filter: a kernel driver name, PCI vendor ID (`"0x10de"`),
///   devicetree vendor prefix, or human vendor name (`"nvidia"`, `"intel"`). `None` picks the
///   first available node.
///
/// # Returns
///
/// A `/dev/dri/renderD*` path, or `None` if no matching node exists.
pub(crate) fn auto_select_render_node(token: Option<&str>) -> Option<String> {
    let mut cards: Vec<(u32, std::path::PathBuf)> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let num = e
                .file_name()
                .into_string()
                .ok()?
                .strip_prefix("card")?
                .parse::<u32>()
                .ok()?;
            Some((num, e.path()))
        })
        .collect();
    cards.sort_by_key(|(n, _)| *n);
    for (_, path) in &cards {
        if let Some(t) = token
            && !card_matches_token(t, &read_card_identity(&path.join("device")))
        {
            continue;
        }
        if let Ok(drm_entries) = std::fs::read_dir(path.join("device/drm")) {
            for de in drm_entries.flatten() {
                let name = de.file_name().into_string().unwrap_or_default();
                if name.starts_with("renderD") {
                    let dev = format!("/dev/dri/{}", name);
                    if std::path::Path::new(&dev).exists() {
                        return Some(dev);
                    }
                }
            }
        }
    }
    if token.is_some() {
        return None;
    }
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("renderD"))
        .collect();
    nodes.sort();
    nodes.first().map(|n| format!("/dev/dri/{}", n))
}

/// The hardware encoders of the encode node `encode_node_index` names (`-1` for none, below
/// `-1` for the `auto_gpu` pick or the first render node), by codec: the backend's name and
/// the formats it codes the codec in.
pub fn hardware_encoders(encode_node_index: i32, auto_gpu: &str) -> encoders::HardwareEncoders {
    let node = match encode_node_index {
        -1 => return Vec::new(),
        index if index < -1 => auto_render_node(auto_gpu)
            .and_then(|picked| render_node_index(&picked))
            .or_else(first_render_node_index)
            .unwrap_or(0),
        index => index,
    };
    encoders::hardware_encoders(node)
}

#[cfg(test)]
mod encode_node_tests {
    //! How an unset encode node resolves: the index a render node path counts as, and no
    //! pick at all where auto-GPU selection is off.
    use super::{auto_render_node, render_node_index};

    #[test]
    fn render_node_path_counts_from_128() {
        assert_eq!(render_node_index("/dev/dri/renderD128"), Some(0));
        assert_eq!(render_node_index("/dev/dri/renderD130"), Some(2));
        assert_eq!(render_node_index("/dev/dri/card0"), None);
    }

    #[test]
    fn auto_gpu_off_picks_nothing() {
        assert_eq!(auto_render_node("false"), None);
        assert_eq!(auto_render_node(""), None);
    }

    /// An index past every render node, which a Python caller may pass, names a node that
    /// does not exist, and the probe answers for it as for any missing node.
    #[test]
    fn an_index_past_every_render_node_is_probed_as_a_missing_one() {
        assert_eq!(
            super::render_node_path(i32::MAX),
            "/dev/dri/renderD2147483775"
        );
        assert_eq!(
            render_node_index("/dev/dri/renderD2147483775"),
            Some(i32::MAX)
        );
        assert_eq!(render_node_index("/dev/dri/renderD2147483776"), None);
        assert_eq!(
            render_node_index("/dev/dri/renderD-9223372036854775808"),
            None
        );
        let _ = super::hardware_encoders(i32::MAX, "");
    }
}

#[cfg(test)]
mod auto_gpu_token_tests {
    //! Invariant: AUTO_GPU tokens match a card's kernel-reported identity —
    //! driver name exactly (no table), raw PCI vendor ID, devicetree compatible
    //! prefix literally, or a human vendor name via the small embedded aliases —
    //! so users may pass either "amd" or "amdgpu" (etc.) interchangeably.
    use super::{CardIdentity, card_matches_token};

    fn pci(driver: &str, vendor: u32) -> CardIdentity {
        CardIdentity {
            driver: driver.into(),
            pci_vendor: Some(vendor),
            compatibles: vec![],
        }
    }

    fn dt(driver: &str, compatibles: &[&str]) -> CardIdentity {
        CardIdentity {
            driver: driver.into(),
            pci_vendor: None,
            compatibles: compatibles.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn driver_names_match_without_any_table() {
        assert!(card_matches_token("amdgpu", &pci("amdgpu", 0x1002)));
        assert!(card_matches_token(
            "panfrost",
            &dt("panfrost", &["rockchip,rk3399-mali"])
        ));
        assert!(card_matches_token("nouveau", &pci("nouveau", 0x10de)));
        assert!(!card_matches_token("i915", &pci("amdgpu", 0x1002)));
    }

    #[test]
    fn vendor_names_and_raw_ids_match_pci_identity() {
        let nv = pci("nouveau", 0x10de);
        assert!(card_matches_token("nvidia", &nv));
        assert!(card_matches_token("0x10de", &nv));
        assert!(card_matches_token("10de", &nv));
        assert!(!card_matches_token("amd", &nv));
        assert!(card_matches_token("ati", &pci("radeon", 0x1002)));
    }

    #[test]
    fn devicetree_prefixes_match_literally_and_via_aliases() {
        let mali = dt("panfrost", &["rockchip,rk3399-mali", "arm,mali-t860"]);
        assert!(card_matches_token("rockchip", &mali));
        assert!(card_matches_token("arm", &mali));
        assert!(card_matches_token("mali", &mali));
        let adreno = dt("msm", &["qcom,adreno-630", "qcom,adreno"]);
        assert!(card_matches_token("qcom", &adreno));
        assert!(card_matches_token("qualcomm", &adreno));
        assert!(card_matches_token("adreno", &adreno));
        assert!(!card_matches_token("brcm", &adreno));
        assert!(card_matches_token(
            "videocore",
            &dt("v3d", &["brcm,bcm2711-v3d"])
        ));
    }

    #[test]
    fn missing_identity_fields_never_false_match() {
        let bare = CardIdentity {
            driver: String::new(),
            pci_vendor: None,
            compatibles: vec![],
        };
        for t in ["nvidia", "amdgpu", "0x10de", "qcom"] {
            assert!(!card_matches_token(t, &bare));
        }
    }
}
