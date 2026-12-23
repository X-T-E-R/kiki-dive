// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-core/src/perception_client/containment.rs:1-915)
// (commit b3a4fcebd8f089a362d06e4df4e1a5db95491189, MIT), adapted for RustCUA.
//! Bounded external-process containment for the optional perception worker.
//!
//! Adapted from
//! `upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-core/src/perception_client/containment.rs:1-915)`
//! (commit `b3a4fcebd8f089a362d06e4df4e1a5db95491189`) for RustCUA's worker
//! contract. The worker is always a stdio-pipe child; no listener, socket or
//! server endpoint is created anywhere in this module.
//!
//! - Windows: `tokio::process::Command` with `CREATE_NO_WINDOW` and piped
//!   stdin/stdout assigned to a private Job Object carrying kill-on-close,
//!   job-memory, per-process CPU-time, active-process and
//!   die-on-unhandled-exception limits plus every basic UI restriction
//!   (clipboard, desktop, global atoms and cross-process handle access).
//! - Unix: `tokio::process::Command` in its own process group with
//!   `kill_on_drop(true)` and a guard that sends `SIGKILL` to the group until
//!   the process is reaped.

use std::path::Path;
use std::time::Duration;

use crate::visual_contract::{VisualParseError, VisualParseErrorCode};

use super::error;

pub(crate) type WorkerStdin = tokio::process::ChildStdin;
pub(crate) type WorkerStdout = tokio::process::ChildStdout;

/// A 16 GiB job memory ceiling, matching the donor containment default.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// 15 minutes of CPU time. A warm worker accumulates CPU across every reused
/// parse, so this is a session ceiling rather than a per-request one.
pub const DEFAULT_MAX_CPU_TIME: Duration = Duration::from_secs(15 * 60);
/// The worker runs alone; Windows caps the Job Object's active-process count.
pub const DEFAULT_MAX_PROCESSES: u32 = 1;

/// Explicit, testable resource ceilings applied to the worker process tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainmentLimits {
    /// Total committed job memory ceiling in bytes (Windows Job Object).
    pub max_memory_bytes: u64,
    /// Maximum CPU time each worker process may accumulate.
    pub max_cpu_time: Duration,
    /// Maximum number of concurrently live processes in the Windows Job Object.
    pub max_processes: u32,
}

impl Default for ContainmentLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_cpu_time: DEFAULT_MAX_CPU_TIME,
            max_processes: DEFAULT_MAX_PROCESSES,
        }
    }
}

impl ContainmentLimits {
    pub(crate) fn validate(&self) -> Result<(), VisualParseError> {
        if self.max_memory_bytes == 0 || self.max_cpu_time.as_secs() == 0 || self.max_processes == 0 {
            return Err(error(
                VisualParseErrorCode::ResourceLimitExceeded,
                "perception worker containment limits must be non-zero",
                false,
                None,
            ));
        }
        Ok(())
    }
}

/// How the worker process finished.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkerExit {
    Success,
    /// The worker died or exited unsuccessfully for a reason other than a
    /// containment ceiling.
    Failure(String),
    /// A containment ceiling — CPU time or memory — ended the worker. The
    /// caller reports this as a resource limit rather than a crash.
    ResourceLimit(String),
}

/// A launched worker process plus the platform handle that bounds it.
///
/// Field order is load-bearing: `guard` is declared first so it drops first,
/// tearing down the whole process tree before the process handle is reaped and
/// before the protocol pipes close.
pub(crate) struct ContainedChild {
    guard: platform::Guard,
    child: tokio::process::Child,
    stdin: Option<WorkerStdin>,
    stdout: Option<WorkerStdout>,
}

