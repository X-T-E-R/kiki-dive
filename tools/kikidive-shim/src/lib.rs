//! Shared Windows launch behavior for the console shim and the CLI daemon starter.
#![cfg(windows)]

use std::{ffi::c_void, io};

/// `Command` passes inheritable duplicates of the selected standard streams. Do not
/// also pass the originals: a daemon grandchild could keep an extra pipe writer alive
/// after both launchers exit, even when its own stdout and stderr are log files.
pub fn prevent_extra_stdio_inheritance() -> io::Result<()> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(stream: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    for stream in [-10i32, -11, -12] {
        // SAFETY: GetStdHandle reads the current process's standard handle table.
        let handle = unsafe { GetStdHandle(stream as u32) };
        if !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            // SAFETY: Change only the inheritance flag on this process's handle.
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
