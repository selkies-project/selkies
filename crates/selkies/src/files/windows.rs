/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Handle-relative filesystem operations for the Windows file confinement.
//!
//! A directory stays open as a native handle while its children are opened, listed, created,
//! or renamed. `NtCreateFile` resolves a child relative to that object, not a path which another
//! local account can swap between validation and use. Leaf links are first inspected without
//! normal reparse processing; directory navigation can then reopen them normally, and the
//! confinement verifies the final object against its root before that handle reaches a caller.
//! Archive and upload paths retain the no-follow handle.
//!
//! Directory enumeration returns names read by `NtQueryDirectoryFile`, so it neither rewalks
//! the path nor opens a local account's substitute directory. Every API called here is supplied
//! by Windows 10 or later; no elevated file privilege is requested.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
    FileDispositionInformation, FileIdBothDirectoryInformation, FileRenameInformation,
    NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
    NtQueryDirectoryFile, NtSetInformationFile,
};
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, STATUS_NO_MORE_FILES,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ACCESS_RIGHTS, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_READ, FILE_ID_BOTH_DIR_INFO,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_MODE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, GETFINALPATHNAMEBYHANDLE_FLAGS,
    GetFileInformationByHandle, GetFinalPathNameByHandleW, SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::Win32::System::WindowsProgramming::RtlInitUnicodeString;
use windows::core::PCWSTR;

/// One name and the attributes a directory handle reports for it, without another path lookup.
pub(crate) struct DirectoryEntry {
    pub name: OsString,
    pub directory: bool,
    pub reparse: bool,
    pub size: u64,
    pub mtime: (i64, i64),
}

/// Metadata returned to the caller as an I/O error with the familiar Windows error number.
fn nt_error(status: NTSTATUS) -> io::Error {
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

/// Wide `name`, checked to be a single file name rather than a path, device, alternate stream,
/// or spelling Win32 would normalize into another name. Absolute roots bypass this because
/// their drive and namespace are the path being opened.
fn native_name(name: &OsStr, root: bool) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
    if !root {
        let text = name.to_string_lossy();
        let trimmed = text.trim_end_matches([' ', '.']);
        let stem = trimmed.split('.').next().unwrap_or_default();
        let upper = stem.to_ascii_uppercase();
        let reserved = matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
        ) || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|number| {
                matches!(
                    number,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if text.is_empty()
            || text == "."
            || text == ".."
            || trimmed.is_empty()
            || text != trimmed
            || reserved
            || text
                .chars()
                .any(|c| matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*') || c <= '\u{1f}')
            || wide[..wide.len() - 1].iter().any(|&c| {
                c == 0 || c == u16::from(b'/') || c == u16::from(b'\\') || c == u16::from(b':')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a native file name component",
            ));
        }
    }
    Ok(wide)
}

/// Reject a leaf that cannot be a native file name component before a route reads a body or
/// creates any object. `root` is false here because these are relative leaf names only.
pub(crate) fn validate_leaf(name: &OsStr) -> io::Result<()> {
    native_name(name, false).map(drop)
}

/// One absolute Win32 root as an NT namespace path. Relative objects do not carry a prefix;
/// their parent handle is their namespace root.
fn root_name(path: &Path) -> io::Result<Vec<u16>> {
    let absolute = std::path::absolute(path)?;
    let text = absolute.as_os_str().to_string_lossy();
    let native = if let Some(rest) = text.strip_prefix(r"\\?\") {
        format!(r"\??\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\") {
        format!(r"\??\UNC\{rest}")
    } else {
        format!(r"\??\{text}")
    };
    native_name(OsStr::new(&native), true)
}

/// Adapt the standard library's owned handle to the Windows crate's borrowed handle.
fn nt_handle(file: &impl AsRawHandle) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

/// Where an open handle actually landed, in Win32's normalized DOS spelling.
pub(crate) fn final_path(handle: &File) -> io::Result<PathBuf> {
    // SAFETY: the borrowed handle stays alive and each vector is writable for the reported size.
    unsafe {
        let mut size = 512usize;
        loop {
            let mut wide = vec![0u16; size];
            let written = GetFinalPathNameByHandleW(
                nt_handle(handle),
                &mut wide,
                GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
            ) as usize;
            if written == 0 {
                return Err(io::Error::last_os_error());
            }
            if written < wide.len() {
                wide.truncate(written);
                return Ok(PathBuf::from(OsString::from_wide(&wide)));
            }
            size = written
                .checked_add(1)
                .ok_or_else(|| io::Error::other("native path exceeds its bound"))?;
        }
    }
}

/// Open an object relative to `parent`, or an absolute root when it is absent. Successful
/// ownership transfers immediately from `NtCreateFile` into `File`; failed calls leave the
/// caller's handles untouched.
fn open_native(
    parent: Option<&File>,
    name: &OsStr,
    access: u32,
    disposition: NTCREATEFILE_CREATE_DISPOSITION,
    options: NTCREATEFILE_CREATE_OPTIONS,
) -> io::Result<File> {
    let wide = match parent {
        Some(_) => native_name(name, false)?,
        None => root_name(Path::new(name))?,
    };
    let mut wide_name = Default::default();
    let mut attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.map_or(HANDLE::default(), nt_handle),
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    attributes.ObjectName = &mut wide_name;
    let mut io_status = IO_STATUS_BLOCK::default();
    let mut handle = HANDLE::default();
    // SAFETY: `wide`, `wide_name`, `attributes`, and `io_status` outlive the call. The parent
    // handle is borrowed; only the newly created handle is transferred into `File` on success.
    unsafe {
        RtlInitUnicodeString(&mut wide_name, PCWSTR(wide.as_ptr()));
        let status = NtCreateFile(
            &mut handle,
            FILE_ACCESS_RIGHTS(access),
            &attributes,
            &mut io_status,
            None,
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0),
            disposition,
            options,
            None,
            0,
        );
        if status.0 < 0 {
            return Err(nt_error(status));
        }
        Ok(File::from_raw_handle(handle.0))
    }
}

/// Whether an open object has a reparse point, read from its handle rather than its path.
pub(crate) fn is_reparse(handle: &File) -> io::Result<bool> {
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the information structure is the output type and size this call expects.
    unsafe { GetFileInformationByHandle(nt_handle(handle), &mut information) }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0))?;
    Ok(information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}

