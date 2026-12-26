/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Security descriptors: made from their text form, read from an object, and asked who else may
//! reach it.
//!
//! An account is carried as the text of its SID (`S-1-5-18`), which compares as it is and goes into
//! a descriptor's text form unchanged. Trusted are the ones who hold the machine or the session
//! already: this process's user, SYSTEM, the Administrators, and Windows' own installer. Everyone
//! else an entry names is an intruder, a group this user is in included.

use std::fmt;
use std::io;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    SE_OBJECT_TYPE, SetSecurityInfo,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    GetTokenInformation, INHERIT_ONLY_ACE, LookupAccountNameW, LookupAccountSidW,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SID_NAME_USE, SidTypeUser, TOKEN_ELEVATION,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::os_error;

/// The SYSTEM account.
pub const SYSTEM: &str = "S-1-5-18";
/// The account Windows runs services as that need no rights of their own.
pub const LOCAL_SERVICE: &str = "S-1-5-19";
/// The local Administrators.
pub const ADMINISTRATORS: &str = "S-1-5-32-544";
/// Windows' own installer, which owns what the system brings.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// Whoever owns the object, who is checked as its owner.
const OWNER_RIGHTS: &str = "S-1-3-4";
/// Stands for the maker of what an entry is inherited to; no process runs as it.
const CREATOR_OWNER: &str = "S-1-3-0";
/// How a missing list, which lets in everyone, is named.
const EVERYONE: &str = "S-1-1-0";

/// The entry types that grant (winnt.h): a plain one, and one with a condition, laid out alike.
const ALLOWED: u8 = 0;
const ALLOWED_CALLBACK: u8 = 9;
/// The ones that grant to an account further into the entry (`ACCESS_ALLOWED_OBJECT_ACE_TYPE` and
/// its callback form). Files carry none, so what one grants is nobody's known.
const ALLOWED_OBJECT: [u8; 2] = [5, 11];

/// The rights that change what a file holds or whose it is: write, append, delete, and the list and
/// owner themselves, with what the generic rights bring.
pub const WRITE: u32 = 0x2 | 0x4 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x4000_0000 | 0x1000_0000;
/// The rights that tell what a file holds, with what the generic rights bring.
pub const READ: u32 = 0x1 | 0x8000_0000 | 0x1000_0000;
/// Any right at all.
pub const ANY: u32 = u32::MAX;

/// Free what the system allocated for the caller.
///
/// # Safety
/// `memory` is the system's `LocalAlloc`, read no more.
unsafe fn free(memory: *mut std::ffi::c_void) {
    // SAFETY: the caller's.
    unsafe { LocalFree(Some(HLOCAL(memory))) };
}

/// A SID as its text.
fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is one the system gave; the text is the callee's allocation, read once and freed.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let sid = text.to_string().map_err(io::Error::other);
        free(text.0.cast());
        sid
    }
}

/// The account `token` stands for.
///
/// # Errors
/// The token cannot be asked.
pub fn token_user(token: HANDLE) -> io::Result<String> {
    // A TOKEN_USER and the SID it points into behind it; aligned as the structure is.
    let mut buffer = [0u64; 16];
    let mut length = 0;
    // SAFETY: the buffer is as long as said, and holds a TOKEN_USER once the call succeeds.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        )?;
        sid_text((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// The account of the process behind `process`.
///
/// # Errors
/// The process does not let its token be read.
pub fn process_user(process: HANDLE) -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: the token handle is this function's own, closed once.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let user = token_user(token);
        let _ = CloseHandle(token);
        user
    }
}

/// The account this process runs as.
///
/// # Errors
/// The process token cannot be read.
pub fn current_user() -> io::Result<String> {
    // SAFETY: a pseudo-handle that needs no closing.
    process_user(unsafe { GetCurrentProcess() })
}

/// The name of the account `sid` as a user reads it (`BUILTIN\Users`) and what kind of one it is,
/// where this machine knows it.
fn look_up(sid: &str) -> Option<(String, SID_NAME_USE)> {
    let mut parsed = PSID::default();
    let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
    let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
    let mut kind = SID_NAME_USE::default();
    // SAFETY: the buffers are as long as said, and the SID is the callee's allocation, freed here.
    let found = unsafe {
        ConvertStringSidToSidW(&HSTRING::from(sid), &mut parsed).ok()?;
        let found = LookupAccountSidW(
            PCWSTR::null(),
            parsed,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        );
        free(parsed.0);
        found
    };
    found.ok()?;
    let text = |of: &[u16]| {
        let end = of.iter().position(|unit| *unit == 0).unwrap_or(of.len());
        String::from_utf16_lossy(&of[..end])
    };
    let name = match (text(&domain), text(&name)) {
        (domain, name) if !domain.is_empty() => format!("{domain}\\{name}"),
        (_, name) if !name.is_empty() => name,
        _ => sid.to_string(),
    };
    Some((name, kind))
}

/// Whether this process has an administrator's rights, as one started with "Run as administrator" has.
///
/// # Errors
/// The process token cannot be read.
pub fn is_elevated() -> io::Result<bool> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0;
    // SAFETY: the token handle is this function's own, closed once, and the structure is as long as
    // said.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let asked = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        asked?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// An account's name as a user reads it (`BUILTIN\Users`), else its SID.
pub fn account_name(sid: &str) -> String {
    look_up(sid).map_or_else(|| sid.to_string(), |(name, _)| name)
}

/// Whether `sid` is one user's, none that stands for several.
pub fn is_one_user(sid: &str) -> bool {
    look_up(sid).is_some_and(|(_, kind)| kind == SidTypeUser)
}

/// The SID of `account`, given as one or by name (`DOMAIN\name`, `name`).
///
/// # Errors
/// No account has that name.
pub fn account_sid(account: &str) -> io::Result<String> {
    if account.starts_with("S-1-") {
        return Ok(account.to_string());
    }
    // A SID is 68 bytes at most; aligned as one is.
    let mut sid = [0u32; 17];
    let mut domain = [0u16; 256];
    let (mut sid_len, mut domain_len) = (size_of_val(&sid) as u32, domain.len() as u32);
    let mut kind = SID_NAME_USE::default();
    let found = PSID(sid.as_mut_ptr().cast());
    // SAFETY: the buffers are as long as said, and `sid` holds a SID once the call succeeds.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            &HSTRING::from(account),
            Some(found),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
        .map_err(os_error)?;
        sid_text(found)
    }
}

