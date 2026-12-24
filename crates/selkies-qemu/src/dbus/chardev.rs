// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Native QEMU D-Bus `org.qemu.Display1.Chardev` discovery and `org.qemu.usbredir` stream handover.
//!
//! When QEMU is launched with `-chardev dbus,id=<id>,name=org.qemu.usbredir` (or a suffixed name
//! such as `org.qemu.usbredir.hid` or `org.qemu.usbredir.webcam`), QEMU exports
//! `/org/qemu/Display1/Chardev_<id>` under the D-Bus `ObjectManager` at `/org/qemu/Display1`.
//!
//! This module discovers those chardevs via `org.freedesktop.DBus.ObjectManager.GetManagedObjects`,
//! passes one end of a Unix socket pair via `org.qemu.Display1.Chardev.Register(h)`, and drives
//! the local end directly with [`crate::usbredir::run_session`] without creating extra Unix
//! sockets on disk.

#![forbid(unsafe_code)]

use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::time::sleep;
use zbus::fdo::ManagedObjects;
use zbus::{Connection, OwnedVariant};

use crate::usbredir::{DeviceRuntime, UsbRedirDevice, run_session};

/// Root object path implementing `org.freedesktop.DBus.ObjectManager` in QEMU.
pub const DISPLAY_ROOT_PATH: &str = "/org/qemu/Display1";
/// Standard D-Bus `ObjectManager` interface name.
pub const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";
/// QEMU D-Bus character device interface name.
pub const CHARDEV_INTERFACE: &str = "org.qemu.Display1.Chardev";
/// Prefix used by QEMU for exported chardev object paths.
pub const CHARDEV_PATH_PREFIX: &str = "/org/qemu/Display1/Chardev_";
/// QEMU `org.qemu.usbredir` chardev FQDN prefix.
pub const USBREDIR_NAME_PREFIX: &str = "org.qemu.usbredir";

const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const HEALTHY_SESSION_RESET: Duration = Duration::from_secs(10);

/// Metadata for one `org.qemu.Display1.Chardev` object returned by `GetManagedObjects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DBusChardevInfo {
    /// Full D-Bus object path (e.g. `/org/qemu/Display1/Chardev_usbr0`).
    pub object_path: String,
    /// QEMU chardev `id` extracted from `Chardev_<id>` (empty if non-standard).
    pub id: String,
    /// `Name` property (FQDN such as `org.qemu.usbredir.hid` or `org.qemu.usbredir.webcam`).
    pub name: String,
    /// `FEOpened` property (whether the QEMU frontend is attached; defaults to `true`).
    pub fe_opened: bool,
    /// `Echo` property (defaults to `false`).
    pub echo: bool,
    /// `Owner` property (non-empty when another D-Bus client already owns the stream).
    pub owner: String,
}