/// Open the file-manager root itself.
pub(crate) fn open_root(path: &Path) -> io::Result<File> {
    open_native(
        None,
        path.as_os_str(),
        (FILE_GENERIC_READ | SYNCHRONIZE).0,
        FILE_OPEN,
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
    )
}

/// Open a child directory relative to its pinned parent. Reparse following is deliberate: it
/// serves in-tree links as elsewhere, and `FileRoot` checks the followed handle's final path
/// before using it. For archive walks, following is off and a changed link simply cannot open.
pub(crate) fn open_directory(
    parent: &File,
    name: &OsStr,
    create: bool,
    follow_links: bool,
) -> io::Result<File> {
    let access = (FILE_GENERIC_READ | SYNCHRONIZE).0;
    let options = FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT;
    let handle = open_native(
        Some(parent),
        name,
        access,
        if create { FILE_OPEN_IF } else { FILE_OPEN },
        options,
    )?;
    if follow_links && is_reparse(&handle)? {
        return open_native(
            Some(parent),
            name,
            access,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        );
    }
    Ok(handle)
}

/// Open an object for reading. `follow_links` serves a validated download; an archive leaves
/// it false and keeps a link out rather than reading its target. Its own metadata decides kind.
pub(crate) fn open_read_file(parent: &File, name: &OsStr, follow_links: bool) -> io::Result<File> {
    let access = (FILE_GENERIC_READ | SYNCHRONIZE).0;
    let handle = open_native(
        Some(parent),
        name,
        access,
        FILE_OPEN,
        FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
    )?;
    if follow_links && is_reparse(&handle)? {
        return open_native(
            Some(parent),
            name,
            access,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
        );
    }
    Ok(handle)
}

/// Create one directory inside a pinned parent, never replacing or following an existing entry.
pub(crate) fn create_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    open_native(
        Some(parent),
        name,
        (FILE_GENERIC_READ | SYNCHRONIZE).0,
        FILE_CREATE,
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
    )?;
    Ok(())
}

/// Open an upload's staging sibling atomically relative to its pinned directory. Append uses
/// the no-follow handle only when it is a regular non-reparse file, rejecting a planted link.
pub(crate) fn open_staged_file(parent: &File, name: &OsStr, append: bool) -> io::Result<File> {
    let access = (DELETE
        | FILE_READ_ATTRIBUTES
        | SYNCHRONIZE
        | if append {
            FILE_APPEND_DATA
        } else {
            FILE_WRITE_DATA
        })
    .0;
    let handle = open_native(
        Some(parent),
        name,
        access,
        if append { FILE_OPEN } else { FILE_CREATE },
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
    )?;
    if is_reparse(&handle)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upload staging entry is a reparse point",
        ));
    }
    Ok(handle)
}

