/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The session's runtime directory, else one of this user's own under `/tmp` on Unix or the
//! user's temporary directory on Windows: where the interposers' sockets meet the server, which
//! the interposers in `addons/` resolve alike, and where files go that no caller placed.

use std::io;
use std::path::{Path, PathBuf};

/// `XDG_RUNTIME_DIR`, else [`fallback`].
pub fn path() -> String {
    std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| fallback().to_string_lossy().into_owned())
}

/// This user's directory for a session without a runtime directory: under `/tmp` rather than
/// `TMPDIR` on Linux, which an application can have set otherwise than the server it reaches,
/// and under the user's temporary directory elsewhere.
pub fn fallback() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: geteuid has no preconditions and cannot fail.
        PathBuf::from(format!("/tmp/selkies-{}", unsafe { libc::geteuid() }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::temp_dir().join("selkies")
    }
}

/// Readies `dir` for use: on Linux [`fallback`] is made or checked by [`private_dir`], any other
/// directory made where missing; elsewhere the directory is made where missing.
///
/// # Errors
/// The directory cannot be made, or the fallback is refused.
pub fn prepare(dir: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if dir == fallback() {
        return private_dir(dir);
    }
    std::fs::create_dir_all(dir)
}

/// Makes `dir` with mode 0700 where it is missing, and refuses it where it is a symbolic link,
/// not a directory, owned by another user, or open to anyone but its owner.
///
/// # Errors
/// The directory cannot be made or read, or is refused.
#[cfg(target_os = "linux")]
pub fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let refusal = if meta.file_type().is_symlink() {
        "is a symbolic link"
    } else if !meta.is_dir() {
        "is not a directory"
    } else if meta.uid() != uid {
        "belongs to another user"
    } else if meta.mode() & 0o777 != 0o700 {
        "is not mode 0700"
    } else {
        return Ok(());
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {refusal}", dir.display()),
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_fallback_is_this_users_own_directory_under_tmp() {
        let uid = unsafe { libc::geteuid() };
        assert_eq!(fallback(), PathBuf::from(format!("/tmp/selkies-{uid}")));
    }

    /// A directory is made private where missing, kept where it already is, and refused where
    /// another account could reach it or have planted it.
    #[test]
    fn a_private_directory_is_made_and_anything_else_refused() {
        let scratch = tempfile::Builder::new()
            .prefix("pixelflux-runtime-dir-")
            .tempdir()
            .unwrap();
        let made = scratch.path().join("made");
        private_dir(&made).unwrap();
        let mode = std::fs::metadata(&made).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        private_dir(&made).unwrap();
        let open = scratch.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&open).is_err());
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert!(private_dir(&link).is_err());
        let file = scratch.path().join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(private_dir(&file).is_err());
        assert!(private_dir(Path::new("/")).is_err());
    }

    /// A directory other than the fallback is only made, whatever its mode.
    #[test]
    fn another_directory_is_made_as_before() {
        let scratch = tempfile::Builder::new()
            .prefix("pixelflux-runtime-dir-")
            .tempdir()
            .unwrap();
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare(scratch.path()).unwrap();
        let nested = scratch.path().join("a/b");
        prepare(&nested).unwrap();
        assert!(nested.is_dir());
    }
}
