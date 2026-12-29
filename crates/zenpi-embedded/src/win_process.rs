//! Windows process-tree supervision via Win32 Job Objects and `CREATE_NO_WINDOW`.
//!
//! Aligned with `crates/cua-targets/src/win_process.rs` so timed-out or
//! cancelled child commands terminate their entire descendant process tree
//! without leaving orphan processes or flashing console windows.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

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
        // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain C struct zero-initializable.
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

    pub(crate) fn assign_child(&self, child: &Child) -> io::Result<()> {
        self.assign_raw_handle(child.as_raw_handle())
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

/// Wait up to `timeout` for `child` to exit without busy-looping.
/// Returns `true` if the process handle became signaled.
pub(crate) fn wait_child_exit(child: &Child, timeout: Duration) -> bool {
    let millis = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    let process_handle = child.as_raw_handle() as HANDLE;
    // SAFETY: `process_handle` is a valid process handle borrowed from `child`.
    let result = unsafe { WaitForSingleObject(process_handle, millis) };
    result == WAIT_OBJECT_0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_job_object_creates_and_rejects_null_handle() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        let job = WinJobObject::new().expect("create WinJobObject");
        let err = job
            .assign_raw_handle(std::ptr::null_mut())
            .expect_err("null handle must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        job.terminate(1);
    }
}
