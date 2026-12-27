/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a session hands over to its user, written as it comes ([`take_counted`]), so that how large it is
//! matters to the disk alone.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use selkies_client_core::ClientCoreError;
use selkies_client_core::http::{SelkiesHttpClient, Source};

use crate::keep::{Arriving, clear_downloads, cut, downloads, local_name};

/// The last part of a path in the session.
pub fn last(path: &str) -> &str {
    let path = path.trim_end_matches(['/', '\\']);
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The first few of a server's names, short and safe to show, and whether there are more.
pub fn some_names<'a>(mut names: impl Iterator<Item = &'a str>) -> String {
    const SHOWN: usize = 3;
    const LONGEST_SHOWN: usize = 60;
    let shown = names.by_ref().take(SHOWN).map(|name| {
        let name = local_name(name);
        let short = cut(&name, LONGEST_SHOWN);
        let more = if short.len() < name.len() { "…" } else { "" };
        format!("{short}{more}")
    });
    let shown = shown.collect::<Vec<_>>().join(", ");
    let more = if names.next().is_some() { ", …" } else { "" };
    shown + more
}

/// A size in the unit that keeps it short.
pub fn size_label(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut units = ["KB", "MB", "GB"].into_iter().peekable();
    if value < 1_000.0 {
        return format!("{bytes} B");
    }
    loop {
        value /= 1_000.0;
        let unit = units.next().unwrap_or("TB");
        if value < 1_000.0 || unit == "TB" {
            return format!("{value:.1} {unit}");
        }
    }
}

/// Takes what `source` names, of at most `most` bytes, into the first of `folders` that takes it, under
/// a name made of `name`, with what has come added to `came` as it does. Room for `size` bytes is made
/// sure of before the session is asked for any, which is for what it gives only once. Returns where it
/// is, and how many bytes it has.
///
/// # Errors
///
/// Where the session does not give the whole, or no folder takes it; nothing is left of it here.
pub async fn take_counted(
    http: &SelkiesHttpClient,
    source: Source<'_>,
    name: String,
    folders: Vec<PathBuf>,
    size: u64,
    most: u64,
    came: &AtomicU64,
) -> Result<(PathBuf, u64), ClientCoreError> {
    let begun = blocking(move || {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        crate::kept_phone::make_ready();
        Arriving::begin(&folders, &name, size.min(most))
    });
    let mut file = begun.await?;
    let mut download = http.download(source, most).await?;
    while let Some(part) = download.next().await? {
        came.fetch_add(part.len() as u64, Ordering::Relaxed);
        file = blocking(move || {
            file.write(&part)?;
            Ok(file)
        })
        .await?;
    }
    let path = blocking(move || file.finish()).await?;
    Ok((path, download.came()))
}

/// The name of a file, or of a folder's archive, that is downloaded.
pub fn name_of(source: Source<'_>) -> String {
    match source {
        Source::Folder(path) => format!("{}.zip", last(path)),
        Source::File(path) | Source::Printed(path) => last(path).to_owned(),
    }
}

/// Downloads a file, or a folder as an archive, that the user asked for by its path in the file
/// manager, with what has come added to `came` as it does.
pub async fn download(
    http: &SelkiesHttpClient,
    source: Source<'_>,
    came: &AtomicU64,
) -> Result<PathBuf, String> {
    let name = name_of(source);
    let cleared = blocking(|| {
        clear_downloads();
        Ok(())
    });
    cleared.await.map_err(|e| e.to_string())?;
    let into = downloads();
    let folders = vec![into.clone()];
    let taken = take_counted(http, source, name, folders, 0, u64::MAX, came).await;
    taken.map(|(path, _)| path).map_err(|e| match e {
        ClientCoreError::Io(e) => format!("{}: {e}", into.display()),
        e => e.to_string(),
    })
}

/// Runs what waits for the disk off the threads the session runs on.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_told_in_the_unit_that_keeps_it_short() {
        let told = [0, 999, 1_000, 1_500_000, 10 << 30, 2_000_000_000_000_000];
        let told = told.map(size_label);
        assert_eq!(
            told,
            ["0 B", "999 B", "1.0 KB", "1.5 MB", "10.7 GB", "2000.0 TB"]
        );
    }
}
