//! Cross-platform hidden-window subprocess and process-tree supervision primitive.
//!
//! Adapted directly from `crates/cua-targets/src/win_process.rs` so `deskdive/voice-hub`
//! supervises custom scripts, `voice-transcribe.exe`, and `audiocpp_server.exe` without
//! flashing console windows or leaking grandchild processes on cancellation/shutdown,
//! and without inverting dependencies on `cua-targets`.

use std::io;
use std::process::Stdio;

use tokio::process::{Child, Command};

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
mod win_job {
    use std::io;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub struct WinJobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 Job Object handles are thread-safe kernel handles; all operations
    // go through kernel syscalls and the handle is closed exactly once in `Drop`.
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    impl WinJobObject {
        pub fn new() -> io::Result<Self> {
            // SAFETY: Null attributes/name creates an anonymous private Job Object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self { handle };
            // SAFETY: Zero-initializing a POD Win32 struct is valid.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `job.handle` is valid and `info` matches `JobObjectExtendedLimitInformation`.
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
            // SAFETY: `self.handle` is a valid Job Object and `raw_handle` is a live process handle.
            let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as HANDLE) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(&self, exit_code: u32) {
            // SAFETY: `self.handle` is a live Job Object; ignoring errors on already-exited jobs is safe.
            unsafe {
                let _ = TerminateJobObject(self.handle, exit_code);
            }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is owned exclusively and closed once here.
                // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates any remaining descendants.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
fn new_job() -> Option<win_job::WinJobObject> {
    win_job::WinJobObject::new()
        .inspect_err(|err| {
            tracing::warn!("Job Object unavailable, only the direct child can be stopped: {err}");
        })
        .ok()
}

/// Apply hidden-window / process-group flags to a `tokio::process::Command`.
pub fn configure_background_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
}

/// Apply hidden-window / process-group flags to a `std::process::Command`.
pub fn configure_std_background_command(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// Owned child process coupled with a Win32 Job Object (or Unix process group)
/// guaranteeing full descendant process-tree teardown on cancel/terminate/drop.
pub struct SupervisedChild {
    pub child: Child,
    #[cfg(windows)]
    job: Option<win_job::WinJobObject>,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl SupervisedChild {
    /// Spawn a configured `tokio::process::Command` with hidden console window
    /// and immediate Job Object / process-group binding.
    pub fn spawn(mut cmd: Command) -> io::Result<Self> {
        configure_background_command(&mut cmd);
        #[cfg(windows)]
        let job = new_job();

        #[cfg_attr(unix, allow(unused_mut))]
        let mut child = cmd.spawn()?;

        #[cfg(windows)]
        {
            if let (Some(j), Some(raw)) = (&job, child.raw_handle())
                && let Err(err) = j.assign_raw_handle(raw)
                && matches!(child.try_wait(), Ok(None))
            {
                tracing::warn!("Child process is outside its Job Object: {err}");
            }
            Ok(Self { child, job })
        }

        #[cfg(unix)]
        {
            let pgid = child.id().map(|id| id as i32);
            Ok(Self { child, pgid })
        }
    }

    /// Spawn a configured command with piped stdin/stdout/stderr.
    pub fn spawn_piped(mut cmd: Command) -> io::Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self::spawn(cmd)
    }

    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Deterministically terminate the entire process tree (child + grandchildren)
    /// and await child reaping.
    pub async fn terminate_tree(&mut self) {
        #[cfg(windows)]
        {
            if let Some(job) = self.job.as_ref() {
                job.terminate(1);
            }
        }
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                // SAFETY: Sending SIGKILL to the child's dedicated process group (-pgid).
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), self.child.wait()).await;
    }
}

/// `kill_on_drop` reaches only the direct child, and a cancelled future never gets to call
/// [`SupervisedChild::terminate_tree`]. On Windows closing the Job Object does the same.
#[cfg(unix)]
impl Drop for SupervisedChild {
    fn drop(&mut self) {
        // The id is gone once the child was reaped; its group id may then belong to others.
        if self.child.id().is_some()
            && let Some(pgid) = self.pgid
        {
            // SAFETY: Sending SIGKILL to the unreaped child's dedicated process group (-pgid).
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

/// Owned `std::process::Child` coupled with a Win32 Job Object for synchronous
/// dedicated supervisor threads (such as Handy `EngineSupervisor`).
pub struct SupervisedStdChild {
    pub child: std::process::Child,
    #[cfg(windows)]
    job: Option<win_job::WinJobObject>,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl SupervisedStdChild {
    pub fn spawn(mut cmd: std::process::Command) -> io::Result<Self> {
        configure_std_background_command(&mut cmd);
        #[cfg(windows)]
        let job = new_job();

        #[cfg_attr(unix, allow(unused_mut))]
        let mut child = cmd.spawn()?;

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if let Some(j) = &job
                && let Err(err) = j.assign_raw_handle(child.as_raw_handle())
                && matches!(child.try_wait(), Ok(None))
            {
                tracing::warn!("Child process is outside its Job Object: {err}");
            }
            Ok(Self { child, job })
        }

        #[cfg(unix)]
        {
            let pgid = Some(child.id() as i32);
            Ok(Self { child, pgid })
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn terminate_tree(&mut self) {
        #[cfg(windows)]
        {
            if let Some(job) = self.job.as_ref() {
                job.terminate(1);
            }
        }
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SupervisedStdChild {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.terminate_tree();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// `sh` starts a grandchild, prints its pid and waits for it.
    const TREE: &str = "sleep 60 & echo $!; wait";

    fn wait_gone(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            // SAFETY: Signal 0 only checks whether the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn dropping_a_std_child_takes_its_process_tree_along() {
        use std::io::BufRead;
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", TREE]).stdout(Stdio::piped());
        let mut child = SupervisedStdChild::spawn(cmd).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = child.id() as i32;
        drop(child);
        assert!(wait_gone(pid));
        assert!(wait_gone(line.trim().parse().unwrap()));
    }

    #[tokio::test]
    async fn dropping_a_tokio_child_takes_its_process_tree_along() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut cmd = Command::new("sh");
        cmd.args(["-c", TREE]);
        let mut child = SupervisedChild::spawn_piped(cmd).unwrap();
        let mut line = String::new();
        BufReader::new(child.child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        drop(child);
        assert!(wait_gone(line.trim().parse().unwrap()));
    }
}
