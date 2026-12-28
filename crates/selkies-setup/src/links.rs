/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The installer's links in the Start menu of all users, where Windows Installer leaves them.
//!
//! Taking an installation back that broke off before its first registry value, it does not know yet
//! that the product is one for all users, and looks for the links in the menu of the user.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{HSTRING, Interface};

/// The links by their names in `infra/windows/selkies.wxs`.
const LINKS: [&str; 2] = ["Selkies password.lnk", "Selkies server.lnk"];

/// The program the link at `link` starts, as it is written there: nothing is looked for.
fn target(link: &Path) -> windows::core::Result<PathBuf> {
    let mut name = [0; 260];
    // SAFETY: the objects are this function's, and the buffer and the string outlive the calls.
    unsafe {
        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shell
            .cast::<IPersistFile>()?
            .Load(&HSTRING::from(link), STGM_READ)?;
        shell.GetPath(&mut name, std::ptr::null_mut(), 0)?;
    }
    let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Ok(PathBuf::from(String::from_utf16_lossy(&name[..length])))
}

/// Remove the links in `menu` that start `program`, and give back their names. One that starts
/// something else is somebody's own.
pub fn drop_links(menu: &Path, program: &Path) -> Result<Vec<&'static str>, String> {
    // SAFETY: undone below, where it was done.
    let begun = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let mut dropped = Vec::new();
    let mut failed = Vec::new();
    for name in LINKS {
        let link = menu.join(name);
        if !link.is_file() {
            continue;
        }
        let done = target(&link)
            .map_err(|error| error.to_string())
            .and_then(|starts| {
                if !starts.as_os_str().eq_ignore_ascii_case(program) {
                    return Err(format!("it starts {}", starts.display()));
                }
                std::fs::remove_file(&link).map_err(|error| error.to_string())
            });
        match done {
            Ok(()) => dropped.push(name),
            Err(error) => failed.push(format!("{} stays: {error}", link.display())),
        }
    }
    if begun {
        // SAFETY: as above, and no object of COM's is left.
        unsafe { CoUninitialize() };
    }
    if failed.is_empty() {
        Ok(dropped)
    } else {
        Err(failed.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(at: &Path, program: &Path) {
        // SAFETY: as in `target`; the thread's own use of COM ends with the thread.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let shell: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).expect("a link");
            shell
                .SetPath(&HSTRING::from(program))
                .expect("a program for it");
            let file: IPersistFile = shell.cast().expect("a file for it");
            file.Save(&HSTRING::from(at), true).expect("it is written");
        }
    }

    #[test]
    fn only_a_link_to_the_program_goes() {
        let menu = std::env::temp_dir().join(format!("selkies-links-{}", std::process::id()));
        std::fs::create_dir_all(&menu).expect("a folder");
        // A link has the long names, and the folder for temporary files can come with a short one
        let long = menu.canonicalize().expect("its long name");
        let menu = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
        let program = menu.join("Selkies").join("selkies.exe");
        std::fs::create_dir_all(menu.join("Selkies")).expect("a folder of the program");
        std::fs::write(&program, "x").expect("a program");
        let other = menu.join("other.exe");
        std::fs::write(&other, "x").expect("another program");

        assert_eq!(drop_links(&menu, &program), Ok(vec![]));

        for name in LINKS {
            link(&menu.join(name), &program);
        }
        // Windows' settings and people write a path in any case
        let shouted = PathBuf::from(program.to_string_lossy().to_uppercase());
        assert_eq!(drop_links(&menu, &shouted), Ok(LINKS.to_vec()));
        assert!(LINKS.iter().all(|name| !menu.join(name).exists()));

        link(&menu.join(LINKS[0]), &program);
        link(&menu.join(LINKS[1]), &other);
        let stays = drop_links(&menu, &program).expect_err("one is somebody's own");
        assert!(
            stays.contains(LINKS[1]) && stays.contains("other.exe"),
            "{stays}"
        );
        assert!(!menu.join(LINKS[0]).exists() && menu.join(LINKS[1]).exists());
        let _ = std::fs::remove_dir_all(&menu);
    }
}
