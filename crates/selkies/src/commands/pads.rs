/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies pads`: install and remove the gamepad driver of `crates/selkies-pads`.
//!
//! The driver has no device of its own to be found, so `install` makes the one it runs for and has
//! Windows install the package that lies in `driver` beside this program. Windows then asks the
//! administrator, once, whether to trust the publisher that signed it; it cannot ask where nobody
//! is there to answer, as in an installer that runs as SYSTEM, and refuses.
//!
//! Until then the device lets nobody in but SYSTEM and Windows' host of user-mode drivers, as the
//! package says. `install` adds the one account whose server makes gamepads, the caller's own
//! unless `--user` names another: whoever opens the device can press a gamepad's buttons in the
//! session at the console.

use std::path::Path;

use selkies_winsec::acl;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DI_NEEDREBOOT, DI_NEEDRESTART, DICD_GENERATE_ID, DICS_FLAG_GLOBAL, DICS_PROPCHANGE,
    DIF_PROPERTYCHANGE, DIF_REGISTERDEVICE, DIF_REMOVE, GUID_DEVCLASS_SYSTEM, HDEVINFO,
    INSTALLFLAG_FORCE, SETUP_DI_GET_CLASS_DEVS_FLAGS, SETUP_DI_REGISTRY_PROPERTY,
    SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W, SP_PROPCHANGE_PARAMS,
    SPDRP_HARDWAREID, SPDRP_SECURITY_SDS, SUOI_FORCEDELETE, SetupDiCallClassInstaller,
    SetupDiCreateDeviceInfoList, SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstallParamsW,
    SetupDiGetDevicePropertyW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceRegistryPropertyW, SetupUninstallOEMInfW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Devices::Properties::DEVPKEY_Device_DriverInfPath;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_AUTHENTICODE_PUBLISHER_NOT_TRUSTED,
    ERROR_AUTHENTICODE_TRUST_NOT_ESTABLISHED,
};
use windows::core::{BOOL, Error, HRESULT, HSTRING};

/// The device the driver runs for, as the package names it.
const HARDWARE_ID: &str = "ROOT\\SelkiesPads";
/// The package, beside this program.
const PACKAGE: &str = "driver\\selkies-pads.inf";

const USAGE: &str = "\
usage: selkies pads install [--user ACCOUNT]
       selkies pads uninstall

install     install Selkies' gamepad driver, which Windows asks an administrator to trust, for the
            server of ACCOUNT, by default your own. Run it again to name another account or after
            an upgrade. The files lie in the folder driver beside this program.
uninstall   take the driver, its device, and its files in Windows away.

Both take a prompt started as administrator.";

/// Runs `selkies pads`; its exit status. `is_service` tells whether the server runs as a service.
pub fn main(args: &[String], prog: &str, is_service: fn() -> bool) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match words.as_slice() {
        ["install"] => install(None, is_service),
        ["install", "--user", account] => install(Some(account), is_service),
        ["uninstall"] => uninstall(),
        ["--help" | "-h", ..] => {
            println!("{USAGE}");
            return 0;
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match done {
        Ok(text) => {
            println!("{prog}: {text}");
            0
        }
        Err(error) => {
            eprintln!("{prog}: {error}");
            1
        }
    }
}

/// What Windows refuses a driver with whose certificate leads to no root it trusts: the lower half
/// of `CERT_E_UNTRUSTEDROOT`, as an error of Windows' own.
const UNTRUSTED_ROOT: HRESULT = HRESULT(0x8007_0109_u32.cast_signed());

/// What a failure of Windows' while doing `what` means to whoever asked for it.
fn explain(what: &str, error: Error) -> String {
    if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
        return "run it in a prompt started as administrator".to_string();
    }
    let distrusted = [
        // Nobody was there to answer, and somebody answered no.
        ERROR_AUTHENTICODE_TRUST_NOT_ESTABLISHED.to_hresult(),
        ERROR_AUTHENTICODE_PUBLISHER_NOT_TRUSTED.to_hresult(),
        UNTRUSTED_ROOT,
    ];
    if distrusted.contains(&error.code()) {
        return "Windows does not trust the publisher of the driver, and nobody told it to install it"
            .to_string();
    }
    format!("{what}: {error}")
}

/// A list of devices, closed as it goes.
struct Devices(HDEVINFO);

impl Drop for Devices {
    fn drop(&mut self) {
        // SAFETY: the list is this value's own.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn device_data() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    }
}

/// UTF-16 as bytes, with a zero after each string and one more at the end.
fn list_of_strings(texts: &[&str]) -> Vec<u8> {
    let units = texts.iter().flat_map(|text| text.encode_utf16().chain([0]));
    units.chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// The strings of such a list.
fn strings_in(bytes: &[u8]) -> Vec<String> {
    let units: Vec<u16> = bytes
        .as_chunks()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    let texts = units
        .split(|unit| *unit == 0)
        .filter(|text| !text.is_empty());
    texts.map(String::from_utf16_lossy).collect()
}

impl Devices {
    /// The devices installed on this machine, there or not.
    fn installed() -> windows::core::Result<Self> {
        // SAFETY: the class outlives the call.
        unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_SYSTEM),
                None,
                None,
                SETUP_DI_GET_CLASS_DEVS_FLAGS(0),
            )
        }
        .map(Self)
    }

    /// The driver's own among them.
    fn ours(&self) -> Vec<SP_DEVINFO_DATA> {
        let mut ours = Vec::new();
        for index in 0.. {
            let mut device = device_data();
            // SAFETY: the structure says its size.
            if unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut device) }.is_err() {
                break;
            }
            let ids = strings_in(&self.registry(&device, SPDRP_HARDWAREID));
            if ids.iter().any(|id| id.eq_ignore_ascii_case(HARDWARE_ID)) {
                ours.push(device);
            }
        }
        ours
    }

    /// A property of a device, nothing where it has none.
    fn registry(&self, device: &SP_DEVINFO_DATA, property: SETUP_DI_REGISTRY_PROPERTY) -> Vec<u8> {
        let mut bytes = vec![0; 4096];
        let mut size = 0;
        // SAFETY: the buffer is as long as it says.
        let read = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                device,
                property,
                None,
                Some(&mut bytes),
                Some(&mut size),
            )
        };
        bytes.truncate(if read.is_ok() { size as usize } else { 0 });
        bytes
    }

    /// Make the device the driver runs for.
    fn create() -> windows::core::Result<(Self, SP_DEVINFO_DATA)> {
        // SAFETY: what is passed outlives each call, and the structure says its size.
        unsafe {
            let devices = Self(SetupDiCreateDeviceInfoList(
                Some(&GUID_DEVCLASS_SYSTEM),
                None,
            )?);
            let mut device = device_data();
            SetupDiCreateDeviceInfoW(
                devices.0,
                &HSTRING::from("SelkiesPads"),
                &GUID_DEVCLASS_SYSTEM,
                None,
                None,
                DICD_GENERATE_ID,
                Some(&mut device),
            )?;
            let ids = list_of_strings(&[HARDWARE_ID]);
            SetupDiSetDeviceRegistryPropertyW(
                devices.0,
                &mut device,
                SPDRP_HARDWAREID,
                Some(&ids),
            )?;
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, devices.0, Some(&device))?;
            Ok((devices, device))
        }
    }

    /// Take a device away; whether the machine has to be started again for it, as where a server
    /// still holds the device.
    fn remove(&self, device: &SP_DEVINFO_DATA) -> windows::core::Result<bool> {
        // SAFETY: the device is one of this list's.
        unsafe { SetupDiCallClassInstaller(DIF_REMOVE, self.0, Some(device))? };
        self.wants_restart(device)
    }

    /// Whether what was done to a device takes effect only as the machine starts again.
    fn wants_restart(&self, device: &SP_DEVINFO_DATA) -> windows::core::Result<bool> {
        let mut after = SP_DEVINSTALL_PARAMS_W {
            cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32,
            ..Default::default()
        };
        // SAFETY: the device is one of this list's, and the structure says its size.
        unsafe { SetupDiGetDeviceInstallParamsW(self.0, Some(device), &mut after)? };
        Ok((after.Flags & (DI_NEEDREBOOT | DI_NEEDRESTART)).0 != 0)
    }

    /// Let `sid` open a device, and nobody else but SYSTEM and Windows' host of user-mode drivers;
    /// whether the machine has to be started again for it.
    fn give_to(&self, device: &mut SP_DEVINFO_DATA, sid: &str) -> windows::core::Result<bool> {
        let list: Vec<u8> = access_list(sid)
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let change = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: DICS_PROPCHANGE,
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        // SAFETY: the device is one of this list's, and the structure says its size.
        unsafe {
            SetupDiSetDeviceRegistryPropertyW(self.0, device, SPDRP_SECURITY_SDS, Some(&list))?;
            SetupDiSetClassInstallParamsW(
                self.0,
                Some(device),
                Some(&change.ClassInstallHeader),
                size_of_val(&change) as u32,
            )?;
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, self.0, Some(device))?;
        }
        self.wants_restart(device)
    }

    /// The names Windows keeps the packages of the driver's devices under.
    fn packages(&self) -> Vec<String> {
        let ours = self.ours();
        ours.iter()
            .filter_map(|device| self.package(device))
            .collect()
    }

    /// The name Windows keeps the package of a device under (`oem12.inf`).
    fn package(&self, device: &SP_DEVINFO_DATA) -> Option<String> {
        let mut bytes = vec![0; 1024];
        let mut kind = Default::default();
        let mut size = 0;
        // SAFETY: the buffer is as long as it says.
        unsafe {
            SetupDiGetDevicePropertyW(
                self.0,
                device,
                &DEVPKEY_Device_DriverInfPath,
                &mut kind,
                Some(&mut bytes),
                Some(&mut size),
                0,
            )
        }
        .ok()?;
        strings_in(&bytes[..(size as usize).min(bytes.len())])
            .into_iter()
            .next()
    }
}

/// Who may open the driver's device: SYSTEM, the host the driver runs in, and the account of `sid`,
/// which reads and writes.
fn access_list(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;UD)(A;;GRGW;;;{sid})")
}

/// Install the driver for the server of `account`, or of the caller.
fn install(account: Option<&str>, is_service: fn() -> bool) -> Result<String, String> {
    let sid = match account {
        Some(account) => {
            acl::account_sid(account).map_err(|error| format!("no account '{account}': {error}"))?
        }
        None => acl::current_user().map_err(|error| error.to_string())?,
    };
    if !acl::is_one_user(&sid) {
        return Err(format!(
            "{} is not the account of one user",
            acl::account_name(&sid)
        ));
    }
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let inf = program.parent().unwrap_or(Path::new(".")).join(PACKAGE);
    if !inf.is_file() {
        return Err(format!(
            "there is no driver at {}: this build came without it",
            inf.display()
        ));
    }
    let what = "Windows did not install the driver";
    let before = Devices::installed().map_err(|error| explain(what, error))?;
    let earlier = before.packages();
    let made = if before.ours().is_empty() {
        Some(Devices::create().map_err(|error| explain(what, error))?)
    } else {
        None
    };
    let mut restart = BOOL::default();
    // SAFETY: the strings outlive the call. It asks the user about the publisher where it has to.
    let updated = unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            &HSTRING::from(HARDWARE_ID),
            &HSTRING::from(inf.as_path()),
            INSTALLFLAG_FORCE,
            Some(&mut restart),
        )
    };
    if let Err(error) = updated {
        // A device without its driver would stand in the device manager as one that failed.
        if let Some((devices, device)) = &made {
            let _ = devices.remove(device);
        }
        return Err(explain(what, error));
    }
    let what = "the driver is installed, but its device could not be given to the account";
    let devices = Devices::installed().map_err(|error| explain(what, error))?;
    let mut again = restart.as_bool();
    for mut device in devices.ours() {
        again |= devices
            .give_to(&mut device, &sid)
            .map_err(|error| explain(what, error))?;
    }
    // The package of an earlier version stays in Windows' store until it is taken out of it.
    let now = devices.packages();
    for package in earlier.iter().filter(|package| !now.contains(package)) {
        let _ = forget(package);
    }
    let then = match (again, is_service()) {
        // The service starts the server with Windows.
        (true, true) => "Restart Windows.",
        (true, false) => "Restart Windows, then the server.",
        (false, true) => "Restart the server, in PowerShell with Restart-Service Selkies.",
        (false, false) => "Restart the server.",
    };
    Ok(format!("installed for {}. {then}", acl::account_name(&sid)))
}

/// Take the driver away.
fn uninstall() -> Result<String, String> {
    let what = "Windows did not remove the driver";
    let devices = Devices::installed().map_err(|error| explain(what, error))?;
    let ours = devices.ours();
    if ours.is_empty() {
        return Ok("the driver was not installed".to_string());
    }
    let packages = devices.packages();
    let mut again = false;
    for device in &ours {
        again |= devices
            .remove(device)
            .map_err(|error| explain(what, error))?;
    }
    for package in packages {
        forget(&package).map_err(|error| explain(what, error))?;
    }
    Ok(if again {
        "removed once Windows is restarted: the device is in use, as by a server that runs"
    } else {
        "removed"
    }
    .to_string())
}

/// Take a package out of Windows' store.
fn forget(package: &str) -> windows::core::Result<()> {
    // SAFETY: the string outlives the call.
    unsafe { SetupUninstallOEMInfW(&HSTRING::from(package), SUOI_FORCEDELETE, None) }.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_strings_comes_back_and_ends_twice() {
        let bytes = list_of_strings(&["ab", "c"]);
        assert_eq!(bytes, [97, 0, 98, 0, 0, 0, 99, 0, 0, 0, 0, 0]);
        assert_eq!(strings_in(&bytes), ["ab", "c"]);
        assert!(strings_in(&[]).is_empty());
    }

    /// The list Windows reads: two of its own and one user, no group and no administrator.
    #[test]
    fn one_account_may_open_the_device() {
        let me = acl::current_user().unwrap();
        let list = access_list(&me);
        assert_eq!(list.matches("(A;").count(), 3);
        assert!(list.starts_with("D:P(") && list.contains(&format!(";;;{me})")));
        assert!(!acl::is_one_user("S-1-1-0"), "everyone is refused");
    }

    #[test]
    fn a_driver_that_is_not_there_is_none_to_remove() {
        assert_eq!(uninstall(), Ok("the driver was not installed".to_string()));
    }
}