/// Replace `destination` with `staging` through the kernel's handle-relative rename request.
/// The name buffer contains its own length and target parent handle, so neither parent path is
/// resolved by this process again after confinement opened it.
pub(crate) fn finalize_upload(
    parent: &File,
    staging: &OsStr,
    destination: &OsStr,
) -> io::Result<()> {
    let staging = open_native(
        Some(parent),
        staging,
        (DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE).0,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
    )?;
    let name = native_name(destination, false)?;
    let bytes = (name.len() - 1) * size_of::<u16>();
    let header = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let length = header + bytes;
    let mut buffer = vec![0usize; length.div_ceil(size_of::<usize>())];
    // SAFETY: the aligned backing holds the header and full target name, the parent and staging
    // handles stay open, and `FileName` is copied only for the size passed to the kernel.
    unsafe {
        let rename = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        ptr::addr_of_mut!((*rename).Anonymous.ReplaceIfExists).write(true);
        ptr::addr_of_mut!((*rename).RootDirectory).write(nt_handle(parent));
        ptr::addr_of_mut!((*rename).FileNameLength).write(bytes as u32);
        ptr::copy_nonoverlapping(
            name.as_ptr(),
            ptr::addr_of_mut!((*rename).FileName).cast::<u16>(),
            name.len() - 1,
        );
        let mut io_status = IO_STATUS_BLOCK::default();
        let status = NtSetInformationFile(
            nt_handle(&staging),
            &mut io_status,
            buffer.as_ptr().cast(),
            length as u32,
            FileRenameInformation,
        );
        if status.0 < 0 {
            return Err(nt_error(status));
        }
    }
    Ok(())
}

/// Remove one child by marking its own held object for deletion. The no-follow open is relative
/// to `parent`, so neither a changed parent path nor a reparse leaf can redirect the removal.
pub(crate) fn try_remove_file(parent: &File, name: &OsStr) -> io::Result<()> {
    let handle = open_native(
        Some(parent),
        name,
        (DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE).0,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
    )?;
    let disposition =
        windows::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION { DeleteFile: true };
    let mut io_status = IO_STATUS_BLOCK::default();
    // SAFETY: the disposition and I/O status outlive the call, the data length matches the
    // disposition structure, and the handle was opened with delete access.
    let status = unsafe {
        NtSetInformationFile(
            nt_handle(&handle),
            &mut io_status,
            (&disposition
                as *const windows::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION)
                .cast(),
            size_of::<windows::Wdk::Storage::FileSystem::FILE_DISPOSITION_INFORMATION>() as u32,
            FileDispositionInformation,
        )
    };
    if status.0 < 0 {
        return Err(nt_error(status));
    }
    Ok(())
}

/// Remove one staging entry by its held parent, ignoring a file already gone and logging other
/// failures only for upload cleanup. Pinned deletion uses [`try_remove_file`] for its outcome.
pub(crate) fn remove_file(parent: &File, name: &OsStr) {
    if let Err(error) = try_remove_file(parent, name)
        && error.kind() != io::ErrorKind::NotFound
    {
        log::debug!(target: "files", "Could not remove an upload staging entry: {error}");
    }
}

/// Convert Windows's 100 ns clock from 1601 to the seconds and nanoseconds the listing keeps.
fn mtime(filetime: i64) -> (i64, i64) {
    const EPOCH: i64 = 116_444_736_000_000_000;
    let unix = filetime.saturating_sub(EPOCH).max(0);
    (unix / 10_000_000, (unix % 10_000_000) * 100)
}

/// One native directory batch at a time, through an iterator over one pinned handle.
pub(crate) struct DirectoryEntries<'a> {
    dir: &'a File,
    restart: bool,
    finished: bool,
    pending: std::vec::IntoIter<DirectoryEntry>,
}

