/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A Windows spool watcher over `ReadDirectoryChangesW`. A virtual PDF printer (or a
//! print-to-file port) writes completed documents into the session's spool directory; the
//! watcher announces each whole document once, the same contract the Linux inotify reader
//! serves. Delivery, naming, the HTTP route, and pending-on-connect stay in `printing.rs`.

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

use super::printing::{OnDocument, SETTLE_SECONDS, document_name};

/// A Win32 handle owned by one watcher and moved to its reader thread.
struct SendHandle(windows::Win32::Foundation::HANDLE);

// SAFETY: this module creates and closes the handle and hands it to one thread at a time.
unsafe impl Send for SendHandle {}

/// A live watcher: a thread reading changes and a stop event that wakes its overlapped read.
pub struct Watcher {
    stop: Arc<AtomicBool>,
    stop_event: windows::Win32::Foundation::HANDLE,
    thread: Option<std::thread::JoinHandle<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Watcher {
    /// Start watching `spool`, announcing whole documents through `on_document`.
    pub fn start(spool: PathBuf, on_document: OnDocument) -> std::io::Result<Self> {
        std::fs::create_dir_all(&spool)?;
        let wide: Vec<u16> = spool
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dir = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .map_err(|e| std::io::Error::other(format!("open spool directory: {e}")))?;
        if dir == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::other(
                "open spool directory: invalid handle",
            ));
        }

        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| std::io::Error::other(format!("stop event: {e}")))?;
        let stop = Arc::new(AtomicBool::new(false));

        let reader_stop = Arc::clone(&stop);
        let dir_handle = SendHandle(dir);
        let event_handle = SendHandle(stop_event);
        let thread = std::thread::Builder::new()
            .name("selkies-spool".into())
            .spawn(move || {
                read_loop(dir_handle, spool, event_handle, reader_stop, on_document);
            })
            .map_err(|e| std::io::Error::other(format!("spool thread: {e}")))?;

        Ok(Self {
            stop,
            stop_event,
            thread: Some(thread),
            task: None,
        })
    }

    /// Stop the watcher and join its thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.stop_event);
        };
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop_event);
        };
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The blocking read loop. A change buffer is read with an OVERLAPPED structure and a stop
/// event; `WaitForMultipleObjects` wakes on either the read or the stop, so shutdown never
/// waits on the next print job.
fn read_loop(
    dir: SendHandle,
    spool: PathBuf,
    stop_event: SendHandle,
    stop: Arc<AtomicBool>,
    on_document: OnDocument,
) {
    let dir = dir.0;
    let stop_event = stop_event.0;
    use std::os::windows::ffi::OsStringExt;

    let mut buffer = vec![0u8; 64 * 1024];
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = unsafe { CreateEventW(None, false, false, None).unwrap_or_default() };
    let handles = [stop_event, overlapped.hEvent];

    while !stop.load(Ordering::Acquire) {
        let mut bytes = 0u32;
        let ok = unsafe {
            ReadDirectoryChangesW(
                dir,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE,
                Some(&mut bytes),
                Some(&mut overlapped),
                None,
            )
        };
        if ok.is_err() {
            break;
        }
        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(dir, &overlapped, &mut transferred, true) }.ok();
        if transferred == 0 {
            continue;
        }

        let mut at = 0usize;
        while at + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= transferred as usize {
            let record = unsafe { &*(buffer.as_ptr().add(at).cast::<FILE_NOTIFY_INFORMATION>()) };
            let name_len = record.FileNameLength as usize / 2;
            let name_start = at + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
            if name_start + name_len * 2 > transferred as usize {
                break;
            }
            let wide = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().add(name_start).cast::<u16>(), name_len)
            };
            let name = std::ffi::OsString::from_wide(wide)
                .to_string_lossy()
                .into_owned();
            if (record.Action == FILE_ACTION_ADDED
                || record.Action == FILE_ACTION_MODIFIED
                || record.Action == FILE_ACTION_RENAMED_NEW_NAME)
                && let Some(document) = document_name(&name)
            {
                let path = spool.join(&name);
                // The document may have been announced by an earlier CREATE before the
                // rename finished; a settled stat is the whole-document contract.
                std::thread::sleep(std::time::Duration::from_secs_f64(SETTLE_SECONDS));
                if let Ok(meta) = std::fs::metadata(&path)
                    && meta.is_file()
                {
                    on_document(document, meta.len());
                }
            }
            if record.NextEntryOffset == 0 {
                break;
            }
            at += record.NextEntryOffset as usize;
        }
    }
    unsafe {
        let _ = CloseHandle(overlapped.hEvent);
        let _ = CloseHandle(dir);
    }
}