impl ContainedChild {
    pub(crate) fn take_stdin(&mut self) -> Option<WorkerStdin> {
        self.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<WorkerStdout> {
        self.stdout.take()
    }

    /// Wait for the worker to exit and classify how it ended.
    pub(crate) async fn wait(&mut self) -> std::io::Result<WorkerExit> {
        let status = self.child.wait().await?;
        self.guard.note_reaped();
        Ok(classify_exit(status))
    }
}

/// Launch the worker under platform containment.
pub(crate) async fn spawn(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    limits: &ContainmentLimits,
) -> Result<ContainedChild, VisualParseError> {
    limits.validate()?;
    platform::spawn(executable, args, working_directory, limits).await
}

fn classify_exit(status: std::process::ExitStatus) -> WorkerExit {
    if status.success() {
        return WorkerExit::Success;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_ENOUGH_QUOTA, STATUS_NO_MEMORY, STATUS_QUOTA_EXCEEDED,
        };
        if let Some(code) = status.code() {
            let code = code as u32;
            if code == ERROR_NOT_ENOUGH_MEMORY
                || code == ERROR_NOT_ENOUGH_QUOTA
                || code == STATUS_NO_MEMORY as u32
                || code == STATUS_QUOTA_EXCEEDED as u32
            {
                return WorkerExit::ResourceLimit(format!("worker exited with status {code:#x}"));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            if signal == libc::SIGXCPU {
                return WorkerExit::ResourceLimit(format!("worker terminated by signal {signal}"));
            }
        }
    }
    WorkerExit::Failure(format!("worker exited with {status}"))
}

fn map_spawn_error(cause: &std::io::Error) -> VisualParseError {
    if cause.kind() == std::io::ErrorKind::NotFound {
        return error(
            VisualParseErrorCode::NotInstalled,
            "the perception worker executable is not installed",
            false,
            os_detail(cause),
        );
    }
    error(
        VisualParseErrorCode::WorkerLaunchFailed,
        "failed to launch the perception worker",
        false,
        os_detail(cause),
    )
}

/// Error detail is limited to an operating-system status code. Paths, arguments
/// and environment values never reach the caller through a launch failure.
fn os_detail(cause: &std::io::Error) -> Option<String> {
    Some(match cause.raw_os_error() {
        Some(code) => format!("os error {code}"),
        None => "os error unavailable".to_owned(),
    })
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::path::Path;
    use std::process::Stdio;
    use std::ptr;

    use tokio::process::Command;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_TIME, JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
        JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES,
        JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
        JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    use super::{ContainedChild, ContainmentLimits, VisualParseError, VisualParseErrorCode, error, map_spawn_error};

    /// Every UI restriction a `JOB_OBJECT_BASIC_UI_RESTRICTIONS` structure can
    /// carry: blocks desktop switching/window access, clipboard reads and
    /// writes, system-parameter changes, display settings, global atom tables,
    /// cross-job user handles and forced window shutdown.
    pub(super) const UI_RESTRICTIONS: u32 = JOB_OBJECT_UILIMIT_HANDLES
        | JOB_OBJECT_UILIMIT_READCLIPBOARD
        | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
        | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
        | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
        | JOB_OBJECT_UILIMIT_GLOBALATOMS
        | JOB_OBJECT_UILIMIT_DESKTOP
        | JOB_OBJECT_UILIMIT_EXITWINDOWS;

    pub(super) const EXTENDED_LIMIT_FLAGS: u32 = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        | JOB_OBJECT_LIMIT_PROCESS_TIME
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;

    pub(crate) struct Guard {
        job: usize,
    }

    impl Guard {
        pub(crate) fn note_reaped(&mut self) {}
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if self.job == 0 {
                return;
            }
            // SAFETY: `self.job` is a live Job Object handle created by
            // `CreateJobObjectW` and owned exclusively by this guard. Terminating
            // the job kills every process assigned to it; closing the handle then
            // releases it exactly once and clears the field so a second drop
            // cannot reuse it.
            unsafe {
                let _ = TerminateJobObject(self.job as HANDLE, 1);
                let _ = CloseHandle(self.job as HANDLE);
            }
            self.job = 0;
        }
    }

