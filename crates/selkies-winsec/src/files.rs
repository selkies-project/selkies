/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The files Selkies keeps to its user, and the check of the ones it is handed.
//!
//! What a folder passes on decides who reaches a file made in it, and one made at the root of a
//! drive passes on reading to every account and changing to every signed-in one. So the state
//! directory and a secret in it are made with a list of their own ([`private_dir`],
//! [`create_private`]), and a file someone else made is looked at before it is believed
//! ([`open_checked`]): the check and the read go through one handle, so no name is swapped between
//! them.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FileBasicInfo, GetDriveTypeW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, GetVolumePathNameW, READ_CONTROL, WRITE_DAC,
};
use windows::core::{HSTRING, PCWSTR};

use crate::acl::{self, ANY, Descriptor, Intruder, READ, SYSTEM, WRITE};
use crate::os_error;

/// The right to remove what is in a folder (`FILE_DELETE_CHILD`).
const REMOVE_WITHIN: u32 = 0x40;

/// What nobody but the trusted may do to a file that is handed to Selkies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Others {
    /// Read it, as every account may, but not change it.
    MayRead,
    /// Neither: it holds a key.
    MayNothing,
}

impl Others {
    /// The rights nobody else may have.
    fn refused(self) -> u32 {
        match self {
            Others::MayRead => WRITE,
            Others::MayNothing => WRITE | READ,
        }
    }
}

fn raw(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn refused(path: &Path, why: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} is refused: {why}", path.display()),
    )
}

/// Refuse `file`, opened from `path`, where an account other than this user, SYSTEM, and the
/// Administrators owns it or may do what `others` leaves out.
///
/// # Errors
/// `PermissionDenied` naming the account, or what reading the list failed with.
pub fn check(file: &File, path: &Path, others: Others) -> io::Result<()> {
    let me = acl::current_user()?;
    match Descriptor::of_file(raw(file))?.intruder(&me, others.refused()) {
        Some(intruder) => Err(refused(path, intruder)),
        None => Ok(()),
    }
}

/// Open `path` to read it, following links, where it passes [`check`].
///
/// # Errors
/// It cannot be opened, or is refused.
pub fn open_checked(path: &Path, others: Others) -> io::Result<File> {
    let file = File::open(path)?;
    check(&file, path, others)?;
    Ok(file)
}

/// Refuse the file at `path` where no server a service starts would believe it, asked before it is
/// known whose server that is: SYSTEM and the Administrators may have it, and one user beside them,
/// for whom the file then passes [`check`]. A group is refused whoever is in it.
///
/// # Errors
/// `PermissionDenied` naming the account, or what opening the file or reading its list failed with.
pub fn check_for_one_user(path: &Path, others: Others) -> io::Result<()> {
    let open = OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | READ_CONTROL).0)
        .open(path)?;
    match Descriptor::of_file(raw(&open))?.intruder_beside_one(others.refused()) {
        Some(intruder) => Err(refused(path, intruder)),
        None => Ok(()),
    }
}

/// The variable that names another state directory, for a server that is to leave nothing in the
/// profile.
pub const STATE_VARIABLE: &str = "SELKIES_DATA_DIR";

/// The state directory of this user, `%LOCALAPPDATA%\Selkies` or the one [`STATE_VARIABLE`] names,
/// made where missing and closed to every other account: the certificate and its key, the print spool,
/// and the saved display layout.
///
/// # Errors
/// The environment names no profile, or no whole path, or the folder is another account's or cannot be closed.
pub fn state_dir() -> io::Result<PathBuf> {
    let dir = state_dir_in(|name| std::env::var_os(name)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither LOCALAPPDATA nor USERPROFILE names a folder",
        )
    })?;
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{STATE_VARIABLE} is to begin with a drive: {}",
                dir.display()
            ),
        ));
    }
    private_dir(&dir)?;
    Ok(dir)
}

