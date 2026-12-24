/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The handle walk on Windows: `NtCreateFile` opens each name relative to the handle of the
//! directory before it, and the handle itself says where it landed.
//!
//! A name is opened as whatever is there, a link as the link, and only then followed where the
//! caller follows one. A junction or symbolic link is told by its tag: other reparse points, the
//! ones deduplication and cloud folders leave, are files like any.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_COMPLETE_IF_OPLOCKED, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE,
    FILE_OPEN, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION,
    FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, FileRenameInformationEx,
    NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
    NtSetInformationFile,
};
use windows::Win32::Foundation::{
    ERROR_CANT_RESOLVE_FILENAME, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
    STATUS_OPLOCK_BREAK_IN_PROGRESS, UNICODE_STRING, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ACCESS_RIGHTS, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_NAME_NORMALIZED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FileAttributeTagInfo, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx,
    FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileIdInfo, FileStandardInfo,
    GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, SYNCHRONIZE, SetFileInformationByHandle, VOLUME_NAME_DOS,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::core::{Error, PWSTR};

use crate::FileRoot;
use crate::dir::{Kind, Status};

/// An open directory or entry.
pub type Handle = OwnedHandle;

/// What parts the components of a path a request names.
pub(crate) const SEPARATORS: &[char] = &['/', '\\'];

/// `FILE_RENAME_INFORMATION`'s flags: replace the file of that name, and take the name from it at once
/// though it is open (ntifs.h, `FILE_RENAME_REPLACE_IF_EXISTS` and `FILE_RENAME_POSIX_SEMANTICS`).
const RENAME_REPLACES: u32 = 1;
const RENAME_AT_ONCE: u32 = 2;

/// The bit of a reparse tag that says it stands for another name (`IsReparseTagNameSurrogate`).
const NAME_SURROGATE: u32 = 0x2000_0000;

/// How often, and how far apart, an open is tried that another program's oplock holds up.
const OPLOCK_TRIES: u32 = 100;
const OPLOCK_WAIT: Duration = Duration::from_millis(10);

/// What a pin asks for: where it is and what it is. Reading a file or listing a directory is asked
/// for when that is done (`reopen`).
const PIN: FILE_ACCESS_RIGHTS = FILE_ACCESS_RIGHTS(FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0);

/// Whether `part` is one name component that means the same to every program: no separator, no
/// stream of another file (`a:b`), no wildcard, no name of a device, and no trailing dot or space,
/// which Windows drops from a path but not from a handle's.
pub(crate) fn is_name(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with([' ', '.'])
        || part.contains(|c| {
            c <= '\u{1f}' || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return false;
    }
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = |stem: &str| {
        let digit = stem.strip_prefix("COM").or(stem.strip_prefix("LPT"));
        digit.is_some_and(|digit| {
            let mut chars = digit.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        })
    };
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    );
    !device && !numbered(&stem)
}

/// Whether `resolved` is `base` or under it (`FileRoot::within`): both are spelled as a handle's
/// final path is, so they compare name by name, case included. A folder can be case-sensitive.
pub(crate) fn within(base: &Path, resolved: &Path) -> bool {
    resolved.starts_with(base)
}

fn raw(handle: &Handle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Open `name` relative to `dir`: `dir` itself where it is empty.
///
/// Another program's oplock on a file has an open wait until that program answers, with no bound, so
/// one that never does would hold the thread of every request for the file. The open does not wait:
/// it is tried again for a second, then given up on as `WouldBlock`.
fn open_at(
    dir: &Handle,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: NTCREATEFILE_CREATE_DISPOSITION,
    options: NTCREATEFILE_CREATE_OPTIONS,
) -> io::Result<Handle> {
    let mut wide: Vec<u16> = name.encode_wide().collect();
    let bytes = u16::try_from(wide.len() * 2).map_err(|_| io::ErrorKind::InvalidFilename)?;
    let object_name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: PWSTR(wide.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: raw(dir),
        ObjectName: &raw const object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    for _ in 0..OPLOCK_TRIES {
        let (mut handle, mut io_status) = (HANDLE::default(), IO_STATUS_BLOCK::default());
        // SAFETY: the name, the attributes that point to it, and the outputs outlive the call, and a
        // handle it returns is this function's own.
        unsafe {
            let status = NtCreateFile(
                &raw mut handle,
                access,
                &raw const attributes,
                &raw mut io_status,
                None,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                disposition,
                options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_COMPLETE_IF_OPLOCKED,
                None,
                0,
            );
            if status.is_err() {
                return Err(refused(status));
            }
            let opened = OwnedHandle::from_raw_handle(handle.0);
            if status != STATUS_OPLOCK_BREAK_IN_PROGRESS {
                return Ok(opened);
            }
        }
        std::thread::sleep(OPLOCK_WAIT);
    }
    Err(io::ErrorKind::WouldBlock.into())
}

/// A call's failure under its Win32 number, which `io::Error` knows the kinds of.
fn failed(e: Error) -> io::Error {
    WIN32_ERROR::from_error(&e)
        .map_or_else(|| e.into(), |e| io::Error::from_raw_os_error(e.0 as i32))
}

/// The error a call of the native interface answered with.
fn refused(status: NTSTATUS) -> io::Error {
    // SAFETY: a pure translation of one code to another.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

/// What Windows says of a link where none may be: the kind of Linux's `ELOOP`.
fn link_refused() -> io::Error {
    io::Error::from_raw_os_error(ERROR_CANT_RESOLVE_FILENAME.0 as i32)
}

/// The attributes of what a handle holds. FAT answers this class and not the one with the tag.
fn attributes(handle: &Handle) -> io::Result<u32> {
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the structure is the one the class names, of the size passed.
    unsafe {
        GetFileInformationByHandleEx(
            raw(handle),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(failed)?;
    Ok(info.FileAttributes)
}

/// Refuse a handle that holds a link: a junction or a symbolic link.
fn refuse_link(handle: &Handle) -> io::Result<()> {
    if attributes(handle)? & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Ok(());
    }
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the structure is the one the class names, of the size passed.
    unsafe {
        GetFileInformationByHandleEx(
            raw(handle),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(failed)?;
    if info.ReparseTag & NAME_SURROGATE != 0 {
        return Err(link_refused());
    }
    Ok(())
}

/// Where a handle's open really landed, in the spelling `std::fs::canonicalize` answers with.
pub(crate) fn landed(handle: &Handle) -> io::Result<PathBuf> {
    let mut wide = vec![0u16; 512];
    loop {
        // SAFETY: the call writes at most the slice it is handed.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                raw(handle),
                &mut wide,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
            )
        } as usize;
        match len {
            0 => return Err(io::Error::last_os_error()),
            len if len < wide.len() => {
                return Ok(PathBuf::from(OsString::from_wide(&wide[..len])));
            }
            len => wide.resize(len, 0),
        }
    }
}

fn root(base: &Path, access: FILE_ACCESS_RIGHTS) -> io::Result<Handle> {
    let handle = OwnedHandle::from(
        OpenOptions::new()
            .access_mode(access.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(base)?,
    );
    if attributes(&handle)? & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    if landed(&handle)? != base {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "another directory took the root's name",
        ));
    }
    Ok(handle)
}

/// The root, to read or make entries in.
pub(crate) fn open_root(base: &Path) -> io::Result<Handle> {
    root(base, FILE_GENERIC_READ)
}

/// The directory `name` in `dir`, following a link, made first where `create` asks and it is
/// missing. A `name` that is not one name is refused here too, since a leaf reaches this unchecked
/// (`FileRoot::open_resolved_fd`), and `NtCreateFile` would walk `a\b` with no check between.
pub(crate) fn open_dir(dir: &Handle, name: &str, create: bool) -> io::Result<Handle> {
    if !is_name(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = OsStr::new(name);
    let disposition = if create { FILE_OPEN_IF } else { FILE_OPEN };
    let options = FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    let opened = open_at(dir, name, FILE_GENERIC_READ, disposition, options)?;
    if attributes(&opened)? & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return open_at(dir, name, FILE_GENERIC_READ, FILE_OPEN, FILE_DIRECTORY_FILE);
    }
    Ok(opened)
}

/// The root, held without the right to list it.
pub(crate) fn pin_root(base: &Path) -> io::Result<Handle> {
    root(base, PIN)
}

/// The directory `name` in `dir`, held without the right to list it; a link is refused.
pub(crate) fn pin_dir(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    let options = FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    let opened = open_at(dir, name, PIN, FILE_OPEN, options)?;
    refuse_link(&opened)?;
    Ok(opened)
}

/// The entry `name` in `dir`, held without reading it: a link as the link.
pub(crate) fn pin_entry(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    open_at(dir, name, PIN, FILE_OPEN, FILE_OPEN_REPARSE_POINT)
}

/// Whether a pinned entry is a regular file, and its size; a link is refused.
pub(crate) fn status(entry: &Handle) -> io::Result<(bool, u64)> {
    refuse_link(entry)?;
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: the structure is the one the class names, of the size passed.
    unsafe {
        GetFileInformationByHandleEx(
            raw(entry),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    }
    .map_err(failed)?;
    Ok((!info.Directory, u64::try_from(info.EndOfFile).unwrap_or(0)))
}

/// The volume and the number on it of the object a handle holds, which no rename changes. A
/// filesystem without the 128-bit number (FAT) is asked for the 64-bit one.
fn identity(handle: &Handle) -> io::Result<(u64, u128)> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the structure is the one the class names, of the size passed.
    let asked = unsafe {
        GetFileInformationByHandleEx(
            raw(handle),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if asked.is_ok() {
        let id = u128::from_le_bytes(info.FileId.Identifier);
        return Ok((info.VolumeSerialNumber, id));
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the call fills the one structure it is handed.
    unsafe { GetFileInformationByHandle(raw(handle), &raw mut info) }.map_err(failed)?;
    let id = (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), id))
}

/// Open a pinned entry for reading, at its start and with a position of its own.
///
/// The open takes the handle for its name, so it is the same object whatever its name is now. One
/// turned into a link in place since leads elsewhere, and is refused. Which object each handle holds
/// is asked, not where it is: a name can move between two questions, or be taken by another file.
pub(crate) fn reopen(entry: &Handle) -> io::Result<File> {
    let opened = open_at(
        entry,
        OsStr::new(""),
        FILE_GENERIC_READ,
        FILE_OPEN,
        NTCREATEFILE_CREATE_OPTIONS(0),
    )?;
    if identity(&opened)? != identity(entry)? {
        return Err(link_refused());
    }
    Ok(File::from(opened))
}

/// Remove the file a pin holds as `entry`, whatever its name in `_dir` is now.
///
/// Its name goes at once, as `unlink` takes it, where the filesystem can do that; elsewhere, when
/// the last handle to it closes.
pub(crate) fn remove(_dir: &Handle, _name: &OsStr, entry: &Handle) -> io::Result<()> {
    let doomed = open_at(
        entry,
        OsStr::new(""),
        FILE_ACCESS_RIGHTS(DELETE.0 | SYNCHRONIZE.0),
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
    )?;
    let now = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
        ),
    };
    let on_close = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: each structure is the one its class names, of the size passed.
    unsafe {
        SetFileInformationByHandle(
            raw(&doomed),
            FileDispositionInfoEx,
            (&raw const now).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
        .or_else(|_| {
            SetFileInformationByHandle(
                raw(&doomed),
                FileDispositionInfo,
                (&raw const on_close).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        })
    }
    .map_err(failed)
}

/// A time of the system's, in 100 ns from 1601, as seconds and nanoseconds from 1970.
fn unix_time(filetime: i64) -> (i64, u32) {
    const EPOCH: i64 = 116_444_736_000_000_000;
    let since = filetime.saturating_sub(EPOCH);
    let nanos = since.rem_euclid(10_000_000) * 100;
    (
        since.div_euclid(10_000_000),
        u32::try_from(nanos).unwrap_or(0),
    )
}

/// What a directory or a handle says of an entry, from its attributes, and its tag where it is a
/// reparse point.
fn status_from(attributes: u32, tag: u32, size: i64, written: i64) -> Status {
    let link = attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && tag & NAME_SURROGATE != 0;
    Status {
        kind: if link {
            Kind::Other
        } else if attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            Kind::Directory
        } else {
            Kind::File
        },
        size: u64::try_from(size).unwrap_or(0),
        mtime: unix_time(written),
        mode: 0o644,
    }
}

/// What the object a handle holds is; a link is refused.
fn status_of(handle: &Handle) -> io::Result<Status> {
    let (_, size) = status(handle)?;
    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the structure is the one the class names, of the size passed.
    unsafe {
        GetFileInformationByHandleEx(
            raw(handle),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    }
    .map_err(failed)?;
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    Ok(status_from(
        info.FileAttributes,
        0,
        size,
        info.LastWriteTime,
    ))
}

/// The entries of one directory, read from a handle of its own a buffer at a time.
struct Entries {
    dir: Handle,
    buffer: Vec<u64>,
    /// Where in the buffer the next entry is; `None` asks the system for more.
    next: Option<usize>,
    restart: bool,
}

impl Entries {
    /// The handle is the directory `dir` holds, opened anew with the right to list it.
    fn of(dir: &Handle) -> io::Result<Self> {
        Ok(Entries {
            dir: open_at(
                dir,
                OsStr::new(""),
                FILE_GENERIC_READ,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
            )?,
            buffer: vec![0; 8192],
            next: None,
            restart: true,
        })
    }

    fn fill(&mut self) -> bool {
        let class = if std::mem::take(&mut self.restart) {
            FileFullDirectoryRestartInfo
        } else {
            FileFullDirectoryInfo
        };
        // SAFETY: the buffer is aligned for the entries, and its length in bytes is passed.
        let filled = unsafe {
            GetFileInformationByHandleEx(
                raw(&self.dir),
                class,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * size_of::<u64>()) as u32,
            )
        };
        self.next = filled.is_ok().then_some(0);
        filled.is_ok()
    }
}

impl Iterator for Entries {
    type Item = (OsString, Status);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.next.is_none() && !self.fill() {
                return None;
            }
            let at = self.next?;
            // SAFETY: the system wrote whole entries, each aligned and at the offset the one before
            // it gives, with a name of the length it states behind it.
            let (name, status) = unsafe {
                let entry = self
                    .buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<FILE_FULL_DIR_INFO>();
                let next = (*entry).NextEntryOffset as usize;
                self.next = (next != 0).then_some(at + next);
                let name = std::slice::from_raw_parts(
                    (&raw const (*entry).FileName).cast::<u16>(),
                    (*entry).FileNameLength as usize / 2,
                );
                // The field that sizes extended attributes holds a reparse point's tag instead.
                let status = status_from(
                    (*entry).FileAttributes,
                    (*entry).EaSize,
                    (*entry).EndOfFile,
                    (*entry).LastWriteTime,
                );
                (OsString::from_wide(name), status)
            };
            if name != "." && name != ".." {
                return Some((name, status));
            }
        }
    }
}

/// Every entry of `dir` with its status.
pub(crate) fn entries(dir: &Handle) -> io::Result<impl Iterator<Item = (OsString, Status)>> {
    Entries::of(dir)
}

/// Every entry of `dir`, a link followed where it stays under `root`.
pub(crate) fn listing(
    root: &FileRoot,
    dir: &Handle,
) -> io::Result<impl Iterator<Item = (OsString, io::Result<Status>)>> {
    let entries = Entries::of(dir)?;
    Ok(entries.map(move |(name, own)| {
        if own.kind != Kind::Other {
            return (name, Ok(own));
        }
        let options = NTCREATEFILE_CREATE_OPTIONS(0);
        let followed = open_at(dir, &name, PIN, FILE_OPEN, options);
        let status = match followed {
            Ok(target) if landed(&target).is_ok_and(|at| root.within(&at)) => status_of(&target),
            Ok(_) => Ok(own),
            Err(e) => Err(e),
        };
        (name, status)
    }))
}

/// The directory `name` in `dir`, no link followed.
pub(crate) fn open_child_dir(dir: &Handle, name: &OsStr) -> io::Result<Handle> {
    let options = FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    let opened = open_at(dir, name, FILE_GENERIC_READ, FILE_OPEN, options)?;
    refuse_link(&opened)?;
    Ok(opened)
}

/// The regular file `name` in `dir`, no link followed.
pub(crate) fn open_file(dir: &Handle, name: &OsStr) -> io::Result<(File, Status)> {
    let entry = pin_entry(dir, name)?;
    let status = status_of(&entry)?;
    if status.kind != Kind::File {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((reopen(&entry)?, status))
}

/// `name` where it is one name component ([`is_name`]).
fn checked(name: &str) -> io::Result<&OsStr> {
    if is_name(name) {
        Ok(OsStr::new(name))
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

/// Make the directory `name` in `dir`.
pub(crate) fn make_dir(dir: &Handle, name: &str) -> io::Result<()> {
    let options = FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    open_at(dir, checked(name)?, PIN, FILE_CREATE, options)?;
    Ok(())
}

/// Create the file `name` in `dir`.
pub(crate) fn create_file(dir: &Handle, name: &str) -> io::Result<File> {
    let options = FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    let made = open_at(
        dir,
        checked(name)?,
        FILE_GENERIC_WRITE,
        FILE_CREATE,
        options,
    )?;
    Ok(File::from(made))
}

/// Open the file `name` in `dir` to append to: the right to append alone puts every write at the
/// end.
pub(crate) fn append_file(dir: &Handle, name: &str) -> io::Result<File> {
    let access = FILE_ACCESS_RIGHTS(FILE_APPEND_DATA.0 | PIN.0);
    let options = FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT;
    let opened = open_at(dir, checked(name)?, access, FILE_OPEN_IF, options)?;
    refuse_link(&opened)?;
    Ok(File::from(opened))
}

/// The size of `name` in `dir`.
pub(crate) fn size(dir: &Handle, name: &str) -> io::Result<u64> {
    Ok(status(&pin_entry(dir, checked(name)?)?)?.1)
}

/// Rename `staged` onto `dest`, both in `dir`, through the handle of the file: the name goes at
/// once from the file it replaces where the filesystem can do that, though another program has it
/// open.
pub(crate) fn replace_file(dir: &Handle, staged: &str, dest: &str) -> io::Result<()> {
    let staged = open_at(
        dir,
        checked(staged)?,
        FILE_ACCESS_RIGHTS(DELETE.0 | SYNCHRONIZE.0),
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
    )?;
    let name: Vec<u16> = checked(dest)?.encode_wide().collect();
    // The system asks for room for the structure and the whole name behind it.
    let length = size_of::<FILE_RENAME_INFORMATION>() + name.len() * size_of::<u16>();
    let mut buffer = vec![0u64; length.div_ceil(size_of::<u64>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let handle = raw(&staged);
    let rename = move |class| {
        let mut io_status = IO_STATUS_BLOCK::default();
        // SAFETY: the buffer is as long as said, and the handle stays open through the call.
        let status = unsafe {
            NtSetInformationFile(
                handle,
                &raw mut io_status,
                info.cast(),
                length as u32,
                class,
            )
        };
        if status.is_err() {
            Err(refused(status))
        } else {
            Ok(())
        }
    };
    // SAFETY: the buffer is aligned for the structure and holds it and the name behind it.
    unsafe {
        (*info).RootDirectory = raw(dir);
        (*info).FileNameLength = (name.len() * size_of::<u16>()) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
        (*info).Anonymous.Flags = RENAME_REPLACES | RENAME_AT_ONCE;
    }
    rename(FileRenameInformationEx).or_else(|_| {
        // SAFETY: as above.
        unsafe {
            (*info).Anonymous.Flags = 0;
            (*info).Anonymous.ReplaceIfExists = true;
        }
        rename(FileRenameInformation)
    })
}

/// Remove the file `name` from `dir`.
pub(crate) fn remove_child(dir: &Handle, name: &str) -> io::Result<()> {
    let name = checked(name)?;
    remove(dir, name, &pin_entry(dir, name)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WalkError;

    /// A junction, the link any account can make, by the names `mklink` takes.
    fn junction(link: &Path, target: &Path) {
        let plain = |path: &Path| path.to_str().unwrap().replacen(r"\\?\", "", 1);
        let made = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", &plain(link), &plain(target)])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    #[test]
    fn a_name_is_one_name_to_every_program() {
        for name in [
            "report.txt",
            ".profile",
            "COM10",
            "console",
            "a b",
            "é",
            "nul_",
        ] {
            assert!(is_name(name), "{name:?}");
        }
        for name in [
            "", ".", "..", "a/b", "a\\b", "a:b", "a.", "a ", "a*", "a?", "a\0", "NUL", "nul.txt",
            "Com1", "lpt9.log", "COM¹", "aux .txt", "CONIN$",
        ] {
            assert!(!is_name(name), "{name:?}");
        }
    }

    #[test]
    fn a_leaf_to_list_is_one_name_like_the_folders_above_it() {
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        std::fs::create_dir_all(base.join("docs/deep")).unwrap();
        let root = FileRoot::new(base);
        for name in [
            r"docs\deep",
            "docs.",
            "docs::$INDEX_ALLOCATION",
            "nul",
            "..",
        ] {
            let refused = root.open_resolved_fd(&[name.into()]).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
        assert_eq!(crate::file_parts(r"a\..\..\x"), None);
    }

    #[test]
    fn a_root_holds_what_is_under_it_and_no_name_like_its_own() {
        let within = |path: &str| within(Path::new(r"\\?\C:\srv\files"), Path::new(path));
        assert!(within(r"\\?\C:\srv\files") && within(r"\\?\C:\srv\files\a\b"));
        for path in [
            r"\\?\C:\srv\files2\a",
            r"\\?\C:\srv\Files\a",
            r"\\?\C:\srv",
            r"\\?\D:\srv\files\a",
            r"\\?\UNC\C\srv\files\a",
            "",
        ] {
            assert!(!within(path), "{path:?}");
        }
    }

    #[test]
    fn a_junction_is_followed_inside_the_root_and_refused_out_of_it() {
        let scratch = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(scratch.path()).unwrap();
        let (base, outside) = (top.join("root"), top.join("outside"));
        std::fs::create_dir_all(base.join("docs")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(base.join("docs/inside.txt"), b"inside").unwrap();
        std::fs::write(outside.join("inside.txt"), b"outside").unwrap();
        junction(&base.join("local"), &base.join("docs"));
        junction(&base.join("away"), &outside);
        let root = FileRoot::new(base.clone());

        let opened = root.open_resolved_fd(&["local".into()]).unwrap().unwrap();
        assert_eq!(opened.1, base.join("docs"));
        assert!(root.open_resolved_fd(&["away".into()]).unwrap().is_none());
        assert!(matches!(
            root.open_dir_fd(&["away".into(), "made".into()], true),
            Err(WalkError::Escape(_))
        ));
        assert!(!outside.join("made").exists());
        assert!(root.resolve_file_path("away/inside.txt").is_none());

        // A name swapped for a junction between the check and the act. A folder keeps its name
        // while something in it is open, so the swap waits for that.
        drop(opened);
        let file = root.resolve_file_path("docs/inside.txt").unwrap();
        let folder = root.resolve_file_path("docs").unwrap();
        let held = root.pin(&folder).unwrap();
        std::fs::rename(base.join("docs"), base.join("kept")).unwrap();
        junction(&base.join("docs"), &outside);
        for refused in [root.pin(&file), root.pin(&folder)] {
            assert!(matches!(
                refused,
                Err(WalkError::Io(e)) if e.raw_os_error() == Some(ERROR_CANT_RESOLVE_FILENAME.0 as i32)
            ));
        }
        assert_eq!(landed(&held.fd).unwrap(), base.join("kept"));
        drop(held);

        // The root itself.
        std::fs::rename(&base, top.join("was")).unwrap();
        junction(&base, &outside);
        assert!(root.open_dir_fd(&[], false).is_err() && root.pin(&file).is_err());
    }
}