    pub(crate) async fn spawn(
        executable: &Path,
        args: &[String],
        working_directory: &Path,
        limits: &ContainmentLimits,
    ) -> Result<ContainedChild, VisualParseError> {
        let job = create_job(limits)?;
        let mut command = Command::new(executable);
        command
            .args(args)
            .current_dir(working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(cause) => {
                close_job(job);
                return Err(map_spawn_error(&cause));
            }
        };

        // The child is a fresh process with a full-access process handle. Assign
        // it to the job before any protocol request is written to its stdin.
        let Some(process_handle) = child.raw_handle() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            close_job(job);
            return Err(error(
                VisualParseErrorCode::WorkerLaunchFailed,
                "the perception worker exited before containment was assigned",
                false,
                None,
            ));
        };
        // SAFETY: `job` is a valid Job Object handle created above and not yet
        // closed, and `process_handle` is the live process handle returned by
        // tokio's `Child::raw_handle` for the just-spawned child. Both handles
        // remain valid for the duration of this call.
        let assigned = unsafe { AssignProcessToJobObject(job as HANDLE, process_handle as HANDLE) };
        if assigned == 0 {
            let failure = last_error("failed to assign the perception worker to its job object", false);
            let _ = child.start_kill();
            let _ = child.wait().await;
            close_job(job);
            return Err(failure);
        }

        let guard = Guard { job };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        Ok(ContainedChild {
            guard,
            child,
            stdin,
            stdout,
        })
    }

    pub(super) fn create_job(limits: &ContainmentLimits) -> Result<usize, VisualParseError> {
        limits.validate()?;
        // SAFETY: null security attributes and a null name request a private,
        // unnamed job object. The returned handle is owned by the caller.
        let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job.is_null() {
            return Err(last_error("failed to create the perception worker job object", false));
        }

        let mut extended = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        extended.BasicLimitInformation.LimitFlags = EXTENDED_LIMIT_FLAGS;
        extended.JobMemoryLimit = usize::try_from(limits.max_memory_bytes).unwrap_or(usize::MAX);
        // JOBOBJECT_BASIC_LIMIT_INFORMATION::PerProcessUserTimeLimit is expressed
        // in 100-nanosecond ticks.
        let cpu_ticks = limits.max_cpu_time.as_nanos().div_euclid(100);
        extended.BasicLimitInformation.PerProcessUserTimeLimit = i64::try_from(cpu_ticks).unwrap_or(i64::MAX);
        extended.BasicLimitInformation.ActiveProcessLimit = limits.max_processes;
        // SAFETY: `extended` is fully initialized and valid for the duration of
        // the call; `job` is a live Job Object handle. SetInformationJobObject
        // copies the supplied structure before returning.
        let extended_ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&extended).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if extended_ok == 0 {
            let failure = last_error("failed to configure perception worker job limits", false);
            close_job(job as usize);
            return Err(failure);
        }

        let restrictions = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: UI_RESTRICTIONS,
        };
        // SAFETY: `restrictions` is fully initialized and valid for the duration
        // of the call; `job` is a live Job Object handle. SetInformationJobObject
        // copies the supplied structure before returning.
        let ui_ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectBasicUIRestrictions,
                ptr::from_ref(&restrictions).cast::<c_void>(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            )
        };
        if ui_ok == 0 {
            let failure = last_error("failed to configure perception worker UI restrictions", false);
            close_job(job as usize);
            return Err(failure);
        }
        Ok(job as usize)
    }

    pub(super) fn close_job(job: usize) {
        if job != 0 {
            // SAFETY: `job` is a live Job Object handle produced by
            // `CreateJobObjectW` that has not yet been closed.
            unsafe {
                let _ = CloseHandle(job as HANDLE);
            }
        }
    }

    fn last_error(message: &'static str, retryable: bool) -> VisualParseError {
        // SAFETY: GetLastError has no preconditions and reads the calling
        // thread's last error code without touching any handle.
        let code = unsafe { GetLastError() };
        error(
            VisualParseErrorCode::WorkerLaunchFailed,
            message,
            retryable,
            Some(format!("os error {code}")),
        )
    }
}

#[cfg(unix)]
mod platform {
    use std::path::Path;
    use std::process::Stdio;

    use tokio::process::Command;

    use super::{ContainedChild, ContainmentLimits, VisualParseError, VisualParseErrorCode, error, map_spawn_error};

    pub(crate) struct Guard {
        pgid: i32,
        armed: bool,
    }

    impl Guard {
        pub(crate) fn note_reaped(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.armed || self.pgid <= 0 {
                return;
            }
            // SAFETY: `kill` with a negative pid signals only the private process
            // group created for this worker (`process_group(0)` makes the child
            // its own group leader). The group id is disarmed as soon as the
            // leader is reaped, so a recycled id is never signalled.
            unsafe {
                let _ = libc::kill(-self.pgid, libc::SIGKILL);
            }
            self.armed = false;
        }
    }

