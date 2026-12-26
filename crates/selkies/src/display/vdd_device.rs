/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The Virtual Display Driver's device, as Windows' configuration manager lists it: whether one is
//! there, and its restart. It is known by its hardware ID, which no language of Windows changes, where
//! the names and the output of the system's own tools are translated.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DRP_HARDWAREID, CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_PRESENT,
    CM_Get_DevNode_Registry_PropertyW, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, DI_NEEDREBOOT, DI_NEEDRESTART,
    DICS_FLAG_GLOBAL, DICS_PROPCHANGE, DIF_PROPERTYCHANGE, HDEVINFO, SP_CLASSINSTALL_HEADER,
    SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W, SP_PROPCHANGE_PARAMS, SetupDiCallClassInstaller,
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiGetDeviceInstallParamsW,
    SetupDiOpenDeviceInfoW, SetupDiSetClassInstallParamsW,
};
use windows::core::{HSTRING, PCWSTR, w};

/// The class of display adapters (`GUID_DEVCLASS_DISPLAY`), as the device list is filtered by it.
const DISPLAY_CLASS: PCWSTR = w!("{4d36e968-e325-11ce-bfc1-08002be10318}");

/// The strings of a list that ends with an empty one.
fn strings(list: &[u16]) -> impl Iterator<Item = String> {
    list.split(|unit| *unit == 0)
        .take_while(|text| !text.is_empty())
        .map(String::from_utf16_lossy)
}

/// The instance IDs of the display adapters that are there.
fn adapters() -> Vec<String> {
    let flags = CM_GETIDLIST_FILTER_CLASS | CM_GETIDLIST_FILTER_PRESENT;
    let mut length = 0;
    // SAFETY: the filter is a NUL-terminated literal, and the list is as long as it says. One that
    // grew in between is refused rather than written past its end.
    unsafe {
        if CM_Get_Device_ID_List_SizeW(&mut length, DISPLAY_CLASS, flags) != CR_SUCCESS {
            return Vec::new();
        }
        let mut list = vec![0u16; length as usize];
        if CM_Get_Device_ID_ListW(DISPLAY_CLASS, &mut list, flags) != CR_SUCCESS {
            return Vec::new();
        }
        strings(&list).collect()
    }
}

/// The hardware IDs of the device `instance` names, the most specific first.
fn hardware_ids(instance: &str) -> Vec<String> {
    let mut node = 0;
    let mut list = [0u16; 512];
    let mut length = size_of_val(&list) as u32;
    // SAFETY: the ID outlives the call, and the buffer is as long as said.
    unsafe {
        if CM_Locate_DevNodeW(
            &mut node,
            &HSTRING::from(instance),
            CM_LOCATE_DEVNODE_NORMAL,
        ) != CR_SUCCESS
            || CM_Get_DevNode_Registry_PropertyW(
                node,
                CM_DRP_HARDWAREID,
                None,
                Some(list.as_mut_ptr().cast()),
                &mut length,
                0,
            ) != CR_SUCCESS
        {
            return Vec::new();
        }
    }
    strings(&list).collect()
}

/// The instance ID of the driver's device, where one is installed.
fn instance() -> Option<String> {
    adapters().into_iter().find(|instance| {
        hardware_ids(instance)
            .iter()
            .any(|id| selkies_display_agent::is_virtual_display_driver_id(id))
    })
}

/// Whether the driver's device is there, running or not.
pub fn present() -> bool {
    instance().is_some()
}

/// A device information set, given back on drop.
struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        // SAFETY: the set is this value's own.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

/// Stop the driver's device and start it again, as the device manager does after a change of its
/// properties.
///
/// # Errors
/// None is installed, this process has no administrator rights, or Windows wants a restart first.
pub fn restart() -> Result<(), String> {
    let instance = instance().ok_or("no Virtual Display Driver device is installed")?;
    let mut device = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    let change = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: DICS_PROPCHANGE,
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    let mut after = SP_DEVINSTALL_PARAMS_W {
        cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32,
        ..Default::default()
    };
    // SAFETY: the set, the device, and the parameters outlive the calls, each as long as it says.
    unsafe {
        let set = DeviceSet(SetupDiCreateDeviceInfoList(None, None).map_err(|e| e.to_string())?);
        SetupDiOpenDeviceInfoW(
            set.0,
            &HSTRING::from(instance),
            None,
            0,
            Some(&raw mut device),
        )
        .and_then(|()| {
            SetupDiSetClassInstallParamsW(
                set.0,
                Some(&raw const device),
                Some(&raw const change.ClassInstallHeader),
                size_of::<SP_PROPCHANGE_PARAMS>() as u32,
            )
        })
        .and_then(|()| {
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(&raw const device))
        })
        .and_then(|()| {
            SetupDiGetDeviceInstallParamsW(set.0, Some(&raw const device), &raw mut after)
        })
        .map_err(|error| error.to_string())?;
    }
    if (after.Flags & (DI_NEEDREBOOT | DI_NEEDRESTART)).0 != 0 {
        return Err("Windows has to be restarted for it".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_ends_at_its_empty_string() {
        let list: Vec<u16> = "Root\\MttVDD\0Other\0\0rest\0".encode_utf16().collect();
        assert_eq!(
            strings(&list).collect::<Vec<_>>(),
            ["Root\\MttVDD", "Other"]
        );
        assert_eq!(strings(&[0, 0]).count(), 0);
        assert_eq!(strings(&[]).count(), 0);
    }

    #[test]
    fn a_host_without_the_driver_has_no_device_to_restart() {
        for instance in adapters() {
            assert!(instance.contains('\\'), "{instance}");
        }
        if !present() {
            assert!(restart().unwrap_err().contains("no Virtual Display Driver"));
        }
    }
}