impl DirectoryEntries<'_> {
    /// Read the next batch into owned names and counters, never the whole directory at once.
    fn next_batch(&mut self) -> io::Result<Vec<DirectoryEntry>> {
        let mut entries = Vec::new();
        let mut buffer = vec![0u64; 8192];
        let capacity = buffer.len() * size_of::<u64>();
        let mut io_status = IO_STATUS_BLOCK::default();
        // SAFETY: the buffer is aligned, allocated for the advertised byte count, and unchanged
        // during the synchronous call. The directory handle and I/O status remain valid.
        let status = unsafe {
            NtQueryDirectoryFile(
                nt_handle(self.dir),
                None,
                None,
                None,
                &mut io_status,
                buffer.as_mut_ptr().cast(),
                capacity as u32,
                FileIdBothDirectoryInformation,
                false,
                None,
                self.restart,
            )
        };
        self.restart = false;
        if status.0 < 0 {
            if status == STATUS_NO_MORE_FILES {
                self.finished = true;
                return Ok(entries);
            }
            return Err(nt_error(status));
        }
        let bytes = io_status.Information;
        if bytes > capacity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "native directory result exceeds its buffer",
            ));
        }
        if bytes == 0 {
            self.finished = true;
            return Ok(entries);
        }
        let mut offset = 0usize;
        loop {
            // SAFETY: `bytes` is the native call's returned length, checked against the
            // allocation. Every scalar is read unaligned, and offsets and the UTF-16 name are
            // checked against that byte range.
            let next = unsafe {
                let base = buffer.as_ptr().cast::<u8>().add(offset);
                let entry = base.cast::<FILE_ID_BOTH_DIR_INFO>();
                let next = ptr::addr_of!((*entry).NextEntryOffset).read_unaligned() as usize;
                let attributes = ptr::addr_of!((*entry).FileAttributes).read_unaligned();
                let name_bytes = ptr::addr_of!((*entry).FileNameLength).read_unaligned() as usize;
                let stamp = ptr::addr_of!((*entry).LastWriteTime).read_unaligned();
                let size = ptr::addr_of!((*entry).EndOfFile).read_unaligned().max(0) as u64;
                let header = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
                let name_end = offset
                    .checked_add(header)
                    .and_then(|start| start.checked_add(name_bytes));
                if !name_bytes.is_multiple_of(2)
                    || !next.is_multiple_of(8)
                    || offset.checked_add(next).is_none_or(|end| end > bytes)
                    || name_end.is_none_or(|end| end > bytes)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid native directory entry",
                    ));
                }
                let name = std::slice::from_raw_parts(
                    ptr::addr_of!((*entry).FileName).cast::<u16>(),
                    name_bytes / 2,
                );
                if name != [u16::from(b'.')] && name != [u16::from(b'.'), u16::from(b'.')] {
                    entries.push(DirectoryEntry {
                        name: OsString::from_wide(name),
                        directory: attributes & 0x10 != 0,
                        reparse: attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
                        size,
                        mtime: mtime(stamp),
                    });
                }
                next
            };
            if next == 0 {
                break;
            }
            offset = offset
                .checked_add(next)
                .filter(|end| *end < bytes)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid directory offset")
                })?;
        }
        Ok(entries)
    }
}

