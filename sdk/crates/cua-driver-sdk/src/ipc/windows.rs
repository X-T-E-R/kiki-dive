// Ported from upstream lymvista/DeskDive (src/daemon/ipc/windows.rs:17-197)
// Client-only named-pipe transport. No listener/server API is used here.

use std::ffi::{CStr, c_void};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

const TOKEN_USER_CLASS: i32 = 1;
const SE_KERNEL_OBJECT: i32 = 6;
const OWNER_SECURITY_INFORMATION: u32 = 1;
const ERROR_PIPE_BUSY: i32 = 231;
// GetCurrentProcessToken() is an inline SDK pseudo-handle.
const PROCESS_TOKEN: *mut c_void = -4isize as *mut c_void;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetTokenInformation(token: *mut c_void, class: i32, data: *mut c_void, size: u32, used: *mut u32) -> i32;
    fn ConvertSidToStringSidA(sid: *mut c_void, text: *mut *mut u8) -> i32;
    fn GetSecurityInfo(
        handle: *mut c_void,
        object_type: i32,
        security_info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn EqualSid(first: *mut c_void, second: *mut c_void) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

fn with_user_sid<T>(f: impl FnOnce(*mut c_void) -> io::Result<T>) -> io::Result<T> {
    // TOKEN_USER begins with the SID pointer followed by its SID
    // (SECURITY_MAX_SID_SIZE = 68). Use pointer-aligned storage.
    let mut data = [0usize; 2 + 68usize.div_ceil(size_of::<usize>())];
    let mut used = 0u32;
    // SAFETY: The aligned buffer covers TOKEN_USER and its embedded SID and
    // stays live through the callback; PROCESS_TOKEN is a pseudo-handle.
    unsafe {
        if GetTokenInformation(
            PROCESS_TOKEN,
            TOKEN_USER_CLASS,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut used,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sid = *data.as_ptr().cast::<*mut c_void>();
        f(sid)
    }
}

fn user_sid() -> io::Result<String> {
    with_user_sid(|sid| {
        let mut text = ptr::null_mut();
        // SAFETY: `sid` points into the live aligned buffer. Win32 allocates a
        // NUL-terminated SID string that is released before returning.
        unsafe {
            if ConvertSidToStringSidA(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            if text.is_null() {
                return Err(io::Error::other("ConvertSidToStringSidA returned null"));
            }
            let user = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
            LocalFree(text.cast());
            Ok(user)
        }
    })
}

fn check_owner(pipe: &NamedPipeClient) -> io::Result<()> {
    with_user_sid(|sid| {
        let mut owner = ptr::null_mut();
        let mut descriptor = ptr::null_mut();
        // SAFETY: The pipe handle stays open for the call. The returned owner
        // SID belongs to `descriptor` and is compared before LocalFree.
        unsafe {
            let error = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            );
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let same_user = !owner.is_null() && EqualSid(owner, sid) != 0;
            LocalFree(descriptor);
            if !same_user {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    })
}

pub(super) fn default_endpoint() -> PathBuf {
    let user = user_sid().unwrap_or_default();
    PathBuf::from(format!(r"\\.\pipe\deskdive-ipc-{user}"))
}

pub(super) async fn connect(endpoint: &Path) -> io::Result<NamedPipeClient> {
    if !endpoint.starts_with(r"\\.\pipe") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match ClientOptions::new().open(endpoint) {
            Ok(pipe) => {
                check_owner(&pipe)?;
                return Ok(pipe);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => return Err(error),
        }
    }
}
