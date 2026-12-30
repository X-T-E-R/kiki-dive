//! Windows process-tree supervision via Win32 Job Objects and `CREATE_NO_WINDOW`.
//!
//! Canonical process-tree supervision primitive aligned across `cua-targets`,
//! `divekit-devices-android`, and `zenpi-embedded` so disconnected, timed-out, or
//! cancelled child processes never flash console windows and deterministically
//! terminate their entire descendant tree without zombies.

use std::io;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt as _;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};

/// Win32 creation flag preventing console window flashes for background children.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Applies `CREATE_NO_WINDOW` to a `tokio::process::Command`.
#[inline]
pub fn configure_hidden_tokio_command(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Applies `CREATE_NO_WINDOW` to a `std::process::Command`.
#[inline]
pub fn configure_hidden_std_command(cmd: &mut std::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Owned Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Closing or terminating this job kills every process assigned to it as well
/// as any descendants spawned by those processes.
pub struct WinJobObject {
    handle: HANDLE,
}

// SAFETY: Win32 Job Object handles are kernel objects safe to move and terminate
// across threads; all mutations occur through atomic Win32 syscalls and the
// handle is closed exactly once in `Drop`.
unsafe impl Send for WinJobObject {}
unsafe impl Sync for WinJobObject {}

impl WinJobObject {
    pub fn new() -> io::Result<Self> {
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

    pub fn assign_raw_handle(&self, raw_handle: *mut std::ffi::c_void) -> io::Result<()> {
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

    pub fn assign_child(&self, child: &Child) -> io::Result<()> {
        self.assign_raw_handle(child.as_raw_handle())
    }

    pub fn terminate(&self, exit_code: u32) {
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