/// Someone an object lets in who should be out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intruder {
    /// The object is this account's.
    Owns(String),
    /// Its list grants this account the rights asked about.
    May(String),
}

impl fmt::Display for Intruder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Intruder::Owns(sid) => write!(f, "{} owns it", account_name(sid)),
            Intruder::May(sid) => write!(f, "{} may reach it", account_name(sid)),
        }
    }
}

/// Whether `sid` already holds what `me` guards.
pub fn trusted(sid: &str, me: &str) -> bool {
    sid == me || matches!(sid, SYSTEM | ADMINISTRATORS | TRUSTED_INSTALLER)
}

/// A security descriptor, in the system's own allocation.
pub struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: both ways to make one take the allocation over from the system.
        unsafe { free(self.0.0) };
    }
}

impl Descriptor {
    /// The descriptor `text` spells in the security descriptor definition language.
    ///
    /// # Errors
    /// `text` is none.
    pub fn parse(text: &str) -> io::Result<Self> {
        let mut made = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the text outlives the call.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(text),
                SDDL_REVISION_1,
                &mut made,
                None,
            )?;
        }
        Ok(Descriptor(made))
    }

    /// The owner and list of the object behind `handle`, which was opened to read them.
    fn read(handle: HANDLE, kind: SE_OBJECT_TYPE) -> io::Result<Self> {
        let mut read = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the handle is the caller's and open; the descriptor is taken over.
        unsafe {
            GetSecurityInfo(
                handle,
                kind,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut read),
            )
        }
        .ok()?;
        Ok(Descriptor(read))
    }

    /// The owner and list of the file or folder behind `handle`.
    ///
    /// # Errors
    /// The handle does not let them be read.
    pub fn of_file(handle: HANDLE) -> io::Result<Self> {
        Self::read(handle, SE_FILE_OBJECT)
    }

    /// The owner and list of the pipe behind `handle`.
    ///
    /// # Errors
    /// The handle does not let them be read.
    pub fn of_pipe(handle: HANDLE) -> io::Result<Self> {
        Self::read(handle, SE_KERNEL_OBJECT)
    }

    /// Make this descriptor's list that of the file or folder behind `handle`, opened to change it,
    /// and let nothing in from the folder above.
    ///
    /// # Errors
    /// The list cannot be changed.
    pub fn protect(&self, handle: HANDLE) -> io::Result<()> {
        // SAFETY: the list lives as long as this descriptor.
        unsafe {
            SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                self.list().map(<*mut ACL>::cast_const),
                None,
            )
        }
        .ok()?;
        Ok(())
    }

    /// What a call that makes an object takes to give it this descriptor, which outlives the call;
    /// no child process inherits the handle.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }

    /// Whether the list takes nothing over from the folder above.
    pub fn is_protected(&self) -> bool {
        let (mut control, mut revision) = (0u16, 0);
        // SAFETY: the descriptor is valid while this value lives.
        unsafe { GetSecurityDescriptorControl(self.0, &mut control, &mut revision) }.is_ok()
            && control & SE_DACL_PROTECTED.0 != 0
    }

    /// The owner, where the descriptor names one.
    pub fn owner(&self) -> Option<String> {
        let (mut owner, mut defaulted) = (PSID::default(), false.into());
        // SAFETY: the descriptor is valid while this value lives, and so is the SID in it.
        unsafe { GetSecurityDescriptorOwner(self.0, &mut owner, &mut defaulted) }.ok()?;
        (!owner.is_invalid())
            .then(|| sid_text(owner).ok())
            .flatten()
    }

    /// The list, `None` where there is none, which lets in everyone.
    fn list(&self) -> Option<*mut ACL> {
        let (mut present, mut defaulted) = (false.into(), false.into());
        let mut list: *mut ACL = std::ptr::null_mut();
        // SAFETY: the descriptor is valid while this value lives.
        unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut list, &mut defaulted) }
            .ok()?;
        (present.as_bool() && !list.is_null()).then_some(list)
    }

    /// The first account other than the trusted ones that owns the object or is granted any of
    /// `rights` on it. An entry that denies is not weighed: it may take back less than it seems to.
    pub fn intruder(&self, me: &str, rights: u32) -> Option<Intruder> {
        match self.owner() {
            Some(owner) if trusted(&owner, me) => {}
            Some(owner) => return Some(Intruder::Owns(owner)),
            None => return Some(Intruder::Owns(EVERYONE.to_string())),
        }
        let Some(list) = self.list() else {
            return Some(Intruder::May(EVERYONE.to_string()));
        };
        // SAFETY: the list is this descriptor's, and valid, so every entry it counts is there.
        let count = u32::from(unsafe { (*list).AceCount });
        (0..count).find_map(|index| {
            let mut entry = std::ptr::null_mut();
            // SAFETY: `index` is below the list's own count.
            if unsafe { GetAce(list, index, &mut entry) }.is_err() {
                return Some(Intruder::May(EVERYONE.to_string()));
            }
            // SAFETY: every entry starts with its header.
            let header = unsafe { *entry.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
                return None;
            }
            if ALLOWED_OBJECT.contains(&header.AceType) {
                return Some(Intruder::May(EVERYONE.to_string()));
            }
            if !matches!(header.AceType, ALLOWED | ALLOWED_CALLBACK) {
                return None;
            }
            let granting = entry.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: an entry of these types is laid out so, its SID from `SidStart` on.
            let (mask, sid) = unsafe { ((*granting).Mask, &raw mut (*granting).SidStart) };
            if mask & rights == 0 {
                return None;
            }
            let sid = sid_text(PSID(sid.cast())).unwrap_or_else(|_| EVERYONE.to_string());
            let known = trusted(&sid, me) || matches!(sid.as_str(), OWNER_RIGHTS | CREATOR_OWNER);
            (!known).then_some(Intruder::May(sid))
        })
    }
}

