//! Liveness probe for the OS process that owns an E1 execution lease.
//!
//! The PID comes from the local IPC transport (`GetNamedPipeClientProcessId`
//! on Windows, peer credentials on Unix), never from the client payload.

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, GetLastError, WAIT_OBJECT_0};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
#[cfg(unix)]
use libc::{ESRCH, kill};

#[cfg(windows)]
#[derive(Debug)]
enum WindowsState {
    /// Holding the process handle prevents Windows from recycling this PID
    /// while the lease is tracked, so a signaled handle can only mean this
    /// exact process exited.
    Handle(OwnedHandle),
    /// `OpenProcess` reported that no process with this PID exists.
    Exited,
    /// `OpenProcess` failed for a reason other than "no such process"; treat
    /// liveness as unknown and never reclaim on unknown.
    Unknown,
}

/// Process liveness record stored with an active E1 lease.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct HolderProcess {
    state: WindowsState,
}

/// Process liveness record stored with an active E1 lease.
#[cfg(not(windows))]
#[derive(Debug)]
pub(crate) struct HolderProcess {
    pid: u32,
}

#[cfg(windows)]
impl HolderProcess {
    pub(crate) fn new(pid: u32) -> Self {
        let state = if pid == 0 {
            WindowsState::Unknown
        } else {
            // SAFETY: OpenProcess requests only SYNCHRONIZE for `pid`; a
            // non-null handle is adopted exclusively by `OwnedHandle`.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                // SAFETY: GetLastError reads the thread-local error from OpenProcess.
                if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                    WindowsState::Exited
                } else {
                    WindowsState::Unknown
                }
            } else {
                // SAFETY: `handle` is a valid process handle returned by OpenProcess
                // and is closed by the `OwnedHandle` drop implementation.
                WindowsState::Handle(unsafe { OwnedHandle::from_raw_handle(handle) })
            }
        };
        Self { state }
    }

    pub(crate) fn is_dead(&self) -> bool {
        match &self.state {
            WindowsState::Exited => true,
            WindowsState::Unknown => false,
            WindowsState::Handle(handle) => {
                // SAFETY: `handle` is an open process handle owned by `self`.
                let result = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
                result == WAIT_OBJECT_0
            }
        }
    }
}

#[cfg(unix)]
impl HolderProcess {
    pub(crate) fn new(pid: u32) -> Self {
        Self { pid }
    }

    pub(crate) fn is_dead(&self) -> bool {
        if self.pid == 0 || self.pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: `kill(pid, 0)` only performs a process existence/permission
        // check and sends no signal; `pid` is validated positive.
        let result = unsafe { kill(self.pid as i32, 0) };
        result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(ESRCH)
    }
}

#[cfg(not(any(windows, unix)))]
impl HolderProcess {
    pub(crate) fn new(pid: u32) -> Self {
        Self { pid }
    }

    pub(crate) fn is_dead(&self) -> bool {
        let _ = self.pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_and_zero_pid_are_not_dead() {
        assert!(!HolderProcess::new(0).is_dead());
        assert!(!HolderProcess::new(std::process::id()).is_dead());
    }

    #[test]
    fn nonexistent_high_pid_is_dead() {
        // Above platform PID limits: ESRCH on supported Unix kernels and
        // ERROR_INVALID_PARAMETER from OpenProcess on Windows.
        assert!(HolderProcess::new(i32::MAX as u32).is_dead());
    }

    #[test]
    fn exited_child_process_is_dead() {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("current exe"));
        cmd.args(["--list"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().expect("spawn child");
        let pid = child.id();
        let exit = child.wait().expect("wait child");
        assert!(exit.success(), "child test binary --list failed: {exit}");
        // Keep `child` alive until after the probe so on Windows its process
        // object cannot be recycled before `OpenProcess`.
        assert!(HolderProcess::new(pid).is_dead());
    }
}