/// Returns `true` when `name` identifies a QEMU `usbredir` D-Bus chardev
/// (`org.qemu.usbredir` or `org.qemu.usbredir.<kind>`).
pub fn is_usbredir_chardev(name: &str) -> bool {
    name == USBREDIR_NAME_PREFIX
        || name
            .strip_prefix(USBREDIR_NAME_PREFIX)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Infers which virtual [`UsbRedirDevice`] profile to attach to a discovered
/// `org.qemu.usbredir` chardev.
///
/// Precedence:
/// 1. Explicit `Name` suffix after `org.qemu.usbredir.` (e.g. `.webcam`, `.uvc`, `.hid`, `.input`).
/// 2. Semantic hint in the QEMU chardev `id` (e.g. `usbr_cam`, `usbr_hid`).
/// 3. Defaults to [`UsbRedirDevice::HidComposite`].
pub fn infer_usbredir_device(info: &DBusChardevInfo) -> UsbRedirDevice {
    if let Some(suffix) = info
        .name
        .strip_prefix(USBREDIR_NAME_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        && let Some(kind) = match_device_hint(suffix)
    {
        return kind;
    }
    if let Some(kind) = match_device_hint(&info.id) {
        return kind;
    }
    UsbRedirDevice::HidComposite
}

fn match_device_hint(raw: &str) -> Option<UsbRedirDevice> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("webcam") || lower.contains("uvc") || lower.contains("cam") {
        return Some(UsbRedirDevice::Webcam);
    }
    if lower.contains("hid")
        || lower.contains("composite")
        || lower.contains("input")
        || lower.contains("keyboard")
        || lower.contains("kbd")
        || lower.contains("tablet")
        || lower.contains("mouse")
    {
        return Some(UsbRedirDevice::HidComposite);
    }
    None
}

/// Extracts all `org.qemu.Display1.Chardev` entries from a `GetManagedObjects` map, sorted
/// deterministically by object path.
pub fn extract_managed_chardevs(objects: &ManagedObjects) -> Vec<DBusChardevInfo> {
    let mut out = Vec::new();
    for (object_path, interfaces) in objects {
        let Some(props) = interfaces
            .iter()
            .find(|(iface, _)| iface.as_str() == CHARDEV_INTERFACE)
            .map(|(_, props)| props)
        else {
            continue;
        };
        let path_str = object_path.as_str();
        let id = path_str
            .strip_prefix(CHARDEV_PATH_PREFIX)
            .unwrap_or("")
            .to_owned();
        let name = variant_string(props.get("Name")).unwrap_or_default();
        let owner = variant_string(props.get("Owner")).unwrap_or_default();
        let fe_opened = variant_bool(props.get("FEOpened")).unwrap_or(true);
        let echo = variant_bool(props.get("Echo")).unwrap_or(false);
        out.push(DBusChardevInfo {
            object_path: path_str.to_owned(),
            id,
            name,
            fe_opened,
            echo,
            owner,
        });
    }
    out.sort_by(|a, b| a.object_path.cmp(&b.object_path));
    out
}

fn variant_string(value: Option<&OwnedVariant>) -> Option<String> {
    let value = value?.clone();
    String::try_from(value).ok()
}

fn variant_bool(value: Option<&OwnedVariant>) -> Option<bool> {
    let value = value?.clone();
    bool::try_from(value).ok()
}

/// Queries `/org/qemu/Display1` via `ObjectManager.GetManagedObjects` and returns all exported
/// `org.qemu.Display1.Chardev` objects.
///
/// # Errors
///
/// Returns an error if the peer does not implement `ObjectManager` at `/org/qemu/Display1` or the
/// reply cannot be decoded.
pub async fn discover_managed_chardevs(
    connection: &Connection,
    destination: Option<&str>,
) -> Result<Vec<DBusChardevInfo>, String> {
    let reply = connection
        .call_method(
            destination,
            DISPLAY_ROOT_PATH,
            Some(OBJECT_MANAGER_INTERFACE),
            "GetManagedObjects",
            &(),
        )
        .await
        .map_err(|error| format!("GetManagedObjects on {DISPLAY_ROOT_PATH}: {error}"))?;
    let objects: ManagedObjects = reply
        .body()
        .deserialize()
        .map_err(|error| format!("decode GetManagedObjects reply: {error}"))?;
    Ok(extract_managed_chardevs(&objects))
}

/// Discovers unclaimed `org.qemu.usbredir*` D-Bus chardevs on QEMU and maps each to its virtual
/// [`UsbRedirDevice`], keeping at most one chardev per device kind.
///
/// # Errors
///
/// Returns an error if `ObjectManager.GetManagedObjects` fails.
pub async fn discover_usbredir_chardevs(
    connection: &Connection,
    destination: Option<&str>,
) -> Result<Vec<(DBusChardevInfo, UsbRedirDevice)>, String> {
    let all = discover_managed_chardevs(connection, destination).await?;
    Ok(select_usbredir_chardevs(all))
}

/// Filters and deduplicates raw chardev entries into the attachable `org.qemu.usbredir*` set.
pub fn select_usbredir_chardevs(
    chardevs: Vec<DBusChardevInfo>,
) -> Vec<(DBusChardevInfo, UsbRedirDevice)> {
    let mut selected = Vec::new();
    let mut has_hid = false;
    let mut has_webcam = false;

    for info in chardevs {
        if !is_usbredir_chardev(&info.name) {
            continue;
        }
        if !info.owner.is_empty() {
            warn!(
                target: "usbredir",
                "skipping QEMU D-Bus chardev {} ({:?}): already owned by {:?}",
                info.object_path,
                info.name,
                info.owner
            );
            continue;
        }
        let kind = infer_usbredir_device(&info);
        let duplicate = match kind {
            UsbRedirDevice::HidComposite => {
                let dup = has_hid;
                has_hid = true;
                dup
            }
            UsbRedirDevice::Webcam => {
                let dup = has_webcam;
                has_webcam = true;
                dup
            }
        };
        if duplicate {
            warn!(
                target: "usbredir",
                "skipping duplicate QEMU D-Bus usbredir chardev {} ({:?}) for {kind}",
                info.object_path,
                info.name
            );
            continue;
        }
        selected.push((info, kind));
    }
    selected
}

/// Calls `org.qemu.Display1.Chardev.Register(fd)` on `object_path` with one end of a fresh Unix
/// socket pair and returns the local [`UnixStream`] ready for `usbredir` framing.
///
/// # Errors
///
/// Returns an error if creating the socket pair, calling `Register`, or adopting the local end
/// fails.
pub async fn register_chardev(
    connection: &Connection,
    destination: Option<&str>,
    object_path: &str,
) -> Result<UnixStream, String> {
    let (local, peer) = StdUnixStream::pair()
        .map_err(|error| format!("create chardev socket pair for {object_path}: {error}"))?;
    local
        .set_nonblocking(true)
        .map_err(|error| format!("set nonblocking on chardev socket for {object_path}: {error}"))?;
    let fd = zbus::Fd::from(&peer);
    connection
        .call_method(
            destination,
            object_path,
            Some(CHARDEV_INTERFACE),
            "Register",
            &fd,
        )
        .await
        .map_err(|error| format!("Chardev.Register({object_path}): {error}"))?;
    drop(fd);
    drop(peer);
    UnixStream::from_std(local)
        .map_err(|error| format!("adopt tokio UnixStream for {object_path}: {error}"))
}

/// Supervises one `org.qemu.Display1.Chardev` `usbredir` session until `shutdown` or control
/// connection closure, re-registering with bounded backoff if QEMU drops the stream.
pub async fn run_chardev_session(
    connection: Connection,
    destination: Option<String>,
    info: DBusChardevInfo,
    rt: Arc<DeviceRuntime>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = RETRY_INITIAL;
    while !*shutdown.borrow() {
        let stream = tokio::select! {
            res = register_chardev(&connection, destination.as_deref(), &info.object_path) => res,
            _ = shutdown.changed() => break,
            _ = connection.closed() => break,
        };
        match stream {
            Ok(stream) => {
                info!(
                    target: "usbredir",
                    "registered QEMU D-Bus chardev {} ({:?}) as {}",
                    info.object_path,
                    info.name,
                    rt.kind()
                );
                let started = Instant::now();
                let res = run_session(stream, &rt, &mut shutdown).await;
                rt.clear_ready();
                match res {
                    Ok(()) => {
                        debug!(
                            target: "usbredir",
                            "usbredir chardev {} shut down cleanly",
                            info.object_path
                        );
                        break;
                    }
                    Err(error) => {
                        warn!(
                            target: "usbredir",
                            "usbredir chardev {} ({}) ended: {error}",
                            info.object_path,
                            rt.kind()
                        );
                    }
                }
                if started.elapsed() > HEALTHY_SESSION_RESET {
                    backoff = RETRY_INITIAL;
                }
            }
            Err(error) => {
                warn!(
                    target: "usbredir",
                    "failed to register QEMU D-Bus chardev {}: {error}",
                    info.object_path
                );
            }
        }
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = shutdown.changed() => break,
            _ = connection.closed() => break,
        }
        backoff = (backoff * 2).min(RETRY_MAX);
    }
    rt.clear_ready();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, name: &str, owner: &str) -> DBusChardevInfo {
        DBusChardevInfo {
            object_path: format!("{CHARDEV_PATH_PREFIX}{id}"),
            id: id.to_owned(),
            name: name.to_owned(),
            fe_opened: true,
            echo: false,
            owner: owner.to_owned(),
        }
    }

    #[test]
    fn matches_usbredir_chardev_names_strictly() {
        assert!(is_usbredir_chardev("org.qemu.usbredir"));
        assert!(is_usbredir_chardev("org.qemu.usbredir.hid"));
        assert!(is_usbredir_chardev("org.qemu.usbredir.input"));
        assert!(is_usbredir_chardev("org.qemu.usbredir.webcam"));
        assert!(!is_usbredir_chardev("org.qemu.usbredir2"));
        assert!(!is_usbredir_chardev("org.qemu.console.serial.0"));
        assert!(!is_usbredir_chardev("com.redhat.spice.0"));
    }

    #[test]
    fn infers_device_from_name_suffix_then_id_then_default() {
        assert_eq!(
            infer_usbredir_device(&info("usbr0", "org.qemu.usbredir.webcam", "")),
            UsbRedirDevice::Webcam
        );
        assert_eq!(
            infer_usbredir_device(&info("usbr0", "org.qemu.usbredir.uvc", "")),
            UsbRedirDevice::Webcam
        );
        assert_eq!(
            infer_usbredir_device(&info("usbr_cam0", "org.qemu.usbredir", "")),
            UsbRedirDevice::Webcam
        );
        assert_eq!(
            infer_usbredir_device(&info("usbr_hid", "org.qemu.usbredir.hid", "")),
            UsbRedirDevice::HidComposite
        );
        assert_eq!(
            infer_usbredir_device(&info("usbr0", "org.qemu.usbredir.input", "")),
            UsbRedirDevice::HidComposite
        );
        assert_eq!(
            infer_usbredir_device(&info("usbr0", "org.qemu.usbredir", "")),
            UsbRedirDevice::HidComposite
        );
    }

    #[test]
    fn selects_unowned_unique_usbredir_chardevs_and_skips_others() {
        let selected = select_usbredir_chardevs(vec![
            info("serial0", "org.qemu.console.serial.0", ""),
            info("usbr_owned", "org.qemu.usbredir.hid", ":1.42"),
            info("usbr_hid0", "org.qemu.usbredir.hid", ""),
            info("usbr_hid1", "org.qemu.usbredir.input", ""),
            info("usbr_cam0", "org.qemu.usbredir.webcam", ""),
            info("usbr_cam1", "org.qemu.usbredir.uvc", ""),
        ]);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].0.id, "usbr_hid0");
        assert_eq!(selected[0].1, UsbRedirDevice::HidComposite);
        assert_eq!(selected[1].0.id, "usbr_cam0");
        assert_eq!(selected[1].1, UsbRedirDevice::Webcam);
    }
}