impl Iterator for DirectoryEntries<'_> {
    type Item = io::Result<DirectoryEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(entry) = self.pending.next() {
                return Some(Ok(entry));
            }
            if self.finished {
                return None;
            }
            match self.next_batch() {
                Ok(entries) => self.pending = entries.into_iter(),
                Err(error) => {
                    self.finished = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

/// Enumerate one pinned directory in bounded native batches, holding its handle through the
/// iterator. A caller's existing entry bound applies before it accumulates further entries.
pub(crate) fn read_directory(dir: &File) -> DirectoryEntries<'_> {
    DirectoryEntries {
        dir,
        restart: true,
        finished: false,
        pending: Vec::new().into_iter(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    use crate::files::{FilesConfig, FilesState, Hooks, RequestAuth};
    use axum::body::Bytes;
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Create an NTFS junction with Windows's own tool, leaving its symlink policy untouched.
    fn junction(link: &Path, target: &Path) -> io::Result<()> {
        let result = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()?;
        if result.status.success() {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "mklink /J: {}",
            String::from_utf8_lossy(&result.stderr)
        )))
    }

    fn write_file(dir: &File, name: &str, contents: &[u8]) -> io::Result<()> {
        let mut staged = open_staged_file(dir, OsStr::new("staged.part"), false)?;
        staged.write_all(contents)?;
        drop(staged);
        finalize_upload(dir, OsStr::new("staged.part"), OsStr::new(name))
    }

    async fn route_file(
        state: &Arc<FilesState>,
        method: Method,
        uri: &str,
        range: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(range) = range {
            builder = builder.header(header::RANGE, range);
        }
        let mut request = builder.body(axum::body::Body::empty()).unwrap();
        request.extensions_mut().insert(RequestAuth {
            origin_allowed: true,
            session_tokens: Vec::new(),
            remote: None,
        });
        request
            .extensions_mut()
            .insert(crate::http::auth::principal_for_tests(
                crate::core::Role::Controller,
            ));
        let response = crate::files::routes()
            .with_state(state.clone())
            .into_router()
            .oneshot(request)
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (parts.status, parts.headers, bytes)
    }

    #[test]
    fn reparse_targets_are_scoped_without_losing_in_tree_links() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let base = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(base.join("docs"))?;
        std::fs::create_dir_all(&outside)?;
        let root = crate::files::FileRoot::new(std::fs::canonicalize(&base)?);
        let initial = root.open_dir_fd(&[], false).expect("open test root");
        write_file(&initial, "public.txt", b"public")?;
        std::fs::write(outside.join("secret.txt"), b"outside")?;
        junction(base.join("local").as_path(), &base.join("docs"))?;
        junction(base.join("away").as_path(), &outside)?;
        assert_eq!(
            std::fs::canonicalize(base.join("local"))?,
            std::fs::canonicalize(base.join("docs"))?
        );
        assert!(root.open_resolved_fd(&["local".into()])?.is_some());
        assert!(root.resolve_file_path("away/secret.txt").is_none());
        assert!(matches!(
            root.open_dir_fd(&["away".into()], false),
            Err(crate::files::WalkError::Escape(_))
        ));

        let pinned = root
            .open_resolved_fd(&["local".into()])?
            .expect("local directory")
            .0;
        std::fs::remove_dir(base.join("local"))?;
        junction(base.join("local").as_path(), &outside)?;
        write_file(&pinned, "kept.txt", b"kept inside")?;
        assert_eq!(std::fs::read(base.join("docs/kept.txt"))?, b"kept inside");
        assert!(!outside.join("kept.txt").exists());
        assert_eq!(std::fs::read(outside.join("secret.txt"))?, b"outside");
        let packed = crate::files::archive::build_directory_archive(&initial, 32)
            .expect("pack the confined directory");
        let mut archive = zip::ZipArchive::new(packed).expect("read the ZIP");
        let names: Vec<String> = (0..archive.len())
            .filter_map(|index| {
                let entry = archive.by_index(index).ok()?;
                entry.name().ok().map(|name| name.into_owned())
            })
            .collect();
        assert!(names.contains(&"public.txt".to_string()));
        assert!(
            names.contains(&"docs/kept.txt".to_string()),
            "archive entries: {names:?}"
        );
        assert!(!names.iter().any(|name| name.contains("secret")));

        let replacement_base = scratch.path().join("replacement-root");
        std::fs::create_dir(&replacement_base)?;
        let replacement_root =
            crate::files::FileRoot::new(std::fs::canonicalize(&replacement_base)?);
        std::fs::rename(&replacement_base, scratch.path().join("replacement-moved"))?;
        junction(&replacement_base, &outside)?;
        let replacement = replacement_root.open_dir_fd(&[], false);
        assert!(
            matches!(replacement, Err(crate::files::WalkError::Escape(_))),
            "replaced root: {replacement:?}"
        );
        Ok(())
    }

    #[test]
    fn pinned_entries_refuse_reparse_swaps_and_keep_their_objects() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let base = scratch.path().join("root");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(base.join("docs"))?;
        std::fs::create_dir_all(&outside)?;
        std::fs::write(outside.join("secret.txt"), b"outside")?;
        let root = crate::files::FileRoot::new(std::fs::canonicalize(&base)?);
        let initial = root
            .open_dir_fd(&[], false)
            .map_err(|error| io::Error::other(error.to_string()))?;
        write_file(&initial, "report.txt", b"payload")?;
        let docs = root
            .open_dir_fd(&["docs".into()], false)
            .map_err(|error| io::Error::other(error.to_string()))?;
        write_file(&docs, "inside.txt", b"inside")?;

        let directory_target = root.resolve_file_path("docs").expect("directory target");
        let pinned_directory = root.pin(&directory_target).expect("pin directory");
        let file_target = root.resolve_file_path("report.txt").expect("file target");
        let pinned_file = root.pin(&file_target).expect("pin file");
        assert!(pinned_file.is_file());
        assert_eq!(pinned_file.size(), 7);
        assert_eq!(pinned_file.metadata()?.len(), 7);
        let mut contents = String::new();
        pinned_file.open_file()?.read_to_string(&mut contents)?;
        assert_eq!(contents, "payload");
        pinned_file.remove_file()?;

        let child_target = root
            .resolve_file_path("docs/inside.txt")
            .expect("child target");
        std::fs::rename(base.join("docs"), base.join("kept"))?;
        junction(&base.join("docs"), &outside)?;
        assert!(root.pin(&directory_target).is_err());
        assert!(root.pin_parent(&child_target).is_err());
        let items = crate::files::confine::scan_directory(&pinned_directory, false, &root)?;
        assert!(items.iter().any(|item| item.name == b"inside.txt"));
        assert!(!items.iter().any(|item| item.name == b"secret.txt"));
        Ok(())
    }

    #[tokio::test]
    async fn held_files_serve_whole_head_and_range_responses() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let root = crate::files::FileRoot::new(base.clone());
        let parent = root.open_dir_fd(&[], false).expect("open test root");
        write_file(&parent, "sample.txt", b"abcdefghij")?;
        let state = Arc::new(FilesState::new(
            FilesConfig {
                file_manager_path: base.to_string_lossy().into_owned(),
                downloads: true,
                ..FilesConfig::default()
            },
            Hooks::default(),
        ));
        let (status, _, body) =
            route_file(&state, Method::GET, "/api/files/sample.txt", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"abcdefghij");
        let (status, headers, body) = route_file(
            &state,
            Method::GET,
            "/api/files/sample.txt",
            Some("bytes=2-5"),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(headers[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(body.as_ref(), b"cdef");
        let target = state
            .root
            .resolve_name("sample.txt")
            .expect("sample target");
        let pinned = state.root.pin(&target).expect("pinned sample");
        let expected_length = pinned.metadata()?.len().to_string();
        let response = crate::files::transfer::audited_file_response(
            &state,
            &Method::HEAD,
            &HeaderMap::new(),
            crate::files::transfer::FileServe {
                path: &pinned,
                served_name: "sample.txt",
                event: "file.download",
                remove: false,
                extra: Vec::new(),
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let etag = response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(response.headers()[header::CONTENT_LENGTH], expected_length);
        assert!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/api/files/sample.txt")
            .header(header::IF_NONE_MATCH, etag)
            .body(axum::body::Body::empty())
            .unwrap();
        request.extensions_mut().insert(RequestAuth {
            origin_allowed: true,
            session_tokens: Vec::new(),
            remote: None,
        });
        request
            .extensions_mut()
            .insert(crate::http::auth::principal_for_tests(
                crate::core::Role::Controller,
            ));
        let response = crate::files::routes()
            .with_state(state)
            .into_router()
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        Ok(())
    }

    #[test]
    fn handle_relative_operations_survive_a_parent_rename() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = open_root(scratch.path())?;
        create_directory(&root, OsStr::new("shared"))?;
        let shared = open_directory(&root, OsStr::new("shared"), false, true)?;
        let mut staged = open_staged_file(&shared, OsStr::new("staging.part"), false)?;
        staged.write_all(b"first")?;
        drop(staged);
        finalize_upload(
            &shared,
            OsStr::new("staging.part"),
            OsStr::new("report.txt"),
        )?;
        let mut appended = open_staged_file(&shared, OsStr::new("report.txt"), true)?;
        appended.write_all(b" second")?;
        drop(appended);

        let listed = read_directory(&shared).collect::<io::Result<Vec<_>>>()?;
        assert!(listed.iter().any(|e| e.name == "report.txt"));
        let mut contents = String::new();
        open_read_file(&shared, OsStr::new("report.txt"), false)?.read_to_string(&mut contents)?;
        assert_eq!(contents, "first second");

        std::fs::rename(scratch.path().join("shared"), scratch.path().join("moved"))?;
        create_directory(&shared, OsStr::new("after-rename"))?;
        assert!(scratch.path().join("moved/after-rename").is_dir());
        assert!(!scratch.path().join("shared/after-rename").exists());
        let mut replaced = open_staged_file(&shared, OsStr::new("remove.part"), false)?;
        replaced.write_all(b"temporary")?;
        drop(replaced);
        remove_file(&shared, OsStr::new("remove.part"));
        assert!(
            read_directory(&shared)
                .collect::<io::Result<Vec<_>>>()?
                .iter()
                .all(|entry| entry.name != "remove.part")
        );
        Ok(())
    }
}