impl Descriptor {
    /// [`Descriptor::intruder`] for whichever one user the object lets in beside SYSTEM and the
    /// Administrators, where it is not known who that is to be. A group is an intruder whoever is in
    /// it.
    pub fn intruder_beside_one(&self, rights: u32) -> Option<Intruder> {
        match self.intruder(SYSTEM, rights)? {
            Intruder::Owns(user) | Intruder::May(user) if is_one_user(&user) => {
                self.intruder(&user, rights)
            }
            intruder => Some(intruder),
        }
    }
}

/// The descriptor of what is `me`'s and lets in only `me`, SYSTEM, and the Administrators, with
/// everything a file grants: what is made in a folder inherits it where `folder` says it is one's.
/// The owner is named, since what an administrator makes is otherwise the Administrators'.
pub fn own(me: &str, folder: bool) -> String {
    let inherited = if folder { "OICI" } else { "" };
    let mut text = format!("O:{me}D:P");
    for sid in [me, SYSTEM, ADMINISTRATORS] {
        text.push_str(&format!("(A;{inherited};FA;;;{sid})"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const OTHER: &str = "S-1-5-21-1-2-3-1002";

    /// Who the descriptor `text` lets write and read.
    fn intruders(text: &str) -> (Option<Intruder>, Option<Intruder>) {
        let made = Descriptor::parse(text).expect(text);
        (made.intruder(ME, WRITE), made.intruder(ME, READ))
    }

    fn may(sid: &str) -> Option<Intruder> {
        Some(Intruder::May(sid.to_string()))
    }

    #[test]
    fn the_user_system_and_the_administrators_are_no_intruders() {
        for owner in [SYSTEM, ADMINISTRATORS, TRUSTED_INSTALLER] {
            let text = own(ME, false).replacen(ME, owner, 1);
            assert_eq!(intruders(&text), (None, None), "{text}");
        }
        let made = Descriptor::parse(&own(ME, true)).unwrap();
        assert_eq!(made.intruder(ME, ANY), None);
        assert!(made.is_protected());
        assert_eq!(made.owner().as_deref(), Some(ME));
    }

    #[test]
    fn a_file_another_account_owns_is_refused_whatever_its_list_says() {
        let owned = Some(Intruder::Owns(OTHER.to_string()));
        let list = "D:P(A;;FA;;;SY)";
        assert_eq!(
            intruders(&format!("O:{OTHER}{list}")),
            (owned.clone(), owned)
        );
        let nobody = Some(Intruder::Owns(EVERYONE.to_string()));
        assert_eq!(intruders(list), (nobody.clone(), nobody));
    }

    #[test]
    fn one_user_may_have_it_beside_system_and_no_second_one_or_group() {
        let me = current_user().unwrap();
        let others = |list: &str| {
            let text = format!("O:BAD:(A;;FA;;;SY){list}").replace("{me}", &me);
            Descriptor::parse(&text).unwrap().intruder_beside_one(READ)
        };
        assert_eq!(others("(A;;FA;;;BA)"), None);
        assert_eq!(others("(A;;FR;;;{me})"), None);
        // What a folder in Program Files passes on, and one at the root of a drive.
        assert_eq!(others("(A;;0x1200a9;;;BU)"), may("S-1-5-32-545"));
        assert_eq!(others("(A;;0x1301bf;;;AU)"), may("S-1-5-11"));
        assert_eq!(
            others(&format!("(A;;FR;;;{{me}})(A;;FR;;;{OTHER})")),
            may(OTHER)
        );
    }

    #[test]
    fn a_reader_is_told_from_a_writer() {
        // What a folder made at the root of the drive passes on: Users read, signed-in accounts change.
        let users = format!("O:{ME}D:(A;;0x1200a9;;;S-1-5-32-545)(A;;FA;;;SY)");
        assert_eq!(intruders(&users), (None, may("S-1-5-32-545")));
        let signed_in = format!("O:{ME}D:(A;;0x1301bf;;;AU)");
        assert_eq!(intruders(&signed_in), (may("S-1-5-11"), may("S-1-5-11")));
    }

    #[test]
    fn every_right_that_changes_a_file_counts_as_writing() {
        for right in ["WD", "WO", "SD", "GW", "GA", "FA", "FW", "0x2", "0x4"] {
            let text = format!("O:{ME}D:(A;;{right};;;{OTHER})");
            assert_eq!(intruders(&text).0, may(OTHER), "{right}");
        }
        for right in ["GR", "GA", "FA", "FR", "0x1"] {
            let text = format!("O:{ME}D:(A;;{right};;;{OTHER})");
            assert_eq!(intruders(&text).1, may(OTHER), "{right}");
        }
        let attributes = format!("O:{ME}D:(A;;0x120080;;;{OTHER})");
        assert_eq!(intruders(&attributes), (None, None));
    }

    #[test]
    fn no_list_lets_in_everyone_and_an_empty_one_nobody() {
        assert_eq!(
            intruders(&format!("O:{ME}")),
            (may(EVERYONE), may(EVERYONE))
        );
        assert_eq!(intruders(&format!("O:{ME}D:")), (None, None));
    }

    #[test]
    fn what_only_reaches_files_made_later_or_denies_is_not_weighed() {
        let text =
            format!("O:{ME}D:(A;OICIIO;FA;;;{OTHER})(D;;FA;;;{OTHER})(A;;FA;;;OW)(A;;FA;;;CO)");
        assert_eq!(intruders(&text), (None, None));
    }

    #[test]
    fn this_process_has_an_account_with_a_name() {
        let me = current_user().unwrap();
        assert!(me.starts_with("S-1-"), "{me}");
        let name = account_name(&me);
        assert_eq!(account_sid(&name).unwrap(), me, "{name}");
        assert_eq!(account_sid(&me).unwrap(), me);
        account_sid("no such account").unwrap_err();
        assert_eq!(account_name("S-1-5-21-9-9-9-9"), "S-1-5-21-9-9-9-9");
        assert_eq!(account_name("nobody"), "nobody");
        assert!(me == SYSTEM || is_one_user(&me), "{me}");
        for several in [EVERYONE, SYSTEM, ADMINISTRATORS, "S-1-5-32-545", "nobody"] {
            assert!(!is_one_user(several), "{several}");
        }
    }
}