/// Where the state directory is in the environment `get` reads, made or not. One that is named is
/// given as it is written, so that a name which is no whole path is not passed over for the profile.
pub fn state_dir_in(get: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(named) = get(STATE_VARIABLE).filter(|named| !named.is_empty()) {
        return Some(PathBuf::from(named));
    }
    let folder = |name: &str| get(name).map(PathBuf::from).filter(|dir| dir.is_absolute());
    let local = folder("LOCALAPPDATA")
        .or_else(|| folder("USERPROFILE").map(|home| home.join("AppData").join("Local")))?;
    Some(local.join("Selkies"))
}

/// Make `dir` a folder only this user, SYSTEM, and the Administrators reach, and everything made in
/// it later. One that is there keeps what is in it and takes that list. The list is read back, since
/// a volume without any takes one and forgets it; reading is not asked about then, which Wine leaves
/// open on every folder.
///
/// # Errors
/// It is a link, another account's, or on a volume that keeps no lists.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let me = acl::current_user()?;
    let own = Descriptor::parse(&acl::own(&me, true))?;
    let attributes = own.attributes();
    // SAFETY: the name and the descriptor outlive the call.
    let made = unsafe { CreateDirectoryW(&HSTRING::from(dir), Some(&raw const attributes)) };
    if let Err(error) = made
        && error.code() != ERROR_ALREADY_EXISTS.to_hresult()
    {
        return Err(os_error(error));
    }
    let open = OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(dir)?;
    let found = open.metadata()?;
    if !found.is_dir() || found.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(refused(dir, "it is no folder of its own"));
    }
    let now = Descriptor::of_file(raw(&open))?;
    if let Some(intruder @ Intruder::Owns(_)) = now.intruder(&me, 0) {
        return Err(refused(dir, intruder));
    }
    if now.is_protected() && now.intruder(&me, ANY).is_none() {
        return Ok(());
    }
    own.protect(raw(&open))?;
    match Descriptor::of_file(raw(&open))?.intruder(&me, WRITE) {
        Some(intruder) => Err(refused(dir, intruder)),
        None => Ok(()),
    }
}

/// Believe `dir`, a folder beside the program that someone may have put there: one of this user's, as
/// is each file in it whose name `own` knows, which is then closed to other accounts as
/// [`private_dir`] does. Where they could write into it until now, what is in it counts only if they
/// can write into the program's own folder as well: a folder made at the root of a drive lets every
/// signed-in account do both, and who can exchange the program needs no way through its files.
/// Returns whether it is closed now; one that cannot be, as where it was made with an
/// administrator's rights, is believed on the same terms. A volume that keeps no lists, as that of most sticks, says nothing of whose a folder is, and is
/// believed where it is one of this computer's.
///
/// # Errors
/// It is no folder, a link, or another account's, a file in it is, or it alone was open to others.
pub fn own_dir(dir: &Path, own: impl Fn(&str) -> bool) -> io::Result<bool> {
    let open = open_itself(dir)?;
    let found = open.metadata()?;
    if !found.is_dir() || is_link(&found) {
        return Err(refused(dir, "it is no folder of its own"));
    }
    if !keeps_lists(&open)? {
        return if is_remote(dir)? {
            Err(refused(dir, "its share does not say whose it is"))
        } else {
            Ok(false)
        };
    }
    let me = acl::current_user()?;
    let intruder = Descriptor::of_file(raw(&open))?.intruder(&me, WRITE);
    if let Some(intruder @ Intruder::Owns(_)) = intruder {
        return Err(refused(dir, intruder));
    }
    let mut is_empty = true;
    for entry in std::fs::read_dir(dir)? {
        is_empty = false;
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(&own) {
            continue;
        }
        let path = entry.path();
        let file = open_itself(&path)?;
        if is_link(&file.metadata()?) {
            return Err(refused(&path, "it is a link"));
        }
        if let Some(intruder @ Intruder::Owns(_)) =
            Descriptor::of_file(raw(&file))?.intruder(&me, 0)
        {
            return Err(refused(&path, intruder));
        }
    }
    // Whether others may write into it who may not exchange the program.
    let program = open_itself(dir.parent().unwrap_or(dir))?;
    let program = Descriptor::of_file(raw(&program))?.intruder(&me, WRITE);
    let intruder = intruder.filter(|_| program.is_none());
    if let Some(intruder) = &intruder
        && !is_empty
    {
        return Err(refused(dir, intruder));
    }
    drop(open);
    match private_dir(dir) {
        Err(why) if intruder.is_some() => Err(why),
        closed => Ok(closed.is_ok()),
    }
}

