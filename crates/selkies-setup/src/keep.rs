/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The installer's copy of itself, from which Windows repairs the product and adds a choice.
//!
//! Windows Installer runs a package from a copy in its own folder, which administrators alone change.
//! That copy, and not the file somebody opened, goes to `Program Files\Selkies Setup`, and the product
//! is told that it came from there: Windows looks for a source nowhere in its own folder.

use std::path::{Path, PathBuf};

use windows_registry::{Key, LOCAL_MACHINE};

use crate::run::{Done, programs, windows};

/// Where the installers are kept, each in a folder of its own.
pub fn folder() -> Result<PathBuf, String> {
    Ok(programs()?.join("Selkies Setup"))
}

/// The name of a product's key: the GUID `code` with the digits of its first three parts, and each
/// pair of the others, back to front.
fn packed(code: &str) -> Option<String> {
    let digits: Vec<char> = code
        .trim_matches(['{', '}'])
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if digits.len() != 32 || !digits.iter().all(char::is_ascii_hexdigit) {
        return None;
    }
    let mut parts = digits.as_slice();
    let mut name = String::new();
    for length in [8, 4, 4, 2, 2, 2, 2, 2, 2, 2, 2] {
        let (part, rest) = parts.split_at(length);
        name.extend(part.iter().rev());
        parts = rest;
    }
    Some(name.to_ascii_uppercase())
}

/// What Windows has as the sources of the product with the key `key`, to write there too or not, and
/// the name every installer of it has to have.
fn sources(key: &str, write: bool) -> Result<(Key, String), String> {
    let mut options = LOCAL_MACHINE.options();
    options.read();
    if write {
        options.write();
    }
    let sources = options
        .open(format!(
            r"SOFTWARE\Classes\Installer\Products\{key}\SourceList"
        ))
        .map_err(|error| format!("no sources of the product: {error}"))?;
    let name = sources
        .get_string("PackageName")
        .map_err(|error| format!("no name of the installer: {error}"))?;
    if Path::new(&name).file_name() != Some(name.as_ref()) {
        return Err(format!("{name} is no name of a file"));
    }
    Ok((sources, name))
}

/// Whether Windows Installer, which was given the file `opened`, finds the files of the product `code`:
/// it looks for its installer in the folder of that file alone, by the name the first one had, and not
/// where one is kept. A browser gives a second download another name.
///
/// `None` where it does, and else that name and whether an installer is kept.
pub fn wanted(code: &str, opened: &Path) -> Result<Option<(String, bool)>, String> {
    let Some(beside) = opened.parent().filter(|_| opened.is_absolute()) else {
        return Ok(None);
    };
    // Opened by the product, as Windows' settings do it: then it goes by the sources
    let cache = windows()?.join("Installer");
    if beside.as_os_str().eq_ignore_ascii_case(&cache) {
        return Ok(None);
    }
    let key = packed(code).ok_or_else(|| format!("{code} is no product"))?;
    let (_, name) = sources(&key, false)?;
    if !is_missing(&beside.join(&name)) {
        return Ok(None);
    }
    let kept = folder()?.join(&key[..16]).join(&name).is_file();
    Ok(Some((name, kept)))
}

/// Whether there is no such file for sure: one that cannot be asked about may be there.
fn is_missing(file: &Path) -> bool {
    matches!(file.try_exists(), Ok(false))
}

/// Keep `package`, the copy Windows runs, as the source of the product `code`, in place of the file
/// it was opened from, and remove the installers kept of other versions.
pub fn keep(code: &str, package: &Path) -> Done {
    let cache = windows()?.join("Installer");
    let is = package.parent().unwrap_or(package).as_os_str();
    if !is.eq_ignore_ascii_case(&cache) {
        return Err(format!("{} is not Windows' own copy", package.display()));
    }
    let key = packed(code).ok_or_else(|| format!("{code} is no product"))?;
    let (sources, name) = sources(&key, true)?;

    let all = folder()?;
    let own = all.join(&key[..16]);
    let io = |what: &Path| {
        let what = what.display().to_string();
        move |error: std::io::Error| format!("{what}: {error}")
    };
    std::fs::create_dir_all(&own).map_err(io(&own))?;
    let file = own.join(&name);
    if let Err(error) = std::fs::copy(package, &file) {
        // No half of one, as a full disk leaves it
        let _ = std::fs::remove_dir_all(&own);
        return Err(io(&file)(error));
    }

    let told = |error| format!("the sources of the product: {error}");
    let nets = sources.create("Net").map_err(told)?;
    let place = format!("{}\\", own.display());
    nets.set_expand_string("1", &place).map_err(told)?;
    sources
        .set_expand_string("LastUsedSource", format!("n;1;{place}"))
        .map_err(told)?;
    let others: Vec<String> = nets
        .values()
        .map_err(told)?
        .map(|(name, _)| name)
        .filter(|name| name != "1")
        .collect();
    for other in others {
        nets.remove_value(&other).map_err(told)?;
    }
    for other in std::fs::read_dir(&all).map_err(io(&all))?.flatten() {
        let other = other.path();
        if other != own {
            // One that is open yet stays, where administrators alone write
            let _ = std::fs::remove_dir_all(&other);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_product_has_its_key() {
        assert_eq!(
            packed("{90160000-008C-0409-1000-0000000FF1CE}").as_deref(),
            Some("00006109C80090400100000000F01FEC")
        );
        assert_eq!(packed(r"{90160000-008C-0409-1000-0000000FF1C\}"), None);
        assert_eq!(packed(""), None);
    }

    #[test]
    fn only_windows_own_copy_is_kept() {
        let code = "{90160000-008C-0409-1000-0000000FF1CE}";
        let other = keep(code, Path::new(r"C:\Users\one\Downloads\selkies.msi"));
        assert!(other.expect_err("a file of a user").contains("own copy"));
    }

    #[test]
    fn one_that_windows_opened_itself_is_not_looked_for() {
        // No product has this code, so asking for its sources would be an error
        let code = "{90160000-008C-0409-1000-0000000FF1CE}";
        let own = windows()
            .expect("a folder of Windows")
            .join(r"INSTALLER\1a2b.msi");
        assert_eq!(wanted(code, &own), Ok(None));
        assert_eq!(wanted(code, Path::new("selkies.msi")), Ok(None));
        let other = wanted(code, Path::new(r"C:\Users\one\Downloads\selkies (1).msi"));
        assert!(other.expect_err("no such product").contains("no sources"));
    }
}
