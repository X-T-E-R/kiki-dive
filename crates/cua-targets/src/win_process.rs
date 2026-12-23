//! Windows process-tree supervision via Win32 Job Objects and `CREATE_NO_WINDOW`.
//!
//! Adapted directly from `crates/zenpi-embedded/src/win_process.rs` for
//! `tokio::process::Child` handles so disconnected or cancelled stdio MCP
//! servers terminate their entire descendant process tree without zombies.

use std::io;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};

/// Win32 creation flag preventing console window flashes for background children.
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Owned Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Closing or terminating this job kills every process assigned to it as well
/// as any descendants spawned by those processes.
pub(crate) struct WinJobObject {
    handle: HANDLE,
}

// SAFETY: Win32 Job Object handles are kernel objects safe to move and terminate
// across threads; all mutations occur through atomic Win32 syscalls and the
// handle is closed exactly once in `Drop`.
unsafe impl Send for WinJobObject {}
unsafe impl Sync for WinJobObject {}

impl WinJobObject {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: Passing null security attributes and null name creates a new
        // private anonymous Job Object owned by this handle.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self { handle };
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `job.handle` is a valid Job Object handle and `info` is a
        // properly sized `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
        let ok = unsafe {
            SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub(crate) fn assign_raw_handle(&self, raw_handle: *mut std::ffi::c_void) -> io::Result<()> {
        if raw_handle.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process handle is null",
            ));
        }
        // SAFETY: `self.handle` is a live Job Object and `raw_handle` is a live
        // process handle borrowed from a spawned child.
        let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as HANDLE) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn terminate(&self, exit_code: u32) {
        // SAFETY: `self.handle` is a valid Job Object; errors are ignored
        // because all member processes may already have exited.
        unsafe {
            let _ = TerminateJobObject(self.handle, exit_code);
        }
    }
}

impl Drop for WinJobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is owned exclusively by `self` and closed
            // once here. `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` also terminates
            // any surviving descendants on close.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}