/// Opens what is at `path` to look at it, a link itself and not what it leads to.
fn open_itself(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode((FILE_READ_ATTRIBUTES | READ_CONTROL).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
}

fn is_link(found: &std::fs::Metadata) -> bool {
    found.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// Whether the volume of `file` keeps access control lists.
fn keeps_lists(file: &File) -> io::Result<bool> {
    let mut flags = 0;
    // SAFETY: the handle is open, and the number outlives the call.
    unsafe {
        GetVolumeInformationByHandleW(raw(file), None, None, None, Some(&raw mut flags), None)
    }
    .map_err(os_error)?;
    Ok(flags & FILE_PERSISTENT_ACLS != 0)
}

/// Whether `path` is on another computer.
fn is_remote(path: &Path) -> io::Result<bool> {
    let mut root = [0; 512];
    // SAFETY: the name ends in a zero, and the room is as long as it says.
    unsafe { GetVolumePathNameW(&HSTRING::from(path), &mut root) }.map_err(os_error)?;
    // SAFETY: the call before ended the name in a zero.
    Ok(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_REMOTE)
}

/// The type of a drive that is another computer's, as `GetDriveTypeW` says it.
const DRIVE_REMOTE: u32 = 4;
/// The flag of a volume that keeps access control lists.
const FILE_PERSISTENT_ACLS: u32 = 8;

/// A new, empty file at `path` that only this user, SYSTEM, and the Administrators reach, in the
/// place of one that is there: writing into that one would leave it whose it is.
///
/// # Errors
/// The old file cannot be removed or the new one made.
pub fn create_private(path: &Path) -> io::Result<File> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let me = acl::current_user()?;
    let own = Descriptor::parse(&acl::own(&me, false))?;
    let attributes = own.attributes();
    // SAFETY: the name and the descriptor outlive the call; the handle is this function's to give.
    unsafe {
        let made = CreateFileW(
            &HSTRING::from(path),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ,
            Some(&raw const attributes),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(os_error)?;
        Ok(File::from_raw_handle(made.0))
    }
}

/// Refuse the file or folder behind `handle`, opened from `path`, where an account without
/// administrator rights could change it or exchange what is in it; this user is one here too, as for
/// [`check_program`]. It is for what a program with administrator rights writes in.
///
/// # Errors
/// `PermissionDenied` naming the account, or what reading the list failed with.
pub fn check_administrators_own(handle: BorrowedHandle<'_>, path: &Path) -> io::Result<()> {
    let list = Descriptor::of_file(HANDLE(handle.as_raw_handle()))?;
    match list.intruder(SYSTEM, WRITE | REMOVE_WITHIN) {
        Some(intruder) => Err(refused(path, intruder)),
        None => Ok(()),
    }
}

/// Refuse a program that an account without administrator rights could exchange, or lay a library
/// beside: this user is one here, since the programs that run without those rights run as this user
/// too. Asked of the program, everything in its folder, the folder, and those above it.
///
/// # Errors
/// `PermissionDenied` naming the account, or what reading a list failed with.
pub fn check_program(path: &Path) -> io::Result<()> {
    let refuse = |path: &Path, rights: u32| {
        let open = OpenOptions::new()
            .access_mode((FILE_READ_ATTRIBUTES | READ_CONTROL).0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(path)?;
        match Descriptor::of_file(raw(&open))?.intruder(SYSTEM, rights) {
            Some(intruder) => Err(refused(path, intruder)),
            None => Ok(()),
        }
    };
    refuse(path, WRITE)?;
    let Some(folder) = path.parent() else {
        return Ok(());
    };
    refuse(folder, WRITE | REMOVE_WITHIN)?;
    for entry in std::fs::read_dir(folder)? {
        refuse(&entry?.path(), WRITE)?;
    }
    // Every account may make folders at the root of a drive, which exchanges none that is there.
    let exchange = (WRITE & !0x6) | REMOVE_WITHIN;
    folder
        .ancestors()
        .skip(1)
        .try_for_each(|above| refuse(above, exchange))
}

/// What tells one state of a file from the next: which file it is, when it was written, when
/// anything of it changed (the list that guards it too), and its size. The time of its making says
/// nothing: a file renamed over another within seconds is given the old one's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    volume: u32,
    index: u64,
    written: i64,
    changed: i64,
    size: u64,
}

/// The [`Identity`] of `file`.
///
/// # Errors
/// The file cannot be asked.
pub fn identity(file: &File) -> io::Result<Identity> {
    let mut found = BY_HANDLE_FILE_INFORMATION::default();
    let mut times = FILE_BASIC_INFO::default();
    // SAFETY: the handle is the file's, and each structure is as long as said.
    unsafe {
        GetFileInformationByHandle(raw(file), &mut found)?;
        GetFileInformationByHandleEx(
            raw(file),
            FileBasicInfo,
            (&raw mut times).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )?;
    }
    let wide = |high: u32, low: u32| u64::from(high) << 32 | u64::from(low);
    Ok(Identity {
        volume: found.dwVolumeSerialNumber,
        index: wide(found.nFileIndexHigh, found.nFileIndexLow),
        written: times.LastWriteTime,
        changed: times.ChangeTime,
        size: wide(found.nFileSizeHigh, found.nFileSizeLow),
    })
}

/// The [`Identity`] of the file `path` names, links followed.
///
/// # Errors
/// It cannot be opened or asked.
pub fn identity_of(path: &Path) -> io::Result<Identity> {
    identity(&File::open(path)?)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// Put the list `text` spells on `path`; `{me}` in it is this user.
    fn relist(path: &Path, text: &str) {
        let me = acl::current_user().unwrap();
        let file = OpenOptions::new()
            .access_mode((READ_CONTROL | WRITE_DAC).0)
            .open(path)
            .unwrap();
        let list = Descriptor::parse(&text.replace("{me}", &me)).unwrap();
        list.protect(raw(&file)).unwrap();
    }

    #[test]
    fn the_state_directory_is_in_the_local_profile() {
        let of = |vars: &'static [(&str, &str)]| {
            state_dir_in(|name| {
                vars.iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, value)| value.into())
            })
        };
        let local = PathBuf::from(r"C:\Users\u\AppData\Local\Selkies");
        assert_eq!(
            of(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]),
            Some(local.clone())
        );
        assert_eq!(of(&[("USERPROFILE", r"C:\Users\u")]), Some(local));
        assert_eq!(of(&[("LOCALAPPDATA", "")]), None);
        let named = |named: &str| {
            state_dir_in(|name| match name {
                STATE_VARIABLE => Some(named.into()),
                "LOCALAPPDATA" => Some(r"C:\l".into()),
                _ => None,
            })
        };
        for (name, dir) in [(r"D:\s", r"D:\s"), ("s", "s"), ("", r"C:\l\Selkies")] {
            assert_eq!(named(name), Some(PathBuf::from(dir)));
        }
        assert_eq!(of(&[("LOCALAPPDATA", r"\etc")]), None);
        assert_eq!(of(&[]), None);
    }

    #[test]
    fn a_private_folder_and_a_file_in_it_pass_the_check() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("a").join("state");
        private_dir(&dir).unwrap();
        private_dir(&dir).expect("again");
        let secret = dir.join("s.key");
        for text in ["one", "two"] {
            let mut file = create_private(&secret).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            drop(file);
            let file = open_checked(&secret, Others::MayNothing).unwrap();
            assert_eq!(io::read_to_string(file).unwrap(), text);
        }
    }

    #[test]
    fn a_folder_that_was_open_to_others_is_closed() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("open");
        std::fs::create_dir(&dir).unwrap();
        private_dir(&dir).unwrap();
        let me = acl::current_user().unwrap();
        let open = OpenOptions::new()
            .access_mode(READ_CONTROL.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(&dir)
            .unwrap();
        let now = Descriptor::of_file(raw(&open)).unwrap();
        assert_eq!(now.intruder(&me, WRITE), None);
    }

    #[test]
    fn a_file_others_may_write_is_refused_and_one_they_read_only_as_a_key() {
        let top = tempfile::tempdir().unwrap();
        let path = top.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        relist(&path, "D:P(A;;FA;;;{me})(A;;FR;;;WD)");
        open_checked(&path, Others::MayRead).expect("read by others");
        let key = open_checked(&path, Others::MayNothing).unwrap_err();
        assert_eq!(key.kind(), io::ErrorKind::PermissionDenied, "{key}");
        relist(&path, "D:P(A;;FA;;;{me})(A;;FA;;;WD)");
        let error = open_checked(&path, Others::MayRead).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }

    #[test]
    fn a_secret_for_a_service_is_one_users_and_no_groups() {
        let top = tempfile::tempdir().unwrap();
        let path = top.path().join("p");
        drop(create_private(&path).unwrap());
        let ask = || check_for_one_user(&path, Others::MayNothing);
        ask().unwrap();
        relist(&path, "D:P(A;;FA;;;{me})(A;;0x1200a9;;;BU)");
        assert_eq!(ask().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let missing = check_for_one_user(&top.path().join("none"), Others::MayNothing);
        assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_program_the_user_may_exchange_is_refused() {
        let top = tempfile::tempdir().unwrap();
        let path = top.path().join("p.exe");
        std::fs::write(&path, b"x").unwrap();
        let error = check_program(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }

    #[test]
    fn a_file_in_the_place_of_the_state_directory_is_refused() {
        let top = tempfile::tempdir().unwrap();
        let path = top.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        private_dir(&path).unwrap_err();
    }

    #[test]
    fn a_folder_beside_the_program_is_believed_where_nobody_else_could_fill_it_alone() {
        let top = tempfile::tempdir().unwrap();
        let (program, dir) = (top.path().join("p"), top.path().join("p").join("data"));
        let own = |name: &str| name == "vault.key";
        private_dir(&program).unwrap();
        assert!(own_dir(&dir, own).is_err(), "there is none");
        std::fs::write(&dir, "").unwrap();
        assert!(own_dir(&dir, own).is_err(), "it is a file");
        std::fs::remove_file(&dir).unwrap();

        let me = acl::current_user().unwrap();
        let open_to_all = |dir: &Path| {
            let text = format!("O:{me}D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;WD)");
            let list = Descriptor::parse(&text).unwrap();
            let folder = OpenOptions::new()
                .access_mode((READ_CONTROL | WRITE_DAC).0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(dir)
                .unwrap();
            list.protect(raw(&folder)).unwrap();
        };
        let may_write = |dir: &Path| {
            let now = Descriptor::of_file(raw(&open_itself(dir).unwrap())).unwrap();
            now.intruder(&me, WRITE).is_some()
        };
        std::fs::create_dir(&dir).unwrap();
        open_to_all(&dir);
        assert!(own_dir(&dir, own).unwrap());
        assert!(!may_write(&dir), "it is closed to them");
        std::fs::write(dir.join("vault.key"), "x").unwrap();
        own_dir(&dir, own).unwrap();
        open_to_all(&dir);
        let refused = own_dir(&dir, own).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        // As in a folder at the root of a drive, where the program is as open as its files.
        // Wine hands the list of the folder above down all the same, and says that it is not closed.
        open_to_all(&program);
        assert_eq!(own_dir(&dir, own).unwrap(), !may_write(&dir));
    }

    #[test]
    fn an_edit_that_keeps_the_length_changes_the_identity() {
        let top = tempfile::tempdir().unwrap();
        let path = top.path().join("f");
        let look = || identity_of(&path).unwrap();
        std::fs::write(&path, b"one").unwrap();
        let first = look();
        assert_eq!(first, look());
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&path, b"two").unwrap();
        let second = look();
        assert_ne!(first, second);
        let new = top.path().join("n");
        std::fs::write(&new, b"six").unwrap();
        std::fs::rename(&new, &path).unwrap();
        assert_ne!(second, look());
    }
}
