//! Windows process-tree supervision (`WinJobObject`) and `CREATE_NO_WINDOW` helpers.
//!
//! Transplanted directly from `crates/cua-targets/src/win_process.rs` so child
//! `adb` and `scrcpy-server` host processes never flash console windows on Windows
//! and terminate deterministically with their descendant trees.

/// Win32 creation flag preventing console window flashes for background children.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Applies `CREATE_NO_WINDOW` on Windows to a `tokio::process::Command`.
#[inline]
pub fn configure_hidden_tokio_command(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Applies `CREATE_NO_WINDOW` on Windows to a `std::process::Command`.
#[inline]
pub fn configure_hidden_std_command(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(windows)]
mod job {
    use std::io;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// Owned Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub struct WinJobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 Job Object handles are kernel objects safe to move and terminate
    // across threads; all mutations occur via atomic Win32 syscalls and the handle is
    // closed once in `Drop`.
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    impl WinJobObject {
        pub fn new() -> io::Result<Self> {
            // SAFETY: Null security attributes and null name create a private anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self { handle };
            // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain C struct zero-initializable.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `job.handle` is valid and `info` has exact byte size matching the class.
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
            // SAFETY: `self.handle` is live and `raw_handle` is a live process handle.
            let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as HANDLE) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn assign_child(&self, child: &std::process::Child) -> io::Result<()> {
            use std::os::windows::io::AsRawHandle as _;
            self.assign_raw_handle(child.as_raw_handle())
        }

        pub fn terminate(&self, exit_code: u32) {
            // SAFETY: `self.handle` is a valid Job Object; errors are ignored on already-exited processes.
            unsafe {
                let _ = TerminateJobObject(self.handle, exit_code);
            }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is exclusively owned by `self` and closed once.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
pub use job::WinJobObject;

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn win_job_object_creates_and_rejects_null_handle() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
        let job = WinJobObject::new().expect("create WinJobObject");
        let err = job
            .assign_raw_handle(std::ptr::null_mut())
            .expect_err("null handle must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
