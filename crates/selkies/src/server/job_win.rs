/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A job object, which ends the processes in it with whoever holds it. Windows ends no child with
//! its parent, so a server that is killed would leave its hooks running, and a supervisor its server.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;

/// A job whose processes, and all they start, end when this value goes, however its process ends.
pub struct Job(OwnedHandle);

impl Job {
    /// An empty job.
    ///
    /// # Errors
    /// The system makes none.
    pub fn new() -> io::Result<Job> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle is this value's own, and the limits are as long as said.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null())?;
            let owned = OwnedHandle::from_raw_handle(job.0);
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            Ok(Job(owned))
        }
    }

    /// Put `process` in the job; what it starts from then on is in it too.
    ///
    /// # Errors
    /// The process is in a job this one cannot be within, or has ended.
    pub fn take(&self, process: HANDLE) -> io::Result<()> {
        // SAFETY: both handles are open.
        unsafe { AssignProcessToJobObject(HANDLE(self.0.as_raw_handle()), process) }?;
        Ok(())
    }

    /// A job this process is in itself, to be held until it ends.
    ///
    /// # Errors
    /// As [`Job::new`] and [`Job::take`].
    pub fn around_this_process() -> io::Result<Job> {
        let job = Job::new()?;
        // SAFETY: a pseudo-handle that needs no closing.
        job.take(unsafe { GetCurrentProcess() })?;
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_in_the_job_ends_with_it() {
        let job = Job::new().unwrap();
        // It reads a line that never comes.
        let mut child = std::process::Command::new("cmd")
            .args(["/D", "/C", "set /p line="])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        job.take(HANDLE(child.as_raw_handle())).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none(), "still running");
        drop(job);
        let by = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < by, "outlived its job");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