    pub(crate) async fn spawn(
        executable: &Path,
        args: &[String],
        working_directory: &Path,
        _limits: &ContainmentLimits,
    ) -> Result<ContainedChild, VisualParseError> {
        let mut command = Command::new(executable);
        command
            .args(args)
            .current_dir(working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut child = command.spawn().map_err(|cause| map_spawn_error(&cause))?;
        let Some(pid) = child.id() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(error(
                VisualParseErrorCode::WorkerLaunchFailed,
                "the perception worker exited before its process group was recorded",
                false,
                None,
            ));
        };
        let pgid = i32::try_from(pid).map_err(|_| {
            error(
                VisualParseErrorCode::WorkerLaunchFailed,
                "the perception worker process id exceeds the process group range",
                false,
                None,
            )
        })?;
        let guard = Guard { pgid, armed: true };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        Ok(ContainedChild {
            guard,
            child,
            stdin,
            stdout,
        })
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use std::path::Path;

    use super::{ContainedChild, ContainmentLimits, VisualParseError, VisualParseErrorCode, error};

    pub(crate) struct Guard;

    impl Guard {
        pub(crate) fn note_reaped(&mut self) {}
    }

    pub(crate) async fn spawn(
        _executable: &Path,
        _args: &[String],
        _working_directory: &Path,
        _limits: &ContainmentLimits,
    ) -> Result<ContainedChild, VisualParseError> {
        Err(error(
            VisualParseErrorCode::UnsupportedPlatform,
            "this platform cannot contain a perception worker process",
            false,
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_limits_reject_zero_values() {
        assert!(ContainmentLimits::default().validate().is_ok());
        assert!(
            ContainmentLimits {
                max_memory_bytes: 0,
                ..ContainmentLimits::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ContainmentLimits {
                max_cpu_time: Duration::ZERO,
                ..ContainmentLimits::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ContainmentLimits {
                max_processes: 0,
                ..ContainmentLimits::default()
            }
            .validate()
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_object_carries_every_limit_and_ui_restriction() {
        use std::ffi::c_void;
        use std::ptr;

        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
        };

        let limits = ContainmentLimits::default();
        let job = platform::create_job(&limits).unwrap();

        let mut extended = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let mut returned = 0_u32;
        // SAFETY: `job` is a live Job Object handle created by
        // `platform::create_job`; `extended` is a fully initialized output
        // buffer whose size is passed verbatim to the query.
        let extended_ok = unsafe {
            QueryInformationJobObject(
                job as HANDLE,
                JobObjectExtendedLimitInformation,
                ptr::from_mut(&mut extended).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned,
            )
        };
        assert_ne!(extended_ok, 0);
        assert_ne!(
            extended.BasicLimitInformation.LimitFlags & platform::EXTENDED_LIMIT_FLAGS,
            0
        );
        assert_eq!(
            extended.BasicLimitInformation.LimitFlags & platform::EXTENDED_LIMIT_FLAGS,
            platform::EXTENDED_LIMIT_FLAGS
        );
        assert_eq!(extended.BasicLimitInformation.ActiveProcessLimit, limits.max_processes);
        assert_eq!(extended.JobMemoryLimit as u64, limits.max_memory_bytes);
        assert_eq!(
            extended.BasicLimitInformation.PerProcessUserTimeLimit,
            i64::try_from(limits.max_cpu_time.as_nanos() / 100).unwrap()
        );

        let mut restrictions = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
        // SAFETY: `job` is a live Job Object handle created by
        // `platform::create_job`; `restrictions` is a fully initialized output
        // buffer whose size is passed verbatim to the query.
        let restrictions_ok = unsafe {
            QueryInformationJobObject(
                job as HANDLE,
                JobObjectBasicUIRestrictions,
                ptr::from_mut(&mut restrictions).cast::<c_void>(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
                &mut returned,
            )
        };
        assert_ne!(restrictions_ok, 0);
        assert_eq!(restrictions.UIRestrictionsClass, platform::UI_RESTRICTIONS);
        assert_eq!(
            restrictions.UIRestrictionsClass & platform::UI_RESTRICTIONS,
            platform::UI_RESTRICTIONS
        );

        platform::close_job(job);
    }
}
